#define _GNU_SOURCE
#include <ctype.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <regex.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

/*
 * xa-aivs-hook.so: lightweight LD_PRELOAD hook for /usr/bin/mico_aivs_lab on LX06.
 *
 * Intercepts Json::OurReader::parse(const char *start, const char *end, ...)
 * directly on the raw UTF-8 JSON buffer (zero C++ Json::Value ABI dependency):
 *   1. On SpeechRecognizer.RecognizeResult (is_final=true), matches synced triggers
 *      from /tmp/xa-agent/triggers.conf, marks matched dialog_id as SUPPRESSED,
 *      and pushes VoiceCommand immediately to /tmp/xa-agent/events.sock (SOCK_DGRAM).
 *   2. For any SUPPRESSED dialog_id, drops factory output/action instructions
 *      (SpeechSynthesizer.*, AudioPlayer.*, Nlp.*, Execution.*, Template.*, etc.)
 *      by returning 0 before AIVS SDK dispatches them to mediaplayer.
 *   3. Always passes through Dialog.Finish, SpeechRecognizer.*, and System.*
 *      to prevent AIVS SDK 10-second TTS timeout ("网络异常").
 *   4. Automatically fails open (100% stock behavior) if xa-agent is not running.
 */

#define DEFAULT_TRIGGERS_PATH "/tmp/xa-agent/triggers.conf"
#define DEFAULT_SOCK_PATH     "/tmp/xa-agent/events.sock"
#define DEFAULT_LOG_PATH      "/tmp/xa-agent/hook.log"

#define MAX_KEYWORDS          256
#define MAX_KEYWORD_LEN       128
#define MAX_REGEXES           64
#define MAX_REGEX_PAT_LEN     256
#define MAX_SUPPRESSED        32
#define MAX_SEEN              32
#define MAX_VOICEPRINTS       16
#define SUPPRESS_TTL_MS       15000ULL
#define SEEN_TTL_MS           30000ULL
#define MAX_JSON_INSPECT      262144U
#define MAX_HOOK_LOG_BYTES    65536

typedef int (*our_reader_parse_fn)(void *reader, const char *start, const char *end,
                                   void *json, int comments);

#ifndef XA_HOOK_UNIT_TEST
static int g_active = 0;
static our_reader_parse_fn g_real_parse = NULL;
static our_reader_parse_fn g_real_reader_parse = NULL;
#endif
static pthread_mutex_t g_lock = PTHREAD_MUTEX_INITIALIZER;
static int g_sock_fd = -1;

/* Trigger rules loaded from triggers.conf */
static pid_t g_agent_pid = 0;
static int g_rules_valid = 0;
static time_t g_triggers_mtime = 0;
static off_t g_triggers_size = -1;
static ino_t g_triggers_ino = 0;
static uint64_t g_last_stat_ms = 0;

static char g_keywords[MAX_KEYWORDS][MAX_KEYWORD_LEN];
static size_t g_keyword_count = 0;

static regex_t g_regexes[MAX_REGEXES];
static char g_regex_pats[MAX_REGEXES][MAX_REGEX_PAT_LEN];
static size_t g_regex_count = 0;
static int g_capture_all = 0;

typedef struct {
    char dialog_id[96];
    uint64_t expiry_ms;
    int finish_reported;
} dialog_slot_t;

typedef struct {
    char dialog_id[96];
    char nick_name[96];
    uint64_t expiry_ms;
} voiceprint_slot_t;

static dialog_slot_t g_suppressed[MAX_SUPPRESSED];
static size_t g_suppressed_cursor = 0;

static dialog_slot_t g_seen[MAX_SEEN];
static size_t g_seen_cursor = 0;

static voiceprint_slot_t g_voiceprints[MAX_VOICEPRINTS];
static size_t g_voiceprint_cursor = 0;

static const char *triggers_path(void) {
    const char *p = getenv("XA_HOOK_TRIGGERS_PATH");
    return (p && *p) ? p : DEFAULT_TRIGGERS_PATH;
}

static const char *sock_path(void) {
    const char *p = getenv("XA_HOOK_SOCK_PATH");
    return (p && *p) ? p : DEFAULT_SOCK_PATH;
}

static uint64_t now_mono_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000ULL + (uint64_t)(ts.tv_nsec / 1000000L);
}

#ifndef XA_HOOK_UNIT_TEST
static void hook_log(const char *fmt, ...) {
    struct stat st;
    int flags = O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC;
    if (stat(DEFAULT_LOG_PATH, &st) == 0 && st.st_size > MAX_HOOK_LOG_BYTES) {
        flags = O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC;
    }
    int fd = open(DEFAULT_LOG_PATH, flags, 0644);
    if (fd < 0) {
        return;
    }
    char buf[512];
    int n = snprintf(buf, sizeof(buf), "[%llu] ", (unsigned long long)now_mono_ms());
    if (n > 0 && (size_t)n < sizeof(buf) - 2) {
        va_list ap;
        va_start(ap, fmt);
        int m = vsnprintf(buf + n, sizeof(buf) - (size_t)n - 1, fmt, ap);
        va_end(ap);
        if (m > 0) {
            size_t total = (size_t)n + (size_t)m;
            if (total >= sizeof(buf) - 1) {
                total = sizeof(buf) - 2;
            }
            buf[total++] = '\n';
            ssize_t ignored = write(fd, buf, total);
            (void)ignored;
        }
    }
    close(fd);
}
#endif

/* ============================================================================
 * Bounded zero-malloc JSON scanner on [p, end)
 * ============================================================================ */

static const char *skip_ws(const char *p, const char *end) {
    while (p < end && (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n')) {
        ++p;
    }
    return p;
}

static int hex4(const char *p, const char *end) {
    if (end - p < 4) {
        return -1;
    }
    int n = 0;
    for (int i = 0; i < 4; ++i) {
        unsigned char c = (unsigned char)p[i];
        if (!isxdigit(c)) {
            return -1;
        }
        int v = isdigit(c) ? (c - '0') : (tolower(c) - 'a' + 10);
        n = (n << 4) | v;
    }
    return n;
}

static const char *parse_json_string(const char *p, const char *end, char *out, size_t cap) {
    if (p >= end || *p != '"') {
        return NULL;
    }
    ++p;
    size_t n = 0;
    while (p < end && *p != '"') {
        unsigned char c = (unsigned char)*p++;
        if (c < 0x20) {
            return NULL;
        }
        if (c == '\\') {
            if (p >= end) {
                return NULL;
            }
            c = (unsigned char)*p++;
            if (c == 'u') {
                int u = hex4(p, end);
                if (u < 0) {
                    return NULL;
                }
                p += 4;
                if (u >= 0xd800 && u <= 0xdbff) {
                    if (end - p < 6 || p[0] != '\\' || p[1] != 'u') {
                        return NULL;
                    }
                    int lo = hex4(p + 2, end);
                    if (lo < 0xdc00 || lo > 0xdfff) {
                        return NULL;
                    }
                    p += 6;
                    u = 0x10000 + ((u - 0xd800) << 10) + (lo - 0xdc00);
                } else if (u >= 0xdc00 && u <= 0xdfff) {
                    return NULL;
                }
                if (out && cap > 0 && u > 0) {
                    if (u < 0x80 && n + 1 < cap) {
                        out[n++] = (char)u;
                    } else if (u < 0x800 && n + 2 < cap) {
                        out[n++] = (char)(0xc0 | (u >> 6));
                        out[n++] = (char)(0x80 | (u & 0x3f));
                    } else if (u < 0x10000 && n + 3 < cap) {
                        out[n++] = (char)(0xe0 | (u >> 12));
                        out[n++] = (char)(0x80 | ((u >> 6) & 0x3f));
                        out[n++] = (char)(0x80 | (u & 0x3f));
                    } else if (u >= 0x10000 && n + 4 < cap) {
                        out[n++] = (char)(0xf0 | (u >> 18));
                        out[n++] = (char)(0x80 | ((u >> 12) & 0x3f));
                        out[n++] = (char)(0x80 | ((u >> 6) & 0x3f));
                        out[n++] = (char)(0x80 | (u & 0x3f));
                    }
                }
                continue;
            }
            switch (c) {
                case '"': case '\\': case '/': break;
                case 'b': c = '\b'; break;
                case 'f': c = '\f'; break;
                case 'n': c = '\n'; break;
                case 'r': c = '\r'; break;
                case 't': c = '\t'; break;
                default: return NULL;
            }
        }
        if (out && n + 1 < cap) {
            out[n++] = (char)c;
        }
    }
    if (p >= end || *p != '"') {
        return NULL;
    }
    if (out && cap > 0) {
        out[n] = '\0';
    }
    return p + 1;
}

static const char *skip_json_value(const char *p, const char *end, int depth) {
    if (depth > 16) {
        return NULL;
    }
    p = skip_ws(p, end);
    if (p >= end) {
        return NULL;
    }
    if (*p == '"') {
        return parse_json_string(p, end, NULL, 0);
    }
    if (*p == '{' || *p == '[') {
        int is_obj = (*p == '{');
        char close_ch = is_obj ? '}' : ']';
        p = skip_ws(p + 1, end);
        if (p < end && *p == close_ch) {
            return p + 1;
        }
        for (;;) {
            if (is_obj) {
                p = parse_json_string(p, end, NULL, 0);
                if (!p) return NULL;
                p = skip_ws(p, end);
                if (p >= end || *p != ':') return NULL;
                ++p;
            }
            p = skip_json_value(p, end, depth + 1);
            if (!p) return NULL;
            p = skip_ws(p, end);
            if (p >= end) return NULL;
            if (*p == close_ch) return p + 1;
            if (*p != ',') return NULL;
            p = skip_ws(p + 1, end);
        }
    }
    if (end - p >= 4 && memcmp(p, "true", 4) == 0) return p + 4;
    if (end - p >= 5 && memcmp(p, "false", 5) == 0) return p + 5;
    if (end - p >= 4 && memcmp(p, "null", 4) == 0) return p + 4;
    if (*p == '-' || isdigit((unsigned char)*p)) {
        if (*p == '-') ++p;
        if (p >= end || !isdigit((unsigned char)*p)) return NULL;
        while (p < end && isdigit((unsigned char)*p)) ++p;
        if (p < end && *p == '.') {
            ++p;
            while (p < end && isdigit((unsigned char)*p)) ++p;
        }
        if (p < end && (*p == 'e' || *p == 'E')) {
            ++p;
            if (p < end && (*p == '+' || *p == '-')) ++p;
            while (p < end && isdigit((unsigned char)*p)) ++p;
        }
        return p;
    }
    return NULL;
}

static const char *find_json_member(const char *obj, const char *end, const char *key) {
    char name[128];
    const char *p = skip_ws(obj, end);
    if (p >= end || *p != '{') {
        return NULL;
    }
    ++p;
    for (;;) {
        p = skip_ws(p, end);
        if (p >= end || *p == '}') {
            return NULL;
        }
        p = parse_json_string(p, end, name, sizeof(name));
        if (!p) return NULL;
        p = skip_ws(p, end);
        if (p >= end || *p != ':') return NULL;
        p = skip_ws(p + 1, end);
        if (strcmp(name, key) == 0) {
            return p;
        }
        p = skip_json_value(p, end, 0);
        if (!p) return NULL;
        p = skip_ws(p, end);
        if (p >= end || *p != ',') return NULL;
        ++p;
    }
}

static int get_json_string(const char *obj, const char *end, const char *key,
                           char *out, size_t cap) {
    const char *v = find_json_member(obj, end, key);
    if (!v) return 0;
    return parse_json_string(v, end, out, cap) != NULL;
}

static int get_json_bool(const char *obj, const char *end, const char *key, int *out_val) {
    const char *v = find_json_member(obj, end, key);
    if (!v) return 0;
    if (end - v >= 4 && memcmp(v, "true", 4) == 0) {
        *out_val = 1;
        return 1;
    }
    if (end - v >= 5 && memcmp(v, "false", 5) == 0) {
        *out_val = 0;
        return 1;
    }
    return 0;
}

/* ============================================================================
 * Non-blocking Unix Datagram Event Reporter (/tmp/xa-agent/events.sock)
 * ============================================================================ */

static size_t append_json_escaped(char *dst, size_t cap, size_t pos, const char *src) {
    if (pos >= cap) return pos;
    if (pos + 1 < cap) dst[pos++] = '"';
    for (const unsigned char *s = (const unsigned char *)src; s && *s; ++s) {
        unsigned char c = *s;
        if (c == '"' || c == '\\') {
            if (pos + 2 >= cap) break;
            dst[pos++] = '\\';
            dst[pos++] = (char)c;
        } else if (c == '\n') {
            if (pos + 2 >= cap) break;
            dst[pos++] = '\\';
            dst[pos++] = 'n';
        } else if (c == '\r') {
            if (pos + 2 >= cap) break;
            dst[pos++] = '\\';
            dst[pos++] = 'r';
        } else if (c == '\t') {
            if (pos + 2 >= cap) break;
            dst[pos++] = '\\';
            dst[pos++] = 't';
        } else if (c < 0x20) {
            continue;
        } else {
            if (pos + 1 >= cap) break;
            dst[pos++] = (char)c;
        }
    }
    if (pos + 1 < cap) dst[pos++] = '"';
    dst[pos] = '\0';
    return pos;
}

static void send_datagram(const char *payload, size_t len) {
    if (g_sock_fd < 0) {
        g_sock_fd = socket(AF_UNIX, SOCK_DGRAM, 0);
        if (g_sock_fd < 0) {
            return;
        }
        int fl = fcntl(g_sock_fd, F_GETFL, 0);
        if (fl >= 0) (void)fcntl(g_sock_fd, F_SETFL, fl | O_NONBLOCK);
        (void)fcntl(g_sock_fd, F_SETFD, FD_CLOEXEC);
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    const char *sp = sock_path();
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", sp);
    ssize_t ignored = sendto(g_sock_fd, payload, len, MSG_DONTWAIT,
                             (struct sockaddr *)&addr, sizeof(addr));
    (void)ignored;
}

static void emit_preempt_event(const char *stage, const char *dialog_id,
                               const char *ns, const char *name, const char *detail) {
    char buf[1536];
    size_t pos = 0;
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, "{\"type\":\"preempt_event\",\"stage\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, stage ? stage : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"dialog_id\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, dialog_id ? dialog_id : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"namespace\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, ns ? ns : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"name\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, name ? name : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"detail\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, detail ? detail : "");
    if (pos + 2 < sizeof(buf)) {
        buf[pos++] = '}';
        buf[pos] = '\0';
        send_datagram(buf, pos);
    }
}

static void emit_dialog_event(const char *dialog_id, const char *phase, int is_factory,
                              unsigned long estimated_tts_ms) {
    char buf[512];
    size_t pos = 0;
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, "{\"type\":\"dialog_event\",\"dialog_id\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, dialog_id ? dialog_id : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"phase\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, phase ? phase : "");
    if (estimated_tts_ms > 0) {
        pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos,
                                ",\"is_factory\":%s,\"estimated_tts_ms\":%lu}",
                                is_factory ? "true" : "false", estimated_tts_ms);
    } else {
        pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"is_factory\":%s}",
                                is_factory ? "true" : "false");
    }
    if (pos < sizeof(buf)) {
        send_datagram(buf, pos);
    }
}

typedef struct {
    char dialog_id[96];
    char last_msg_id[64];
    size_t chars;
    int finish_reported;
    uint64_t ts_ms;
} factory_tts_slot_t;

static factory_tts_slot_t g_factory_tts[16];

static size_t count_utf8_nonspace(const char *s) {
    size_t n = 0;
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        if ((*p & 0xC0) == 0x80) continue; /* UTF-8 continuation byte */
        if (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') continue;
        n++;
    }
    return n;
}

static factory_tts_slot_t *get_or_alloc_factory_slot_locked(const char *dialog_id, uint64_t now_ms) {
    int empty = -1, oldest = 0;
    for (int i = 0; i < 16; ++i) {
        if (g_factory_tts[i].dialog_id[0] &&
            strcmp(g_factory_tts[i].dialog_id, dialog_id) == 0 &&
            now_ms - g_factory_tts[i].ts_ms <= 60000) {
            return &g_factory_tts[i];
        }
        if (empty < 0 && (!g_factory_tts[i].dialog_id[0] || now_ms - g_factory_tts[i].ts_ms > 60000)) {
            empty = i;
        }
        if (g_factory_tts[i].ts_ms < g_factory_tts[oldest].ts_ms) oldest = i;
    }
    int idx = empty >= 0 ? empty : oldest;
    memset(&g_factory_tts[idx], 0, sizeof(g_factory_tts[idx]));
    strncpy(g_factory_tts[idx].dialog_id, dialog_id, sizeof(g_factory_tts[idx].dialog_id) - 1);
    g_factory_tts[idx].ts_ms = now_ms;
    return &g_factory_tts[idx];
}

static void record_factory_tts_locked(const char *dialog_id, const char *msg_id,
                                      const char *text, uint64_t now_ms) {
    size_t add = count_utf8_nonspace(text);
    if (add == 0) return;
    factory_tts_slot_t *s = get_or_alloc_factory_slot_locked(dialog_id, now_ms);
    if (msg_id && msg_id[0] && strcmp(s->last_msg_id, msg_id) == 0) {
        return; /* duplicate parse of same instruction via OurReader + Reader */
    }
    if (msg_id && msg_id[0]) {
        strncpy(s->last_msg_id, msg_id, sizeof(s->last_msg_id) - 1);
        s->last_msg_id[sizeof(s->last_msg_id) - 1] = '\0';
    }
    s->chars += add;
    s->ts_ms = now_ms;
}

/* Returns 1 if this is the first Dialog.Finish for dialog_id (and sets *out_tts_ms), 0 if duplicate. */
static int claim_factory_finish_locked(const char *dialog_id, uint64_t now_ms,
                                       unsigned long *out_tts_ms) {
    factory_tts_slot_t *s = get_or_alloc_factory_slot_locked(dialog_id, now_ms);
    if (s->finish_reported) {
        *out_tts_ms = 0;
        return 0;
    }
    s->finish_reported = 1;
    s->ts_ms = now_ms;
    size_t chars = s->chars;
    if (chars == 0) {
        *out_tts_ms = 0;
    } else {
        unsigned long ms = (unsigned long)(chars * 240UL);
        if (ms < 1500) ms = 1500;
        if (ms > 35000) ms = 35000;
        *out_tts_ms = ms;
    }
    return 1;
}

static void emit_factory_media_started(const char *dialog_id) {
    char buf[384];
    size_t pos = 0;
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos,
                            "{\"type\":\"factory_media_started\",\"dialog_id\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, dialog_id ? dialog_id : "");
    if (pos + 2 < sizeof(buf)) {
        buf[pos++] = '}';
        buf[pos] = '\0';
        send_datagram(buf, pos);
    }
}

static void emit_voice_command(const char *dialog_id, const char *text,
                               const char *voiceprint, int hook_suppressed,
                               const char *matched_rule) {
    char buf[4096];
    size_t pos = 0;
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, "{\"type\":\"voice_command\",\"dialog_id\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, dialog_id ? dialog_id : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"text\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, text ? text : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"voiceprint_name\":");
    pos = append_json_escaped(buf, sizeof(buf), pos, voiceprint ? voiceprint : "");
    pos += (size_t)snprintf(buf + pos, sizeof(buf) - pos, ",\"hook_suppressed\":%s,\"matched_rule\":",
                            hook_suppressed ? "true" : "false");
    pos = append_json_escaped(buf, sizeof(buf), pos, matched_rule ? matched_rule : "");
    if (pos + 2 < sizeof(buf)) {
        buf[pos++] = '}';
        buf[pos] = '\0';
        send_datagram(buf, pos);
    }
}

/* ============================================================================
 * Triggers hot-reload & fail-open liveness check (caller holds g_lock)
 * ============================================================================ */

static void free_compiled_regexes_locked(void) {
    for (size_t i = 0; i < g_regex_count; ++i) {
        regfree(&g_regexes[i]);
    }
    g_regex_count = 0;
    g_keyword_count = 0;
    g_capture_all = 0;
}

static int agent_alive_locked(void) {
    if (g_agent_pid <= 1) {
        return 0;
    }
    return (kill(g_agent_pid, 0) == 0 || errno == EPERM);
}

static int refresh_triggers_locked(uint64_t now_ms) {
    /* Throttle stat() to at most once every 200ms unless not yet valid */
    if (g_rules_valid && now_ms > g_last_stat_ms && (now_ms - g_last_stat_ms) < 200ULL) {
        if (!agent_alive_locked()) {
            g_rules_valid = 0;
            g_agent_pid = 0;
            return 0;
        }
        return 1;
    }
    g_last_stat_ms = now_ms;

    struct stat st;
    const char *tp = triggers_path();
    if (stat(tp, &st) != 0) {
        if (g_rules_valid) {
            free_compiled_regexes_locked();
            g_rules_valid = 0;
            g_agent_pid = 0;
            g_triggers_size = -1;
            g_triggers_ino = 0;
        }
        return 0;
    }

    if (!g_rules_valid || st.st_mtime != g_triggers_mtime ||
        st.st_size != g_triggers_size || st.st_ino != g_triggers_ino) {
        FILE *f = fopen(tp, "r");
        if (!f) {
            g_rules_valid = 0;
            return 0;
        }
        free_compiled_regexes_locked();
        g_agent_pid = 0;

        char line[512];
        while (fgets(line, sizeof(line), f)) {
            size_t len = strlen(line);
            while (len > 0 && (line[len - 1] == '\n' || line[len - 1] == '\r')) {
                line[--len] = '\0';
            }
            if (len == 0) continue;
            if (strncmp(line, "PID=", 4) == 0) {
                g_agent_pid = (pid_t)atol(line + 4);
            } else if (strcmp(line, "CAPTURE_ALL=1") == 0) {
                g_capture_all = 1;
            } else if (strncmp(line, "K:", 2) == 0 && line[2] != '\0') {
                if (g_keyword_count < MAX_KEYWORDS) {
                    snprintf(g_keywords[g_keyword_count], MAX_KEYWORD_LEN, "%s", line + 2);
                    g_keyword_count++;
                }
            } else if (strncmp(line, "R:", 2) == 0 && line[2] != '\0') {
                if (g_regex_count < MAX_REGEXES) {
                    if (regcomp(&g_regexes[g_regex_count], line + 2,
                                REG_EXTENDED | REG_NOSUB) == 0) {
                        snprintf(g_regex_pats[g_regex_count], MAX_REGEX_PAT_LEN, "%s", line + 2);
                        g_regex_count++;
                    }
                }
            }
        }
        fclose(f);
        g_triggers_mtime = st.st_mtime;
        g_triggers_size = st.st_size;
        g_triggers_ino = st.st_ino;
        g_rules_valid = agent_alive_locked();
    } else {
        if (!agent_alive_locked()) {
            g_rules_valid = 0;
            g_agent_pid = 0;
            return 0;
        }
    }

    return g_rules_valid;
}

static int match_triggers_locked(const char *text, char *matched_out, size_t matched_cap) {
    if (!text || !*text) return 0;
    for (size_t i = 0; i < g_keyword_count; ++i) {
        if (strstr(text, g_keywords[i]) != NULL) {
            snprintf(matched_out, matched_cap, "kw:%s", g_keywords[i]);
            return 1;
        }
    }
    for (size_t i = 0; i < g_regex_count; ++i) {
        if (regexec(&g_regexes[i], text, 0, NULL, 0) == 0) {
            snprintf(matched_out, matched_cap, "re:%s", g_regex_pats[i]);
            return 1;
        }
    }
    if (g_capture_all) {
        snprintf(matched_out, matched_cap, "session:capture_all");
        return 1;
    }
    return 0;
}

/* ============================================================================
 * Dialog state tables (caller holds g_lock)
 * ============================================================================ */

static void record_voiceprint_locked(const char *dialog_id, const char *nick, uint64_t now_ms) {
    for (size_t i = 0; i < MAX_VOICEPRINTS; ++i) {
        if (strcmp(g_voiceprints[i].dialog_id, dialog_id) == 0) {
            snprintf(g_voiceprints[i].nick_name, sizeof(g_voiceprints[i].nick_name), "%s", nick);
            g_voiceprints[i].expiry_ms = now_ms + SEEN_TTL_MS;
            return;
        }
    }
    size_t idx = g_voiceprint_cursor % MAX_VOICEPRINTS;
    g_voiceprint_cursor++;
    snprintf(g_voiceprints[idx].dialog_id, sizeof(g_voiceprints[idx].dialog_id), "%s", dialog_id);
    snprintf(g_voiceprints[idx].nick_name, sizeof(g_voiceprints[idx].nick_name), "%s", nick);
    g_voiceprints[idx].expiry_ms = now_ms + SEEN_TTL_MS;
}

static void take_voiceprint_locked(const char *dialog_id, char *out, size_t cap, uint64_t now_ms) {
    out[0] = '\0';
    for (size_t i = 0; i < MAX_VOICEPRINTS; ++i) {
        if (g_voiceprints[i].expiry_ms > now_ms &&
            strcmp(g_voiceprints[i].dialog_id, dialog_id) == 0) {
            snprintf(out, cap, "%s", g_voiceprints[i].nick_name);
            g_voiceprints[i].dialog_id[0] = '\0';
            g_voiceprints[i].expiry_ms = 0;
            return;
        }
    }
}

static int mark_seen_locked(const char *dialog_id, uint64_t now_ms) {
    for (size_t i = 0; i < MAX_SEEN; ++i) {
        if (g_seen[i].expiry_ms > now_ms && strcmp(g_seen[i].dialog_id, dialog_id) == 0) {
            return 0;
        }
    }
    size_t idx = g_seen_cursor % MAX_SEEN;
    g_seen_cursor++;
    snprintf(g_seen[idx].dialog_id, sizeof(g_seen[idx].dialog_id), "%s", dialog_id);
    g_seen[idx].expiry_ms = now_ms + SEEN_TTL_MS;
    g_seen[idx].finish_reported = 0;
    return 1;
}

static void mark_suppressed_locked(const char *dialog_id, uint64_t now_ms) {
    for (size_t i = 0; i < MAX_SUPPRESSED; ++i) {
        if (g_suppressed[i].expiry_ms > now_ms &&
            strcmp(g_suppressed[i].dialog_id, dialog_id) == 0) {
            g_suppressed[i].expiry_ms = now_ms + SUPPRESS_TTL_MS;
            return;
        }
    }
    size_t idx = g_suppressed_cursor % MAX_SUPPRESSED;
    g_suppressed_cursor++;
    snprintf(g_suppressed[idx].dialog_id, sizeof(g_suppressed[idx].dialog_id), "%s", dialog_id);
    g_suppressed[idx].expiry_ms = now_ms + SUPPRESS_TTL_MS;
    g_suppressed[idx].finish_reported = 0;
}

static dialog_slot_t *find_suppressed_locked(const char *dialog_id, uint64_t now_ms) {
    for (size_t i = 0; i < MAX_SUPPRESSED; ++i) {
        if (g_suppressed[i].expiry_ms > now_ms &&
            strcmp(g_suppressed[i].dialog_id, dialog_id) == 0) {
            return &g_suppressed[i];
        }
    }
    return NULL;
}

/* ============================================================================
 * Core inspection routine: returns 1 to pass through, 0 to drop instruction
 * ============================================================================ */

static int xa_hook_inspect(const char *start, size_t len) {
    if (!start || len < 40 || len > MAX_JSON_INSPECT) {
        return 1;
    }
    /* Fast path: ignore non-instruction JSON documents */
    if (!memmem(start, len, "\"header\"", 8) || !memmem(start, len, "\"dialog_id\"", 11)) {
        return 1;
    }

    const char *end = start + len;
    const char *header = find_json_member(start, end, "header");
    if (!header) {
        return 1;
    }

    char ns[64] = {0};
    char name[64] = {0};
    char dialog_id[96] = {0};
    if (!get_json_string(header, end, "namespace", ns, sizeof(ns)) ||
        !get_json_string(header, end, "name", name, sizeof(name)) ||
        !get_json_string(header, end, "dialog_id", dialog_id, sizeof(dialog_id)) ||
        dialog_id[0] == '\0') {
        return 1;
    }

    uint64_t now_ms = now_mono_ms();
    pthread_mutex_lock(&g_lock);
    if (!refresh_triggers_locked(now_ms)) {
        pthread_mutex_unlock(&g_lock);
        return 1;
    }

    /* 1. Capture voiceprint nickname */
    if (strcmp(ns, "SpeechRecognizer") == 0 && strcmp(name, "VoiceprintRecognizeResult") == 0) {
        const char *payload = find_json_member(start, end, "payload");
        if (payload) {
            const char *res = find_json_member(payload, end, "result");
            char nick[96] = {0};
            if (res && get_json_string(res, end, "nick_name", nick, sizeof(nick)) && nick[0]) {
                record_voiceprint_locked(dialog_id, nick, now_ms);
            }
        }
        pthread_mutex_unlock(&g_lock);
        return 1;
    }

    /* 2. Final ASR recognition: match triggers, arm synchronous suppression, push VoiceCommand */
    if (strcmp(ns, "SpeechRecognizer") == 0 && strcmp(name, "RecognizeResult") == 0) {
        const char *payload = find_json_member(start, end, "payload");
        int is_final = 0;
        if (payload && get_json_bool(payload, end, "is_final", &is_final) && is_final) {
            const char *results = find_json_member(payload, end, "results");
            char text[2048] = {0};
            if (results) {
                const char *arr = skip_ws(results, end);
                if (arr < end && *arr == '[') {
                    const char *elem = skip_ws(arr + 1, end);
                    if (elem < end && *elem == '{') {
                        get_json_string(elem, end, "text", text, sizeof(text));
                    }
                }
            }
            if (text[0] != '\0' && mark_seen_locked(dialog_id, now_ms)) {
                char vp[96] = {0};
                char matched_rule[160] = {0};
                take_voiceprint_locked(dialog_id, vp, sizeof(vp), now_ms);
                int matched = match_triggers_locked(text, matched_rule, sizeof(matched_rule));
                if (matched) {
                    mark_suppressed_locked(dialog_id, now_ms);
                }
                pthread_mutex_unlock(&g_lock);

                if (matched) {
                    emit_preempt_event("suppressed", dialog_id, ns, name, matched_rule);
                }
                emit_dialog_event(dialog_id, "started", !matched, 0);
                emit_voice_command(dialog_id, text, vp, matched, matched_rule);
                return 1;
            }
        }
        pthread_mutex_unlock(&g_lock);
        return 1;
    }

    /* 3. For any suppressed dialog_id: drop factory output/actions, pass through Dialog.Finish */
    dialog_slot_t *slot = find_suppressed_locked(dialog_id, now_ms);
    if (!slot) {
        /* Unsuppressed (factory) dialog: observe Speak/SpeakStream length, AudioPlayer.Play & Dialog.Finish */
        if (strcmp(ns, "SpeechSynthesizer") == 0 &&
            (strcmp(name, "Speak") == 0 || strcmp(name, "SpeakStream") == 0)) {
            const char *payload = find_json_member(start, end, "payload");
            char tts_text[1024] = {0};
            char msg_id[64] = {0};
            get_json_string(header, end, "id", msg_id, sizeof(msg_id));
            if (payload && get_json_string(payload, end, "text", tts_text, sizeof(tts_text)) && tts_text[0]) {
                record_factory_tts_locked(dialog_id, msg_id, tts_text, now_ms);
            }
            pthread_mutex_unlock(&g_lock);
            return 1;
        }
        int is_factory_media = (strcmp(ns, "AudioPlayer") == 0 && strcmp(name, "Play") == 0);
        int is_dialog_finish = (strcmp(ns, "Dialog") == 0 && strcmp(name, "Finish") == 0);
        unsigned long est_tts_ms = 0;
        int report_finish = is_dialog_finish ? claim_factory_finish_locked(dialog_id, now_ms, &est_tts_ms) : 0;
        pthread_mutex_unlock(&g_lock);
        if (is_factory_media) {
            emit_factory_media_started(dialog_id);
        } else if (report_finish) {
            emit_dialog_event(dialog_id, "finished", 1, est_tts_ms);
        }
        return 1;
    }

    if (strcmp(ns, "Dialog") == 0 && strcmp(name, "Finish") == 0) {
        int report = !slot->finish_reported;
        slot->finish_reported = 1;
        pthread_mutex_unlock(&g_lock);
        if (report) {
            emit_preempt_event("dialog_finish", dialog_id, ns, name, "passed_through");
            emit_dialog_event(dialog_id, "finished", 0, 0);
        }
        return 1;
    }

    if (strcmp(ns, "SpeechRecognizer") == 0 || strcmp(ns, "System") == 0) {
        pthread_mutex_unlock(&g_lock);
        return 1;
    }

    /* Drop factory Speak / SpeakStream / AudioPlayer.Play / Nlp / Execution / MiotController */
    pthread_mutex_unlock(&g_lock);
    emit_preempt_event("dropped", dialog_id, ns, name, "aivs_hook");
    return 0;
}

#ifndef XA_HOOK_UNIT_TEST

__attribute__((constructor))
static void xa_hook_init(void) {
    char exe[256] = {0};
    ssize_t n = readlink("/proc/self/exe", exe, sizeof(exe) - 1);
    unsetenv("LD_PRELOAD");
    if (n > 0 && strcmp(exe, "/usr/bin/mico_aivs_lab") == 0) {
        g_real_parse = (our_reader_parse_fn)dlsym(
            RTLD_NEXT, "_ZN4Json9OurReader5parseEPKcS2_RNS_5ValueEb");
        g_real_reader_parse = (our_reader_parse_fn)dlsym(
            RTLD_NEXT, "_ZN4Json6Reader5parseEPKcS2_RNS_5ValueEb");
        g_active = (g_real_parse != NULL || g_real_reader_parse != NULL);
        char detail[96];
        snprintf(detail, sizeof(detail), "pid=%ld our=%d reader=%d",
                 (long)getpid(), g_real_parse != NULL ? 1 : 0,
                 g_real_reader_parse != NULL ? 1 : 0);
        hook_log("xa-aivs-hook initialized active=%d %s", g_active, detail);
        if (g_active) {
            emit_preempt_event("hook_ready", "", "Hook", "Init", detail);
        }
    }
}

int xa_our_reader_parse(void *reader, const char *start, const char *end,
                        void *json, int comments)
    __asm__("_ZN4Json9OurReader5parseEPKcS2_RNS_5ValueEb");

int xa_our_reader_parse(void *reader, const char *start, const char *end,
                        void *json, int comments) {
    our_reader_parse_fn fn = g_real_parse;
    if (!fn) {
        fn = (our_reader_parse_fn)dlsym(
            RTLD_NEXT, "_ZN4Json9OurReader5parseEPKcS2_RNS_5ValueEb");
        g_real_parse = fn;
    }
    if (!fn) {
        return 0;
    }
    if (g_active && start && end && end > start) {
        if (!xa_hook_inspect(start, (size_t)(end - start))) {
            return 0;
        }
    }
    return fn(reader, start, end, json, comments);
}

int xa_reader_parse(void *reader, const char *start, const char *end,
                    void *json, int comments)
    __asm__("_ZN4Json6Reader5parseEPKcS2_RNS_5ValueEb");

int xa_reader_parse(void *reader, const char *start, const char *end,
                    void *json, int comments) {
    our_reader_parse_fn fn = g_real_reader_parse;
    if (!fn) {
        fn = (our_reader_parse_fn)dlsym(
            RTLD_NEXT, "_ZN4Json6Reader5parseEPKcS2_RNS_5ValueEb");
        g_real_reader_parse = fn;
    }
    if (!fn) {
        return 0;
    }
    if (g_active && start && end && end > start) {
        if (!xa_hook_inspect(start, (size_t)(end - start))) {
            return 0;
        }
    }
    return fn(reader, start, end, json, comments);
}

#else

/* Self-contained host unit test runner for xa_aivs_hook.c */
#include <assert.h>

int main(void) {
    char tmp_dir[] = "/tmp/xa_hook_test_XXXXXX";
    assert(mkdtemp(tmp_dir) != NULL);

    char trig_path[256];
    char sock_p[256];
    snprintf(trig_path, sizeof(trig_path), "%s/triggers.conf", tmp_dir);
    snprintf(sock_p, sizeof(sock_p), "%s/events.sock", tmp_dir);
    setenv("XA_HOOK_TRIGGERS_PATH", trig_path, 1);
    setenv("XA_HOOK_SOCK_PATH", sock_p, 1);

    /* Bind test Unix datagram socket */
    int srv = socket(AF_UNIX, SOCK_DGRAM, 0);
    assert(srv >= 0);
    (void)fcntl(srv, F_SETFL, O_NONBLOCK);
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    snprintf(addr.sun_path, sizeof(addr.sun_path), "%s", sock_p);
    assert(bind(srv, (struct sockaddr *)&addr, sizeof(addr)) == 0);

    /* 1. Fail-open when triggers.conf does not exist */
    const char *speak_dlg1 =
        "{\"header\":{\"dialog_id\":\"dlg-1\",\"namespace\":\"SpeechSynthesizer\",\"name\":\"Speak\"},"
        "\"payload\":{\"text\":\"hello\"}}";
    assert(xa_hook_inspect(speak_dlg1, strlen(speak_dlg1)) == 1);

    /* 2. Write valid triggers.conf with our live PID */
    FILE *f = fopen(trig_path, "w");
    assert(f != NULL);
    fprintf(f, "PID=%ld\n", (long)getpid());
    fprintf(f, "K:打开电脑\n");
    fprintf(f, "R:^(请)?(帮我)?(问一下|请问)(.+)$\n");
    fclose(f);

    /* 3. Voiceprint + Final RecognizeResult matching keyword (with \uXXXX escape too) */
    const char *vp_line =
        "{\"header\":{\"dialog_id\":\"dlg-1\",\"namespace\":\"SpeechRecognizer\",\"name\":\"VoiceprintRecognizeResult\"},"
        "\"payload\":{\"result\":{\"nick_name\":\"Alice\"}}}";
    assert(xa_hook_inspect(vp_line, strlen(vp_line)) == 1);

    const char *rec_line =
        "{\"header\":{\"dialog_id\":\"dlg-1\",\"namespace\":\"SpeechRecognizer\",\"name\":\"RecognizeResult\"},"
        "\"payload\":{\"is_final\":true,\"results\":[{\"text\":\"\\u6253\\u5f00\\u7535\\u8111\"}]}}";
    assert(xa_hook_inspect(rec_line, strlen(rec_line)) == 1);

    /* 4. Same dialog factory Speak, AudioPlayer.Play, Execution must be DROPPED (0) */
    assert(xa_hook_inspect(speak_dlg1, strlen(speak_dlg1)) == 0);
    const char *play_dlg1 =
        "{\"header\":{\"dialog_id\":\"dlg-1\",\"namespace\":\"AudioPlayer\",\"name\":\"Play\"},\"payload\":{}}";
    assert(xa_hook_inspect(play_dlg1, strlen(play_dlg1)) == 0);

    /* 5. Same dialog Dialog.Finish MUST PASS THROUGH (1) to prevent 10s TTS timeout */
    const char *fin_dlg1 =
        "{\"header\":{\"dialog_id\":\"dlg-1\",\"namespace\":\"Dialog\",\"name\":\"Finish\"},\"payload\":{}}";
    assert(xa_hook_inspect(fin_dlg1, strlen(fin_dlg1)) == 1);

    /* 6. Different dialog_id (our own Speak reply) MUST PASS THROUGH (1) */
    const char *our_speak =
        "{\"header\":{\"dialog_id\":\"dlg-our-reply\",\"namespace\":\"SpeechSynthesizer\",\"name\":\"Speak\"},"
        "\"payload\":{\"text\":\"已向电脑发送唤醒信号\"}}";
    assert(xa_hook_inspect(our_speak, strlen(our_speak)) == 1);

    /* 7. Non-matching native query MUST PASS THROUGH (1) and emit factory dialog/media events */
    const char *rec_native =
        "{\"header\":{\"dialog_id\":\"dlg-native\",\"namespace\":\"SpeechRecognizer\",\"name\":\"RecognizeResult\"},"
        "\"payload\":{\"is_final\":true,\"results\":[{\"text\":\"放一首林俊杰\"}]}}";
    assert(xa_hook_inspect(rec_native, strlen(rec_native)) == 1);
    const char *speak_native =
        "{\"header\":{\"dialog_id\":\"dlg-native\",\"namespace\":\"SpeechSynthesizer\",\"name\":\"Speak\"},"
        "\"payload\":{\"text\":\"好的，为你播放\"}}";
    assert(xa_hook_inspect(speak_native, strlen(speak_native)) == 1);
    const char *play_native =
        "{\"header\":{\"dialog_id\":\"dlg-native\",\"namespace\":\"AudioPlayer\",\"name\":\"Play\"},\"payload\":{}}";
    assert(xa_hook_inspect(play_native, strlen(play_native)) == 1);
    const char *fin_native =
        "{\"header\":{\"dialog_id\":\"dlg-native\",\"namespace\":\"Dialog\",\"name\":\"Finish\"},\"payload\":{}}";
    assert(xa_hook_inspect(fin_native, strlen(fin_native)) == 1);

    /* 8. Verify datagram events were received */
    char rx[4096];
    int got_suppressed = 0, got_voice = 0, got_dropped = 0, got_finish = 0;
    int got_factory_start = 0, got_factory_finish = 0, got_factory_media = 0;
    for (;;) {
        ssize_t n = recv(srv, rx, sizeof(rx) - 1, MSG_DONTWAIT);
        if (n <= 0) break;
        rx[n] = '\0';
        if (strstr(rx, "\"stage\":\"suppressed\"")) got_suppressed++;
        if (strstr(rx, "\"type\":\"voice_command\"") && strstr(rx, "Alice")) got_voice++;
        if (strstr(rx, "\"stage\":\"dropped\"")) got_dropped++;
        if (strstr(rx, "\"stage\":\"dialog_finish\"")) got_finish++;
        if (strstr(rx, "\"type\":\"dialog_event\"") && strstr(rx, "\"dlg-native\"") && strstr(rx, "\"phase\":\"started\"") && strstr(rx, "\"is_factory\":true")) got_factory_start++;
        if (strstr(rx, "\"type\":\"dialog_event\"") && strstr(rx, "\"dlg-native\"") && strstr(rx, "\"phase\":\"finished\"") && strstr(rx, "\"is_factory\":true")) got_factory_finish++;
        if (strstr(rx, "\"type\":\"factory_media_started\"") && strstr(rx, "\"dlg-native\"")) got_factory_media++;
    }
    assert(got_suppressed == 1);
    assert(got_voice == 1);
    assert(got_dropped == 2);
    assert(got_finish == 1);
    assert(got_factory_start == 1);
    assert(got_factory_finish == 1);
    assert(got_factory_media == 1);

    close(srv);
    unlink(trig_path);
    unlink(sock_p);
    rmdir(tmp_dir);
    printf("xa_aivs_hook unit tests passed!\n");
    return 0;
}

#endif

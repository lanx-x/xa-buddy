/*
 * xa_pns_hook.c - Lightweight LD_PRELOAD hook for Xiaomi LX06 /usr/bin/mipns-xiaomi.
 *
 * Intercepts `xaudio_wrapper_wakeup` inside `libxaudio_engine.so` to tap the
 * post-AEC + 6-mic-beamformed + noise-suppressed + AGC 16kHz S16_LE PCM
 * stream and forward it non-blockingly over a Unix datagram socket to xa-agent.
 * On LX06 each callback buffer is 2-channel planar (two 160-sample planes per
 * 10 ms); xa-agent extracts the first channel and declares 16k mono upstream.
 *
 * Strictly fail-open: if xa-agent is not listening, sendto() returns immediately
 * (~1us) and mipns-xiaomi continues uninterrupted.
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#define XA_AEC_SOCK_PATH "/tmp/xa-agent/aec_pcm.sock"
#define XA_MAX_SAMPLES   2048u

typedef void *(*xaudio_wakeup_fn)(
    void *sret,
    void *ctx,
    const int16_t *pcm,
    unsigned int num_samples
);

static volatile int g_sock_fd = -1;
static xaudio_wakeup_fn g_real_wakeup = NULL;
static struct sockaddr_un g_dst_addr;
static socklen_t g_dst_len = 0;

static void init_sock_once(void) {
    if (g_sock_fd >= 0) {
        return;
    }
    int fd = socket(AF_UNIX, SOCK_DGRAM, 0);
    if (fd < 0) {
        return;
    }
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags >= 0) {
        (void)fcntl(fd, F_SETFL, flags | O_NONBLOCK);
    }
    int cloexec = fcntl(fd, F_GETFD, 0);
    if (cloexec >= 0) {
        (void)fcntl(fd, F_SETFD, cloexec | FD_CLOEXEC);
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    strncpy(addr.sun_path, XA_AEC_SOCK_PATH, sizeof(addr.sun_path) - 1);
    g_dst_addr = addr;
    g_dst_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + strlen(addr.sun_path) + 1);

    int prev = __sync_val_compare_and_swap(&g_sock_fd, -1, fd);
    if (prev != -1) {
        close(fd);
    }
}

void *xaudio_wrapper_wakeup(
    void *sret,
    void *ctx,
    const int16_t *pcm,
    unsigned int num_samples
) {
    xaudio_wakeup_fn real_fn = g_real_wakeup;
    if (!real_fn) {
        real_fn = (xaudio_wakeup_fn)dlsym(RTLD_NEXT, "xaudio_wrapper_wakeup");
        if (real_fn) {
            g_real_wakeup = real_fn;
        }
    }

    if (pcm != NULL && num_samples > 0 && num_samples <= XA_MAX_SAMPLES) {
        if (g_sock_fd < 0) {
            init_sock_once();
        }
        int fd = g_sock_fd;
        if (fd >= 0 && g_dst_len > 0) {
            size_t nbytes = (size_t)num_samples * sizeof(int16_t);
#ifdef MSG_NOSIGNAL
            int sflags = MSG_DONTWAIT | MSG_NOSIGNAL;
#else
            int sflags = MSG_DONTWAIT;
#endif
            (void)sendto(
                fd,
                pcm,
                nbytes,
                sflags,
                (const struct sockaddr *)&g_dst_addr,
                g_dst_len
            );
        }
    }

    if (real_fn) {
        return real_fn(sret, ctx, pcm, num_samples);
    }
    return sret;
}

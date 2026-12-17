#!/usr/bin/env bash
#
# xa-buddy 真机语音端到端测试脚本（macOS）
#
# 使用 macOS 自带 `say -v "Tingting" "<唤醒词>"` 唤醒真实小米音箱，并依次验证：
#   1.  简单技能回复（固定回复 / Echo）
#   2.  文字播报（HTTP TTS）
#   3.  出站 Webhook（含本机 mock 接收端）
#   4.  语音播放媒体（模拟用户说出“本地播放音乐”/“打开电台”，不使用技能 HTTP 播放接口）
#   5.  媒体持续播放（默认 15 秒）后被技能回复打断 → 从暂停位置自动续播，并继续播放一段时间供人工确认
#   6.  媒体播放中语音暂停（music 技能说出“本地暂停”），再被其他技能（Webhook）回复打断 → 保持暂停，不自动续播
#   7.  媒体播放中说出全局停止指令（“安静”）→ 终止播放且不续播
#   8.  长文本播报中被语音指令打断 → 旧播报立即终止（旧播报请求被中止而非播完），只保留新回复
#   9.  勿扰模式（DND）：主动播报被跳过，force 强制播报可通过
#   10. 勿扰模式（DND）：语音技能回复仍可通过
#   11. 勿扰策略关闭“中断后自动续播” → 打断后不自动恢复音乐
#   12. 打断原厂播报：原厂回答较长问题时，语音执行技能指令，原厂播报立即停止
#   13. 被原厂播报打断：音乐播放中询问原厂问题，原厂回答结束后音乐从原位置续播并继续播放一段时间
#   14. 自定义唤醒词（通过 xa-voice 独立语音引擎 + xiaomi_aec_uplink）
#
# 运行前请确保：
#   - Mac 音频输出到音箱附近可清晰听见的扬声器，音量足够让音箱拾音；
#   - xa-server 正在运行（默认 http://127.0.0.1:37890），且目标音箱在线；
#   - 内置 echo / webhook 技能处于 running 状态；
#   - 如要测试音乐/中断场景，需安装并启用 music（或 radio）技能并配置至少一首可播放曲目；
#   - 原厂交互测试（12、13）需要音箱助手模式且语音输入为 xiaomi_aivs_hook；
#   - 如要测试自定义唤醒词，需可用的 xa-voice 服务（默认 ws://xa-voice:37900/ws，可在 Web UI 中预先配置）。
#
# 脚本运行期间会临时修改 echo/webhook 技能配置、DND 策略、语音引擎与语音输入方案，
# 结束时（包括 Ctrl-C / 失败退出）会通过 trap 自动恢复原配置，并停止所有播放。
#
# 用法：
#   tests/e2e/voice-e2e.sh [选项]
#
# 选项：
#   --server URL             xa-server 地址（默认 http://127.0.0.1:37890）
#   --token TOKEN            管理员 Token（也可设置 XA_ADMIN_TOKEN）
#   --device ID              目标音箱 device_id（默认自动选择唯一的在线音箱助手）
#   --wake-word WORD         唤醒词（默认 "小爱同学"）
#   --voice NAME             say 发音人（默认 "Tingting"）
#   --rate N                 say 语速（可选，传给 say -r）
#   --custom-wake-word WORD  自定义唤醒词测试使用的唤醒词（默认 "豆包豆包"）
#   --music-query QUERY      music 技能语音点播关键词（默认空，语音说“本地播放音乐”）
#   --factory-query QUERY    原厂简短问答问题（默认 "现在几点"）
#   --factory-long-query QUERY 原厂较长播报问题（默认 "从一数到一百"）
#   --mock-host HOST         xa-server 访问本机 mock webhook 使用的主机/IP（默认自动探测）
#   --skip-custom-wake       跳过自定义唤醒词测试
#   --skip-music             跳过音乐及媒体中断测试
#   --skip-factory           跳过原厂响应交互测试
#   --dry-run                仅检查环境并打印测试计划，不发声、不修改配置
#   --keep-artifacts         成功时也保留临时目录（SSE / 日志 / 备份）
#   -h, --help               显示帮助
#
# 常用环境变量：
#   E2E_WAKE_DELAY           唤醒词说完后到说指令的间隔秒数（默认 1.8）
#   E2E_REPLY_TIMEOUT        单次语音指令等待响应的超时秒数（默认 20）
#   E2E_VOICE_RETRIES        语音指令未识别/不符时的重试次数（默认 1）
#   E2E_ANNOUNCE_PAUSE       播报测试说明后的停顿秒数（默认 0.6）
#   E2E_CUSTOM_CMD_DELAY     自定义唤醒词检测后到说指令的间隔秒数（默认 1.0）
#   E2E_MEDIA_PLAYBACK_TIMEOUT 等待音箱报告 playing 的超时秒数（默认 20）
#   E2E_MEDIA_MIN_PLAY_SECONDS 媒体测试必须持续播放的秒数（默认 15），用于验证续播位置
#   E2E_MEDIA_RESUME_PLAY_SECONDS 续播后继续播放并持续校验 playing 的秒数（默认 10），供人工确认续播
#   E2E_MEDIA_NO_RESUME_HOLD_SECONDS 预期不续播时保持非 playing 状态的校验秒数（默认 5）
#   E2E_LONG_TTS_START_DELAY 启动长文本播报后到发出打断指令的延迟秒数（默认 1.5）
#   E2E_INTERRUPT_REPLY_TIMEOUT 打断后等待新回复的超时秒数（默认 15）
#   E2E_FACTORY_SPEECH_DELAY 原厂对话开始后到发出打断指令的延迟秒数（默认 2）
#   E2E_FACTORY_REPLY_TIMEOUT 等待原厂对话结束的超时秒数（默认 30）
#   E2E_FACTORY_RESUME_TIMEOUT 原厂对话结束后等待媒体续播的超时秒数（默认 30）
#

set -uo pipefail

BASE_URL="${XA_SERVER_URL:-http://127.0.0.1:37890}"
ADMIN_TOKEN="${XA_ADMIN_TOKEN:-}"
REQUESTED_DEVICE=""
WAKE_WORD="小爱同学"
SAY_VOICE="Tingting"
SAY_RATE=""
CUSTOM_WAKE_WORD="豆包豆包"
MUSIC_QUERY=""
FACTORY_QUERY="现在几点"
FACTORY_LONG_QUERY="从一数到一百"
MOCK_HOST="${E2E_MOCK_HOST:-}"
SKIP_CUSTOM_WAKE=0
SKIP_MUSIC=0
SKIP_FACTORY=0
DRY_RUN=0
KEEP_ARTIFACTS=0

WAKE_DELAY="${E2E_WAKE_DELAY:-1.8}"
REPLY_TIMEOUT="${E2E_REPLY_TIMEOUT:-20}"
VOICE_RETRIES="${E2E_VOICE_RETRIES:-1}"
ANNOUNCE_PAUSE="${E2E_ANNOUNCE_PAUSE:-0.6}"
CUSTOM_CMD_DELAY="${E2E_CUSTOM_CMD_DELAY:-1.0}"
MEDIA_PLAYBACK_TIMEOUT="${E2E_MEDIA_PLAYBACK_TIMEOUT:-20}"
MEDIA_RESUME_TIMEOUT="${E2E_MEDIA_RESUME_TIMEOUT:-18}"
MEDIA_MIN_PLAY_SECONDS="${E2E_MEDIA_MIN_PLAY_SECONDS:-15}"
MEDIA_RESUME_PLAY_SECONDS="${E2E_MEDIA_RESUME_PLAY_SECONDS:-10}"
MEDIA_NO_RESUME_HOLD_SECONDS="${E2E_MEDIA_NO_RESUME_HOLD_SECONDS:-5}"
LONG_TTS_START_DELAY="${E2E_LONG_TTS_START_DELAY:-1.5}"
INTERRUPT_REPLY_TIMEOUT="${E2E_INTERRUPT_REPLY_TIMEOUT:-15}"
FACTORY_SPEECH_DELAY="${E2E_FACTORY_SPEECH_DELAY:-2.0}"
FACTORY_REPLY_TIMEOUT="${E2E_FACTORY_REPLY_TIMEOUT:-30}"
FACTORY_RESUME_TIMEOUT="${E2E_FACTORY_RESUME_TIMEOUT:-30}"

usage() {
  awk 'NR==1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$0"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --server) BASE_URL="$2"; shift 2 ;;
    --server=*) BASE_URL="${1#*=}"; shift ;;
    --token) ADMIN_TOKEN="$2"; shift 2 ;;
    --token=*) ADMIN_TOKEN="${1#*=}"; shift ;;
    --device) REQUESTED_DEVICE="$2"; shift 2 ;;
    --device=*) REQUESTED_DEVICE="${1#*=}"; shift ;;
    --wake-word) WAKE_WORD="$2"; shift 2 ;;
    --wake-word=*) WAKE_WORD="${1#*=}"; shift ;;
    --voice) SAY_VOICE="$2"; shift 2 ;;
    --voice=*) SAY_VOICE="${1#*=}"; shift ;;
    --rate) SAY_RATE="$2"; shift 2 ;;
    --rate=*) SAY_RATE="${1#*=}"; shift ;;
    --custom-wake-word) CUSTOM_WAKE_WORD="$2"; shift 2 ;;
    --custom-wake-word=*) CUSTOM_WAKE_WORD="${1#*=}"; shift ;;
    --music-query) MUSIC_QUERY="$2"; shift 2 ;;
    --music-query=*) MUSIC_QUERY="${1#*=}"; shift ;;
    --factory-query) FACTORY_QUERY="$2"; shift 2 ;;
    --factory-query=*) FACTORY_QUERY="${1#*=}"; shift ;;
    --factory-long-query) FACTORY_LONG_QUERY="$2"; shift 2 ;;
    --factory-long-query=*) FACTORY_LONG_QUERY="${1#*=}"; shift ;;
    --mock-host) MOCK_HOST="$2"; shift 2 ;;
    --mock-host=*) MOCK_HOST="${1#*=}"; shift ;;
    --skip-custom-wake) SKIP_CUSTOM_WAKE=1; shift ;;
    --skip-music) SKIP_MUSIC=1; shift ;;
    --skip-factory) SKIP_FACTORY=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --keep-artifacts) KEEP_ARTIFACTS=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "未知选项: $1" >&2; usage >&2; exit 2 ;;
  esac
done

BASE_URL="${BASE_URL%/}"

# Test constants
E2E_ECHO_KEYWORD="固定回复测试"
E2E_ECHO_REPLY="固定回复测试成功"
E2E_ECHO_RULE_ID="e2e-echo-rule"
E2E_WEBHOOK_KEYWORD="网络消息测试"
E2E_WEBHOOK_REPLY="网络消息测试成功"
E2E_WEBHOOK_RULE_ID="e2e-webhook-rule"
LONG_TTS_TEXT="这是一段用于验证长文本播报被语音指令打断的测试内容，音箱会持续朗读这些文字较长时间。如果在朗读过程中出现新的唤醒指令，旧的长文本播报应当立即终止，而不应该继续播放，也不应该在之后自动恢复。为了确认测试验证的是真正的打断，而不是等待整段文字播放结束，这段文字需要持续朗读几十秒以上，感谢您的收听。"

PASS=0
FAIL=0
SKIP=0
RESULTS=()
TEST_NAME=""
LAST_VOICE_EVENT=""
SSE_MARK=0
SSE_PID=""
MOCK_PID=""
MOCK_PORT=""
MOCK_LOG=""
HEALTH_OK=0
MODIFIED_ECHO=0
MODIFIED_WEBHOOK=0
MODIFIED_DND=0
MODIFIED_VOICE=0
MODIFIED_PROVIDER=0
DEVICE_ID=""
DEVICE_JSON=""
ORIG_PROVIDER=""
MEDIA_SKILL=""
MEDIA_ITEM_FILE=""
MEDIA_SKIP_REASON=""
MEDIA_TITLE=""
MEDIA_SESSION_ID=""

if [[ "$WAKE_WORD" == "$CUSTOM_WAKE_WORD" ]]; then
  echo "错误: --wake-word 与 --custom-wake-word 不能相同" >&2
  exit 2
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/xa-e2e.XXXXXX")"
HELPER_PY="$TMP_DIR/e2e_helper.py"
MOCK_PY="$TMP_DIR/mock_webhook.py"
SSE_FILE="$TMP_DIR/sse.log"
SSE_ERR="$TMP_DIR/sse.err"
ECHO_BACKUP="$TMP_DIR/backups/echo.json"
WEBHOOK_BACKUP="$TMP_DIR/backups/webhook.json"
DND_BACKUP="$TMP_DIR/backups/dnd.json"
VOICE_BACKUP="$TMP_DIR/backups/voice_engine.json"
DEPLOY_JSON=""
mkdir -p "$TMP_DIR/backups"

cat > "$HELPER_PY" <<'PY'
#!/usr/bin/env python3
import json, os, re, socket, sys, time, urllib.error, urllib.parse, urllib.request

BASE = os.environ.get("E2E_BASE", "http://127.0.0.1:37890").rstrip("/")
TOKEN = os.environ.get("E2E_TOKEN", "")
DEV = os.environ.get("E2E_DEVICE_ID", "")
SSE_FILE = os.environ.get("E2E_SSE_FILE", "")
ENV = os.environ


def _headers():
    h = {"Content-Type": "application/json"}
    if TOKEN:
        h["Authorization"] = f"Bearer {TOKEN}"
    return h


def raw_request(method, path, body=None, timeout=180):
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        elif isinstance(body, str):
            data = body.encode("utf-8")
        else:
            data = body
    req = urllib.request.Request(BASE + path, data=data, method=method, headers=_headers())
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as err:
        return err.code, err.read().decode("utf-8", "replace")


def api_json(method, path, body=None, timeout=180):
    status, raw = raw_request(method, path, body, timeout)
    if status >= 400:
        raise RuntimeError(f"HTTP {status} {method} {path}: {raw[:600]}")
    if not raw.strip():
        return {}
    try:
        return json.loads(raw)
    except Exception as err:
        raise RuntimeError(f"invalid JSON from {method} {path}: {err}: {raw[:300]}")


def make_ctx(data):
    # `e` is an alias of `d` so the same expressions work with sse-wait and check.
    ctx = {"d": data, "e": data, "DEV": DEV, "ENV": ENV, "json": json}
    if isinstance(data, list):
        dev = None
        for item in data:
            if isinstance(item, dict) and item.get("device_id") == DEV:
                dev = item
                break
        ctx["dev"] = dev or {}
    elif isinstance(data, dict) and isinstance(data.get("devices"), list):
        qdev = None
        for item in data["devices"]:
            if isinstance(item, dict) and item.get("device_id") == DEV:
                qdev = item
                break
        ctx["qdev"] = qdev or {}
    return ctx


def eval_expr(expr, data):
    return bool(eval(expr, {"__builtins__": __builtins__}, make_ctx(data)))


def eval_sse(expr, data):
    ctx = {"e": data, "d": data, "DEV": DEV, "ENV": ENV, "json": json}
    return bool(eval(expr, {"__builtins__": __builtins__}, ctx))


def parse_sse(raw):
    text = raw.decode("utf-8", "replace").replace("\r\n", "\n")
    out = []
    for block in text.split("\n\n"):
        ev = None
        datas = []
        for line in block.split("\n"):
            if line.startswith("event:"):
                ev = line[6:].strip()
            elif line.startswith("data:"):
                datas.append(line[5:].strip())
        if ev and datas:
            try:
                out.append((ev, json.loads("\n".join(datas))))
            except Exception:
                pass
    return out


def as_bool(v):
    return str(v).strip().lower() in ("1", "true", "yes", "on")


def cmd_api(args):
    method = args[0].upper()
    path = args[1]
    body = None
    if len(args) > 2:
        if args[2] == "-":
            body = sys.stdin.buffer.read()
        else:
            with open(args[2], "rb") as f:
                body = f.read()
    status, raw = raw_request(method, path, body)
    if status >= 400:
        sys.stderr.write(f"[api] {method} {path} -> HTTP {status}: {raw[:800]}\n")
        return 1
    sys.stdout.write(raw)
    if raw and not raw.endswith("\n"):
        sys.stdout.write("\n")
    return 0


def cmd_get(args):
    data = json.load(sys.stdin)
    cur = data
    for part in args[0].split("."):
        if cur is None:
            break
        if isinstance(cur, list):
            try:
                cur = cur[int(part)]
            except Exception:
                cur = None
        elif isinstance(cur, dict):
            cur = cur.get(part)
        else:
            cur = None
    if cur is None:
        return 0
    if isinstance(cur, str):
        print(cur)
    elif isinstance(cur, bool):
        print("true" if cur else "false")
    elif isinstance(cur, (int, float)):
        print(cur)
    else:
        print(json.dumps(cur, ensure_ascii=False))
    return 0


def cmd_dev_get(args):
    devs = api_json("GET", "/api/v1/devices")
    dev = {}
    for item in devs:
        if isinstance(item, dict) and item.get("device_id") == DEV:
            dev = item
            break
    cur = dev
    for part in args[0].split("."):
        if cur is None:
            break
        if isinstance(cur, list):
            try:
                cur = cur[int(part)]
            except Exception:
                cur = None
        elif isinstance(cur, dict):
            cur = cur.get(part)
        else:
            cur = None
    if cur is None:
        return 0
    if isinstance(cur, str):
        print(cur)
    elif isinstance(cur, bool):
        print("true" if cur else "false")
    elif isinstance(cur, (int, float)):
        print(cur)
    else:
        print(json.dumps(cur, ensure_ascii=False))
    return 0


def cmd_pick_device(args):
    requested = args[0] if args else ""
    devs = api_json("GET", "/api/v1/devices")
    chosen = None
    if requested:
        for d in devs:
            if d.get("device_id") == requested:
                chosen = d
                break
        if chosen is None:
            sys.stderr.write(f"未找到设备 {requested}\n")
            return 1
        if not chosen.get("online"):
            sys.stderr.write(f"设备 {requested} 当前离线\n")
            return 1
    else:
        online = [d for d in devs if d.get("online")]
        agents = [d for d in online if d.get("mode") == "agent"]
        if len(agents) == 1:
            chosen = agents[0]
        elif len(online) == 1:
            chosen = online[0]
        elif not online:
            sys.stderr.write("没有在线音箱，请确认 xa-agent 已连接或小米云端在线\n")
            return 1
        else:
            ids = ", ".join(d.get("device_id", "?") for d in online)
            sys.stderr.write(f"存在多个在线音箱（{ids}），请使用 --device 指定\n")
            return 1
    print(json.dumps(chosen, ensure_ascii=False))
    return 0


def cmd_check(args):
    raw = sys.stdin.read()
    data = json.loads(raw) if raw.strip() else {}
    try:
        ok = eval_expr(args[0], data)
    except Exception as err:
        sys.stderr.write(f"[check] 表达式执行失败: {err}\n")
        return 2
    if not ok:
        sys.stderr.write(f"[check] 条件不成立: {args[0]}\n")
        return 1
    return 0


def cmd_http_wait(args):
    path = args[0]
    timeout = float(args[1])
    expr = args[2]
    deadline = time.time() + timeout
    last = None
    while True:
        try:
            data = api_json("GET", path)
            last = data
            try:
                if eval_expr(expr, data):
                    print(json.dumps(data, ensure_ascii=False))
                    return 0
            except Exception as err:
                last = f"expr error: {err}"
        except Exception as err:
            last = str(err)
        if time.time() >= deadline:
            sys.stderr.write(f"[http-wait] 超时 {timeout}s {path} expr={expr} last={str(last)[:700]}\n")
            return 1
        time.sleep(0.25)


def cmd_http_hold(args):
    path = args[0]
    duration = float(args[1])
    expr = args[2]
    deadline = time.time() + duration
    last_data = None
    last_err = None
    while True:
        try:
            data = api_json("GET", path)
        except Exception as err:
            last_data = None
            last_err = str(err)
        else:
            last_data = data
            try:
                ok = eval_expr(expr, data)
            except Exception as err:
                sys.stderr.write(f"[http-hold] 表达式执行失败: {err}\n")
                return 2
            if not ok:
                sys.stderr.write(f"[http-hold] 条件中断 {path} expr={expr} last={str(data)[:700]}\n")
                return 1
        if time.time() >= deadline:
            if last_data is None:
                sys.stderr.write(f"[http-hold] 请求失败 {path}: {last_err}\n")
                return 1
            print(json.dumps(last_data, ensure_ascii=False))
            return 0
        time.sleep(0.25)


def cmd_sse_wait(args):
    offset = int(args[0])
    timeout = float(args[1])
    event_name = args[2]
    expr = args[3]
    deadline = time.time() + timeout
    last_err = None
    while True:
        raw = b""
        try:
            with open(SSE_FILE, "rb") as f:
                f.seek(offset)
                raw = f.read()
        except FileNotFoundError:
            pass
        for ev, data in parse_sse(raw):
            if ev != event_name:
                continue
            try:
                if eval_sse(expr, data):
                    print(json.dumps(data, ensure_ascii=False))
                    return 0
            except Exception as err:
                last_err = str(err)
        if time.time() >= deadline:
            sys.stderr.write(f"[sse-wait] 超时 {timeout}s event={event_name} expr={expr} err={last_err}\n")
            return 1
        time.sleep(0.2)


def cmd_echo_sanitize(_args):
    cfg = api_json("GET", "/api/v1/skills/echo/config")
    items = cfg.get("items") or []
    kept = [i for i in items if not str(i.get("id", "")).startswith("e2e-")]
    if len(kept) != len(items):
        cfg["items"] = kept
        cfg = api_json("PUT", "/api/v1/skills/echo/config", cfg)
    print(json.dumps(cfg, ensure_ascii=False))
    return 0


def cmd_echo_add_rule(args):
    keyword, reply = args[0], args[1]
    rule_id = args[2] if len(args) > 2 else "e2e-echo-rule"
    cfg = api_json("GET", "/api/v1/skills/echo/config")
    items = [i for i in (cfg.get("items") or []) if i.get("id") != rule_id]
    items.append({
        "id": rule_id,
        "name": "E2E 固定回复测试",
        "keywords": [keyword],
        "reply": reply,
        "enabled": True,
    })
    cfg["items"] = items
    cfg = api_json("PUT", "/api/v1/skills/echo/config", cfg)
    print(json.dumps(cfg, ensure_ascii=False))
    return 0


def cmd_webhook_sanitize(_args):
    cfg = api_json("GET", "/api/v1/skills/webhook/config")
    rules = cfg.get("rules") or []
    kept = [r for r in rules if not str(r.get("id", "")).startswith("e2e-")]
    if len(kept) != len(rules):
        cfg["rules"] = kept
        cfg = api_json("PUT", "/api/v1/skills/webhook/config", cfg)
    print(json.dumps(cfg, ensure_ascii=False))
    return 0


def cmd_webhook_set_rule(args):
    url, keyword, rule_id = args[0], args[1], args[2]
    cfg = api_json("GET", "/api/v1/skills/webhook/config")
    rules = [r for r in (cfg.get("rules") or []) if r.get("id") != rule_id]
    rules.append({
        "id": rule_id,
        "name": "E2E Webhook 测试",
        "keywords": [keyword],
        "regex": [],
        "method": "POST",
        "url": url,
        "body_template": '{"text":"{{text}}","device_id":"{{device_id}}","dialog_id":"{{dialog_id}}"}',
        "headers": {},
        "timeout_ms": 5000,
        "fallback_reply": "",
        "ignore_response": False,
    })
    cfg["rules"] = rules
    cfg = api_json("PUT", "/api/v1/skills/webhook/config", cfg)
    print(json.dumps(cfg, ensure_ascii=False))
    return 0


def cmd_dnd_apply(args):
    backup_file = args[0]
    enabled = as_bool(args[1])
    all_day = as_bool(args[2])
    resume = as_bool(args[3])
    with open(backup_file, "r", encoding="utf-8") as f:
        orig = json.load(f)
    if all_day:
        schedule = {
            str(d): {"enabled": True, "start_time": "00:00", "end_time": "00:00"}
            for d in range(1, 8)
        }
        start = end = "00:00"
    else:
        schedule = orig.get("schedule") or {}
        start = orig.get("start_time", "23:00")
        end = orig.get("end_time", "07:30")
    policy = {
        "enabled": enabled,
        "start_time": start,
        "end_time": end,
        "schedule": schedule,
        "resume_music_after_interrupt": resume,
    }
    result = api_json("PUT", "/api/v1/system/dnd", policy)
    print(json.dumps(result, ensure_ascii=False))
    return 0


def cmd_voice_engine_merge(args):
    backup_file, wake_word = args[0], args[1]
    with open(backup_file, "r", encoding="utf-8") as f:
        snapshot = json.load(f)
    settings = snapshot.get("settings", snapshot) if isinstance(snapshot, dict) else {}
    settings = json.loads(json.dumps(settings))
    settings["enabled"] = True
    settings["wake_mode"] = "custom"
    words = list(settings.get("global_wake_words") or [])
    if wake_word not in words:
        words.append(wake_word)
    settings["global_wake_words"] = words
    if not str(settings.get("url") or "").strip():
        settings["url"] = "ws://127.0.0.1:37900/ws"
    result = api_json("PUT", "/api/v1/system/voice-engine", settings)
    print(json.dumps(result, ensure_ascii=False))
    return 0


def cmd_voice_engine_restore(args):
    backup_file = args[0]
    with open(backup_file, "r", encoding="utf-8") as f:
        snapshot = json.load(f)
    settings = snapshot.get("settings", snapshot) if isinstance(snapshot, dict) else {}
    settings = json.loads(json.dumps(settings))
    result = api_json("PUT", "/api/v1/system/voice-engine", settings)
    print(json.dumps(result, ensure_ascii=False))
    return 0


def _entry_blob(entry):
    # Search the whole structured record so assertions work with both legacy
    # plain-text skill lines and the refactored JSON log schema (message/event/fields).
    return json.dumps(entry, ensure_ascii=False)


def cmd_logs_has(args):
    skill = args[0]
    since_ms = int(args[1])
    needle = args[2]
    timeout = float(args[3]) if len(args) > 3 else 0.0
    safe_skill = urllib.parse.quote(skill, safe="")
    deadline = time.time() + timeout
    while True:
        try:
            data = api_json("GET", f"/api/v1/skills/{safe_skill}/logs?tail=500")
            matches = []
            for entry in data.get("logs") or []:
                if int(entry.get("ts_ms") or 0) >= since_ms and needle in _entry_blob(entry):
                    matches.append(entry)
            if matches:
                print(json.dumps(matches, ensure_ascii=False))
                return 0
        except Exception as err:
            if time.time() >= deadline:
                sys.stderr.write(f"[logs-has] {skill} logs failed: {err}\n")
                return 1
        if time.time() >= deadline:
            return 1
        time.sleep(0.25)


def cmd_logs_match(args):
    skill = args[0]
    since_ms = int(args[1])
    pattern = args[2]
    timeout = float(args[3]) if len(args) > 3 else 0.0
    safe_skill = urllib.parse.quote(skill, safe="")
    rx = re.compile(pattern)
    deadline = time.time() + timeout
    while True:
        try:
            data = api_json("GET", f"/api/v1/skills/{safe_skill}/logs?tail=500")
            matches = []
            for entry in data.get("logs") or []:
                if int(entry.get("ts_ms") or 0) >= since_ms and rx.search(_entry_blob(entry)):
                    matches.append(entry)
            if matches:
                print(json.dumps(matches, ensure_ascii=False))
                return 0
        except Exception as err:
            if time.time() >= deadline:
                sys.stderr.write(f"[logs-match] {skill} logs failed: {err}\n")
                return 1
        if time.time() >= deadline:
            return 1
        time.sleep(0.25)


def _server_logs(query):
    path = "/api/v1/logs?tail=2000"
    if query:
        path += "&" + query.lstrip("&?")
    return api_json("GET", path).get("logs") or []


def cmd_server_logs(args):
    query = args[0] if args else ""
    since_ms = int(args[1]) if len(args) > 1 and args[1] else 0
    entries = [e for e in _server_logs(query) if int(e.get("ts_ms") or 0) >= since_ms]
    print(json.dumps(entries, ensure_ascii=False))
    return 0


def cmd_server_log_wait(args):
    query = args[0]
    since_ms = int(args[1])
    timeout = float(args[2])
    expr = args[3] if len(args) > 3 else "True"
    deadline = time.time() + timeout
    last_err = None
    while True:
        try:
            data = _server_logs(query)
            matches = []
            for entry in data:
                if int(entry.get("ts_ms") or 0) < since_ms:
                    continue
                try:
                    if eval_expr(expr, entry):
                        matches.append(entry)
                except Exception as err:
                    last_err = str(err)
            if matches:
                print(json.dumps(matches, ensure_ascii=False))
                return 0
        except Exception as err:
            last_err = str(err)
        if time.time() >= deadline:
            sys.stderr.write(f"[server-log-wait] 超时 {timeout}s query={query} since={since_ms} expr={expr} last_err={last_err}\n")
            return 1
        time.sleep(0.25)


def cmd_now_ms(_args):
    print(int(time.time() * 1000))
    return 0


def cmd_free_port(_args):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("0.0.0.0", 0))
        print(s.getsockname()[1])
    return 0


def cmd_wait_port(args):
    port = int(args[0])
    timeout = float(args[1]) if len(args) > 1 else 5.0
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.3):
                return 0
        except OSError:
            time.sleep(0.1)
    return 1


def cmd_mock_received(args):
    log_path = args[0]
    keyword = args[1]
    device_id = args[2]
    timeout = float(args[3]) if len(args) > 3 else 1.0
    deadline = time.time() + timeout
    while True:
        try:
            with open(log_path, "r", encoding="utf-8") as f:
                lines = f.readlines()
        except FileNotFoundError:
            lines = []
        for line in lines:
            line = line.strip()
            if not line:
                continue
            try:
                rec = json.loads(line)
            except Exception:
                continue
            body = rec.get("body") or ""
            matched = keyword in body and device_id in body
            if not matched:
                try:
                    parsed = json.loads(body)
                    if isinstance(parsed, dict):
                        matched = (
                            keyword in str(parsed.get("text") or "")
                            and str(parsed.get("device_id") or "") == device_id
                        )
                except Exception:
                    pass
            if matched:
                print(json.dumps(rec, ensure_ascii=False))
                return 0
        if time.time() >= deadline:
            return 1
        time.sleep(0.2)


def cmd_pick_music_track(args):
    query = args[0] if args else ""
    tracks = []

    def search(q):
        path = "/skills/music/api/search?q=" + urllib.parse.quote(q, safe="")
        data = api_json("GET", path, timeout=30)
        return data.get("tracks") or []

    if query:
        try:
            tracks = search(query)
        except Exception:
            tracks = []
    if not tracks:
        try:
            tracks = search("")
        except Exception:
            tracks = []
    if not tracks:
        try:
            pls = api_json("GET", "/skills/music/api/playlists", timeout=30).get("playlists") or []
            for p in pls[:3]:
                sid = urllib.parse.quote(str(p.get("server_id", "")), safe="")
                pid = urllib.parse.quote(str(p.get("playlist_id", "")), safe="")
                ts = api_json("GET", f"/skills/music/api/playlists/{sid}/{pid}/tracks", timeout=30).get("tracks") or []
                if ts:
                    tracks.extend(ts)
                    break
        except Exception:
            pass
    if not tracks:
        sys.stderr.write("未在音乐库中找到可播放曲目\n")
        return 1
    long_tracks = [t for t in tracks if int(float(t.get("duration_sec") or 0)) >= 60]
    chosen = (long_tracks or tracks)[0]
    print(json.dumps(chosen, ensure_ascii=False))
    return 0


def cmd_pick_radio(_args):
    cfg = api_json("GET", "/skills/radio/api/config", timeout=30)
    stations = cfg.get("stations") or []
    if not stations:
        sys.stderr.write("未配置任何电台频道\n")
        return 1
    default_id = cfg.get("default_station_id")
    chosen = None
    for s in stations:
        if str(s.get("content_id")) == str(default_id):
            chosen = s
            break
    chosen = chosen or stations[0]
    out = {
        "content_id": str(chosen.get("content_id")),
        "province_code": str(chosen.get("province_code") or "0"),
        "title": str(chosen.get("title") or ""),
    }
    print(json.dumps(out, ensure_ascii=False))
    return 0


COMMANDS = {
    "api": cmd_api,
    "get": cmd_get,
    "dev-get": cmd_dev_get,
    "pick-device": cmd_pick_device,
    "check": cmd_check,
    "http-wait": cmd_http_wait,
    "http-hold": cmd_http_hold,
    "sse-wait": cmd_sse_wait,
    "echo-sanitize": cmd_echo_sanitize,
    "echo-add-rule": cmd_echo_add_rule,
    "webhook-sanitize": cmd_webhook_sanitize,
    "webhook-set-rule": cmd_webhook_set_rule,
    "dnd-apply": cmd_dnd_apply,
    "voice-engine-merge": cmd_voice_engine_merge,
    "voice-engine-restore": cmd_voice_engine_restore,
    "logs-has": cmd_logs_has,
    "logs-match": cmd_logs_match,
    "server-logs": cmd_server_logs,
    "server-log-wait": cmd_server_log_wait,
    "now-ms": cmd_now_ms,
    "free-port": cmd_free_port,
    "wait-port": cmd_wait_port,
    "mock-received": cmd_mock_received,
    "pick-music-track": cmd_pick_music_track,
    "pick-radio": cmd_pick_radio,
}


def main():
    if len(sys.argv) < 2 or sys.argv[1] in ("-h", "--help"):
        print("internal helper for voice-e2e.sh")
        return 0
    fn = COMMANDS.get(sys.argv[1])
    if fn is None:
        sys.stderr.write(f"unknown helper command: {sys.argv[1]}\n")
        return 2
    try:
        return fn(sys.argv[2:])
    except SystemExit as exc:
        return exc.code if isinstance(exc.code, int) else 1
    except Exception as err:
        sys.stderr.write(f"[helper:{sys.argv[1]}] {err}\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
PY

cat > "$MOCK_PY" <<'PY'
#!/usr/bin/env python3
import http.server
import json
import socketserver
import sys
import time

port = int(sys.argv[1])
log_path = sys.argv[2]
reply = sys.argv[3] if len(sys.argv) > 3 else "ok"


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def _handle(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace") if length else ""
        rec = {
            "method": self.command,
            "path": self.path,
            "body": body,
            "ts_ms": int(time.time() * 1000),
        }
        with open(log_path, "a", encoding="utf-8") as f:
            f.write(json.dumps(rec, ensure_ascii=False) + "\n")
        data = reply.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_POST = _handle
    do_GET = _handle


class Server(http.server.ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def server_bind(self):
        # Standalone HTTPServer.server_bind calls socket.getfqdn(), which may block
        # for seconds on DNS and delay listen(); bind/listen directly instead.
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = str(host)
        self.server_port = port


Server(("0.0.0.0", port), Handler).serve_forever()
PY

export E2E_BASE="$BASE_URL"
export E2E_TOKEN="$ADMIN_TOKEN"
export E2E_SSE_FILE="$SSE_FILE"
export E2E_DEVICE_ID=""
export E2E_ECHO_KEYWORD="$E2E_ECHO_KEYWORD"
export E2E_ECHO_REPLY="$E2E_ECHO_REPLY"
export E2E_WEBHOOK_KEYWORD="$E2E_WEBHOOK_KEYWORD"
export E2E_WEBHOOK_REPLY="$E2E_WEBHOOK_REPLY"
export E2E_CUSTOM_WAKE_WORD="$CUSTOM_WAKE_WORD"
export E2E_MEDIA_SKILL=""
export E2E_MEDIA_SESSION_ID=""
export E2E_ORIG_PROVIDER=""

xe() {
  python3 "$HELPER_PY" "$@"
}

pass_test() {
  PASS=$((PASS + 1))
  RESULTS+=("PASS|${TEST_NAME}|$1")
  echo "  [PASS] ${TEST_NAME}: $1"
  return 0
}

fail_test() {
  FAIL=$((FAIL + 1))
  RESULTS+=("FAIL|${TEST_NAME}|$1")
  echo "  [FAIL] ${TEST_NAME}: $1" >&2
  return 0
}

skip_test() {
  SKIP=$((SKIP + 1))
  RESULTS+=("SKIP|${TEST_NAME}|$1")
  echo "  [SKIP] ${TEST_NAME}: $1"
  return 0
}

die() {
  echo "错误: $*" >&2
  exit 2
}

expect_valid() {
  local json="$1" expr="$2" msg="$3"
  if ! printf '%s' "$json" | xe check "$expr" >/dev/null 2>&1; then
    fail_test "${msg}（实际）: ${json}"
    return 1
  fi
  return 0
}

say_text() {
  local text="$1"
  if [[ -n "$SAY_RATE" ]]; then
    say -v "$SAY_VOICE" -r "$SAY_RATE" "$text"
  else
    say -v "$SAY_VOICE" "$text"
  fi
}

announce_test() {
  local label="$1" title="$2" expect="$3"
  TEST_NAME="$title"
  # 每个用例开始前先让音箱安静，避免上一用例残留的播报/媒体干扰。
  quiet_speaker
  local line="${label}，${title}。预期：${expect}。"
  echo
  echo "=== ${label}：${title} ==="
  echo "    预期：${expect}"
  say_text "$line"
  sleep "$ANNOUNCE_PAUSE"
}

wait_activity_idle() {
  local timeout="${1:-10}"
  xe http-wait /api/v1/devices "$timeout" 'dev.get("activity") is None' >/dev/null 2>&1 || true
  xe http-wait /api/v1/system/queue "$timeout" 'qdev.get("active") is not True and int(qdev.get("pending_count") or 0)==0' >/dev/null 2>&1 || true
}

sse_mark() {
  if [[ -f "$SSE_FILE" ]]; then
    SSE_MARK=$(wc -c < "$SSE_FILE" | tr -d '[:space:]')
  else
    SSE_MARK=0
  fi
}

inject_quiet() {
  printf '{"device_id":"%s","text":"安静"}' "$DEVICE_ID" | xe api POST /api/v1/voice/inject - >/dev/null 2>&1 || true
}

quiet_speaker() {
  inject_quiet
  sleep 0.4
  xe http-wait /api/v1/devices 10 \
    'dev.get("activity") is None and dev.get("active_media") is None and dev.get("playback_status")!="playing"' >/dev/null 2>&1 || true
  xe http-wait /api/v1/system/queue 10 \
    'qdev.get("active") is not True and int(qdev.get("pending_count") or 0)==0' >/dev/null 2>&1 || true
  sleep 0.3
}

stop_all_playback() {
  quiet_speaker
}

# 语音指令统一入口：唤醒 -> 说指令 -> 等待 voice_activity 事件并校验表达式。
# 第 3 个参数 skip_idle=1 时跳过“等待空闲”（用于长文本播报中断场景）。
voice_say_expect() {
  local cmd="$1" expr="$2" skip_idle="${3:-0}" timeout="${4:-$REPLY_TIMEOUT}" attempts="${5:-$((VOICE_RETRIES + 1))}"
  local attempt=1 max="$attempts" ev=""
  LAST_VOICE_EVENT=""
  while (( attempt <= max )); do
    if [[ "$skip_idle" != "1" ]]; then
      wait_activity_idle 10
      sleep 0.2
    fi
    sse_mark
    say_text "$WAKE_WORD"
    sleep "$WAKE_DELAY"
    say_text "$cmd"
    if ev=$(xe sse-wait "$SSE_MARK" "$timeout" voice_activity "e.get('device_id')==DEV" 2>/dev/null); then
      LAST_VOICE_EVENT="$ev"
      if printf '%s' "$ev" | xe check "$expr" >/dev/null 2>&1; then
        return 0
      fi
      echo "  [warn] 第 ${attempt}/${max} 次语音响应不符合预期: ${ev}" >&2
    else
      echo "  [warn] 第 ${attempt}/${max} 次未检测到语音指令响应（唤醒词或识别未命中）" >&2
    fi
    attempt=$((attempt + 1))
    sleep 0.5
  done
  return 1
}

media_available() {
  [[ -n "$MEDIA_SKILL" ]]
}

media_voice_command() {
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    if [[ -n "$MUSIC_QUERY" ]]; then
      printf '本地播放%s' "$MUSIC_QUERY"
    else
      printf '本地播放音乐'
    fi
  elif [[ "$MEDIA_SKILL" == "radio" ]]; then
    printf '打开电台'
  fi
}

media_start() {
  media_available || return 1
  local cmd expr mark_ms logs
  cmd=$(media_voice_command)
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    expr='e.get("matched_skill")=="music" and e.get("handled") is True'
  else
    expr='e.get("matched_skill")=="radio" and e.get("handled") is True'
  fi
  echo "  语音媒体指令：${cmd}"
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "$cmd" "$expr"; then
    echo "  语音启动媒体失败（指令：${cmd}，最后事件：${LAST_VOICE_EVENT:-无}）" >&2
    return 1
  fi
  if ! xe http-wait /api/v1/devices 15 \
    "((dev.get('active_media') or {}).get('state')=='playing') and ((dev.get('active_media') or {}).get('owner_id')==ENV['E2E_MEDIA_SKILL'])" \
    >/dev/null 2>&1; then
    echo "  语音启动后媒体未进入 playing（active_media=$(xe dev-get active_media 2>/dev/null)）" >&2
    return 1
  fi
  if ! xe http-wait /api/v1/devices "$MEDIA_PLAYBACK_TIMEOUT" 'dev.get("playback_status")=="playing"' >/dev/null 2>&1; then
    echo "  语音启动后音箱未报告 playing（playback_status=$(xe dev-get playback_status 2>/dev/null)）" >&2
    return 1
  fi
  if ! logs=$(xe server-log-wait "event=media.started&skill_id=${MEDIA_SKILL}" "$mark_ms" 5 "e.get('media_session_id')" 2>/dev/null); then
    echo "  日志中未找到 media.started（skill=${MEDIA_SKILL}）" >&2
    return 1
  fi
  MEDIA_SESSION_ID=$(printf '%s' "$logs" | xe get -1.media_session_id 2>/dev/null || true)
  export E2E_MEDIA_SESSION_ID="$MEDIA_SESSION_ID"
  MEDIA_TITLE=$(xe dev-get active_media.title 2>/dev/null || true)
  return 0
}

ensure_media_playing() {
  media_available || return 1
  local state owner
  state=$(xe dev-get active_media.state 2>/dev/null || true)
  owner=$(xe dev-get active_media.owner_id 2>/dev/null || true)
  if [[ "$state" == "playing" && "$owner" == "$MEDIA_SKILL" ]]; then
    if [[ -z "$MEDIA_SESSION_ID" ]]; then
      MEDIA_SESSION_ID=$(xe server-logs "event=media.started&skill_id=${MEDIA_SKILL}" 2>/dev/null | xe get -1.media_session_id 2>/dev/null || true)
      export E2E_MEDIA_SESSION_ID="$MEDIA_SESSION_ID"
    fi
    return 0
  fi
  media_start
}

# 确认媒体在指定秒数内持续保持 playing（默认 15 秒），确保后续续播断言有足够播放进度。
media_wait_playing_for() {
  local seconds="${1:-$MEDIA_MIN_PLAY_SECONDS}"
  local expr="((dev.get('active_media') or {}).get('state')=='playing') and ((dev.get('active_media') or {}).get('owner_id')==ENV['E2E_MEDIA_SKILL'])"
  if ! xe http-hold /api/v1/devices "$seconds" "$expr" >/dev/null 2>&1; then
    echo "  [warn] 媒体未能在 ${seconds} 秒内持续保持播放（active_media=$(xe dev-get active_media 2>/dev/null)）" >&2
    return 1
  fi
  return 0
}

wait_resumed_playing() {
  xe http-wait /api/v1/devices "$MEDIA_PLAYBACK_TIMEOUT" \
    "((dev.get('active_media') or {}).get('state')=='playing') and ((dev.get('active_media') or {}).get('owner_id')==ENV['E2E_MEDIA_SKILL']) and dev.get('playback_status')=='playing'" \
    >/dev/null 2>&1
}

no_resume_requested_since() {
  local mark_ms="$1" entries
  entries=$(xe server-logs "event=media.resume.requested&skill_id=${MEDIA_SKILL}" "$mark_ms" 2>/dev/null || echo '[]')
  printf '%s' "$entries" | xe check 'len(d)==0' >/dev/null 2>&1
}

log_seek_ms() {
  local json="$1" raw ms
  raw=$(printf '%s' "$json" | xe get 0.fields.seek_ms 2>/dev/null || true)
  ms=$(printf '%s' "$raw" | sed -n 's/.*Some(\([0-9][0-9]*\)).*/\1/p')
  if [[ -z "$ms" && "$raw" =~ ^[0-9]+$ ]]; then
    ms="$raw"
  fi
  printf '%s' "$ms"
}

factory_supported() {
  [[ "$DEVICE_MODE" == "agent" ]] || return 1
  local provider
  provider=$(xe dev-get input_provider_active 2>/dev/null || true)
  [[ "$provider" == "xiaomi_aivs_hook" ]]
}

start_mock_webhook() {
  if [[ -n "$MOCK_PID" ]]; then
    return 0
  fi
  if ! MOCK_PORT=$(xe free-port); then
    return 1
  fi
  MOCK_LOG="$TMP_DIR/mock_webhook.log"
  : > "$MOCK_LOG"
  python3 -u "$MOCK_PY" "$MOCK_PORT" "$MOCK_LOG" "$E2E_WEBHOOK_REPLY" \
    >/dev/null 2>"$TMP_DIR/mock.err" &
  MOCK_PID=$!
  if ! xe wait-port "$MOCK_PORT" 5 >/dev/null 2>&1; then
    echo "  mock webhook 启动失败: $(cat "$TMP_DIR/mock.err" 2>/dev/null)" >&2
    return 1
  fi
  return 0
}

local_host_candidates() {
  local cands=()
  local h
  [[ -n "$MOCK_HOST" ]] && cands+=("$MOCK_HOST")
  local base_host=""
  if [[ "$BASE_URL" =~ ^https?://([^/:]+) ]]; then
    base_host="${BASH_REMATCH[1]}"
  fi
  local is_local=0
  case "$base_host" in
    127.0.0.1|localhost|::1) is_local=1 ;;
  esac
  local lan_ip=""
  local iface=""
  iface=$(route -n get default 2>/dev/null | awk '/interface:/{print $2; exit}')
  if [[ -n "$iface" ]]; then
    lan_ip=$(ipconfig getifaddr "$iface" 2>/dev/null || true)
  fi
  if [[ -z "$lan_ip" ]]; then
    lan_ip=$(ipconfig getifaddr en0 2>/dev/null || true)
  fi
  local in_docker="false"
  if [[ -n "$DEPLOY_JSON" ]]; then
    in_docker=$(printf '%s' "$DEPLOY_JSON" | xe get in_docker 2>/dev/null || echo false)
  fi
  if [[ "$in_docker" == "true" && "$is_local" == "1" ]]; then
    cands+=("host.docker.internal" "127.0.0.1")
  elif [[ "$is_local" == "1" ]]; then
    cands+=("127.0.0.1")
  fi
  [[ -n "$lan_ip" ]] && cands+=("$lan_ip")
  local seen=" "
  if [[ ${#cands[@]} -gt 0 ]]; then
    for h in "${cands[@]}"; do
      [[ -n "$h" ]] || continue
      if [[ "$seen" != *" $h "* ]]; then
        printf '%s\n' "$h"
        seen+="$h "
      fi
    done
  fi
}

cleanup() {
  trap - EXIT INT TERM
  echo
  echo "==> 清理并恢复环境..."
  if [[ "$DRY_RUN" != "1" && "$HEALTH_OK" == "1" && -n "$DEVICE_ID" ]]; then
    inject_quiet
    sleep 0.4
    xe http-wait /api/v1/devices 8 'dev.get("activity") is None and dev.get("active_media") is None' >/dev/null 2>&1 || true
  fi
  if [[ "$DRY_RUN" != "1" ]]; then
    if [[ "$MODIFIED_PROVIDER" == "1" && -n "$ORIG_PROVIDER" ]]; then
      if printf '{"provider_id":"%s"}' "$ORIG_PROVIDER" | xe api PUT "/api/v1/devices/${DEVICE_ID}/input-provider" - >/dev/null 2>&1; then
        xe http-wait /api/v1/devices 12 "dev.get('input_provider_active')==ENV['E2E_ORIG_PROVIDER']" >/dev/null 2>&1 || \
          echo "  [warn] 语音输入方案恢复等待超时（目标：${ORIG_PROVIDER}）" >&2
      else
        echo "  [warn] 恢复语音输入方案失败（目标：${ORIG_PROVIDER}）" >&2
      fi
      sleep 0.4
    fi
    if [[ "$MODIFIED_VOICE" == "1" && -f "$VOICE_BACKUP" ]]; then
      xe voice-engine-restore "$VOICE_BACKUP" >/dev/null 2>&1 || echo "  [warn] 恢复独立语音引擎配置失败" >&2
    fi
    if [[ "$MODIFIED_DND" == "1" && -f "$DND_BACKUP" ]]; then
      xe api PUT /api/v1/system/dnd "$DND_BACKUP" >/dev/null 2>&1 || echo "  [warn] 恢复 DND 配置失败" >&2
    fi
    if [[ "$MODIFIED_ECHO" == "1" && -f "$ECHO_BACKUP" ]]; then
      xe api PUT /api/v1/skills/echo/config "$ECHO_BACKUP" >/dev/null 2>&1 || echo "  [warn] 恢复 echo 配置失败" >&2
    fi
    if [[ "$MODIFIED_WEBHOOK" == "1" && -f "$WEBHOOK_BACKUP" ]]; then
      xe api PUT /api/v1/skills/webhook/config "$WEBHOOK_BACKUP" >/dev/null 2>&1 || echo "  [warn] 恢复 webhook 配置失败" >&2
    fi
  fi
  if [[ -n "$SSE_PID" ]]; then
    kill "$SSE_PID" 2>/dev/null || true
    wait "$SSE_PID" 2>/dev/null || true
  fi
  if [[ -n "$MOCK_PID" ]]; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
  fi
  if [[ "$KEEP_ARTIFACTS" == "1" || "$FAIL" -gt 0 ]]; then
    echo "临时目录已保留: $TMP_DIR"
  else
    rm -rf "$TMP_DIR"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ============================================================================
# 测试用例
# ============================================================================

test_echo() {
  TEST_NAME="简单技能回复"
  announce_test "测试一" "简单技能回复" "唤醒音箱并说出固定回复关键词，固定回复技能应命中并朗读预设回复"
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"] and ENV["E2E_ECHO_KEYWORD"] in (e.get("text") or "")'; then
    fail_test "固定回复技能未按预期响应（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  wait_activity_idle 6
  pass_test "固定回复技能命中并播报：${E2E_ECHO_REPLY}"
}

test_tts() {
  TEST_NAME="文字播报"
  announce_test "测试二" "文字播报" "通过 HTTP 接口下发文字，音箱朗读指定内容并正常结束"
  wait_activity_idle 6
  local resp
  if ! resp=$(printf '{"device_id":"%s","text":"文字播报测试成功"}' "$DEVICE_ID" | xe api POST /api/v1/speak - 2>/dev/null); then
    fail_test "HTTP 文字播报接口调用失败"
    return 0
  fi
  if ! expect_valid "$resp" 'd.get("ok") is True and d.get("accepted") is True and not d.get("skipped_reason")' "文字播报未被接受"; then
    return 0
  fi
  if ! xe http-wait /api/v1/devices 6 'dev.get("activity") is None' >/dev/null 2>&1; then
    fail_test "文字播报结束后设备仍未回到空闲状态"
    return 0
  fi
  pass_test "HTTP 文字播报已成功播报"
}

WEBHOOK_HOST=""
ensure_webhook_ready() {
  if [[ -n "$WEBHOOK_HOST" && -n "$MOCK_PID" && -n "$MOCK_LOG" && -f "$MOCK_LOG" ]]; then
    return 0
  fi
  if ! start_mock_webhook; then
    return 1
  fi
  MODIFIED_WEBHOOK=1
  local chosen="" host url payload probe
  while IFS= read -r host; do
    [[ -n "$host" ]] || continue
    url="http://${host}:${MOCK_PORT}/hook"
    if ! xe webhook-set-rule "$url" "$E2E_WEBHOOK_KEYWORD" "$E2E_WEBHOOK_RULE_ID" >/dev/null 2>&1; then
      echo "  [warn] 写入 webhook 规则失败（${url}）" >&2
      continue
    fi
    : > "$MOCK_LOG"
    payload=$(printf '{"text":"%s","rule_id":"%s","dry_run":false}' "$E2E_WEBHOOK_KEYWORD" "$E2E_WEBHOOK_RULE_ID")
    if probe=$(printf '%s' "$payload" | xe api POST /skills/webhook/api/test - 2>/dev/null) \
      && printf '%s' "$probe" | xe check 'd.get("ok") is True and d.get("matched") is True and (d.get("reply") or "")==ENV["E2E_WEBHOOK_REPLY"]' >/dev/null 2>&1; then
      chosen="$host"
      break
    fi
  done < <(local_host_candidates)
  if [[ -z "$chosen" ]]; then
    echo "  [warn] xa-server 无法访问本机 mock webhook（可尝试指定 --mock-host <主机/IP>）" >&2
    return 1
  fi
  WEBHOOK_HOST="$chosen"
  echo "  mock webhook: http://${WEBHOOK_HOST}:${MOCK_PORT}/hook"
  : > "$MOCK_LOG"
  return 0
}

test_webhook() {
  TEST_NAME="出站 Webhook"
  if ! ensure_webhook_ready; then
    fail_test "无法准备本地 mock webhook 服务或规则"
    return 0
  fi
  : > "$MOCK_LOG"
  sleep 0.6
  announce_test "测试三" "出站 Webhook" "唤醒并说出关键词，技能向外部 Webhook 转发请求并朗读返回文本"
  if ! voice_say_expect "$E2E_WEBHOOK_KEYWORD" \
    'e.get("matched_skill")=="webhook" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_WEBHOOK_REPLY"] and ENV["E2E_WEBHOOK_KEYWORD"] in (e.get("text") or "")'; then
    fail_test "Webhook 技能未按预期响应（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  local rec
  if ! rec=$(xe mock-received "$MOCK_LOG" "$E2E_WEBHOOK_KEYWORD" "$DEVICE_ID" 4 2>/dev/null); then
    fail_test "mock webhook 未收到语音转发请求"
    return 0
  fi
  if ! printf '%s' "$rec" | xe check 'd.get("method")=="POST" and ENV["E2E_WEBHOOK_KEYWORD"] in d.get("body","")' >/dev/null 2>&1; then
    fail_test "mock webhook 收到的请求内容不符: $rec"
    return 0
  fi
  pass_test "Webhook 已转发语音指令并返回回复：${E2E_WEBHOOK_REPLY}"
}

test_music_play() {
  TEST_NAME="语音播放媒体"
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  announce_test "测试四" "语音播放媒体" "用语音指令播放背景媒体，音箱进入播放状态并保持媒体焦点"
  if ! media_start; then
    fail_test "语音播放媒体失败（skill=${MEDIA_SKILL}，最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体播放未持续 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  MEDIA_TITLE=$(xe dev-get active_media.title 2>/dev/null || true)
  pass_test "语音播放媒体并持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒：${MEDIA_TITLE:-$MEDIA_SKILL}"
}

test_music_resume() {
  TEST_NAME="音乐中断续播"
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  announce_test "测试五" "播放中唤醒技能（自动续播）" "语音播放媒体并持续 ${MEDIA_MIN_PLAY_SECONDS} 秒后唤醒并执行固定回复，回复结束后媒体应从暂停位置自动续播，并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认"
  if ! ensure_media_playing; then
    fail_test "无法开始媒体播放（skill=${MEDIA_SKILL}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体未能持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  local mark_ms title_before after_title resume_json seek_ms min_seek_ms
  title_before=$(xe dev-get active_media.title 2>/dev/null || true)
  MEDIA_TITLE="$title_before"
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]'; then
    fail_test "播放中唤醒固定回复失败（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe server-log-wait "event=media.resume.requested&skill_id=${MEDIA_SKILL}" "$mark_ms" "$MEDIA_RESUME_TIMEOUT" \
    'e.get("media_session_id")==ENV.get("E2E_MEDIA_SESSION_ID")' >/dev/null 2>&1; then
    fail_test "核心未向媒体技能发送 resume_requested 回调（media_session_id=${MEDIA_SESSION_ID}）"
    return 0
  fi
  if ! resume_json=$(xe server-log-wait "event=media.started&skill_id=${MEDIA_SKILL}" "$mark_ms" "$MEDIA_RESUME_TIMEOUT" \
    'e.get("media_session_id")==ENV.get("E2E_MEDIA_SESSION_ID")' 2>/dev/null); then
    fail_test "回复结束后媒体未自动续播（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    seek_ms=$(log_seek_ms "$resume_json")
    if [[ -z "$seek_ms" ]]; then
      fail_test "续播日志中缺少暂停位置 seek_ms（日志：$(printf '%s' "$resume_json" | xe get 0.fields.seek_ms)）"
      return 0
    fi
    min_seek_ms=$((MEDIA_MIN_PLAY_SECONDS * 1000 - 5000))
    if (( seek_ms < min_seek_ms )); then
      fail_test "续播位置过小：seek_ms=${seek_ms}ms（预期 >= ${min_seek_ms}ms），疑似从头重新播放"
      return 0
    fi
  fi
  if ! wait_resumed_playing; then
    fail_test "续播后音箱未恢复 playing（active_media=$(xe dev-get active_media 2>/dev/null)，playback_status=$(xe dev-get playback_status 2>/dev/null)）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_RESUME_PLAY_SECONDS"; then
    fail_test "续播后未能持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒，人工无法确认续播效果（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  after_title=$(xe dev-get active_media.title 2>/dev/null || true)
  if [[ -n "$title_before" && "$after_title" != "$title_before" ]]; then
    fail_test "续播曲目发生变化：原=${title_before} 现=${after_title}"
    return 0
  fi
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    pass_test "媒体收到 resume_requested，从 ${seek_ms}ms 处自动续播并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认：${after_title:-$MEDIA_SKILL}"
  else
    pass_test "媒体收到 resume_requested，自动续播并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认：${after_title:-$MEDIA_SKILL}"
  fi
}

test_music_user_pause() {
  TEST_NAME="手动暂停不续播"
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  if [[ "$MEDIA_SKILL" != "music" ]]; then
    skip_test "当前媒体技能 ${MEDIA_SKILL} 不支持语音暂停（仅 music 技能支持“本地暂停”）"
    return 0
  fi
  announce_test "测试六" "语音暂停后唤醒其他技能" "媒体持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒后语音说出“本地暂停”，再唤醒并执行 Webhook 技能，回复结束后媒体应保持暂停 ${MEDIA_NO_RESUME_HOLD_SECONDS} 秒以上而不会自动续播"
  if ! ensure_webhook_ready; then
    fail_test "无法准备本地 mock webhook 服务或规则"
    return 0
  fi
  if ! ensure_media_playing; then
    fail_test "无法开始媒体播放（skill=${MEDIA_SKILL}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体未能持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if ! voice_say_expect "本地暂停" 'e.get("matched_skill")=="music" and e.get("handled") is True'; then
    fail_test "语音暂停指令未按预期响应（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe http-wait /api/v1/devices 5 '((dev.get("active_media") or {}).get("state"))=="paused_by_user"' >/dev/null 2>&1; then
    fail_test "语音暂停后媒体状态不是 paused_by_user（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  local mark_ms st
  mark_ms=$(xe now-ms)
  : > "$MOCK_LOG"
  if ! voice_say_expect "$E2E_WEBHOOK_KEYWORD" \
    'e.get("matched_skill")=="webhook" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_WEBHOOK_REPLY"] and ENV["E2E_WEBHOOK_KEYWORD"] in (e.get("text") or "")'; then
    fail_test "手动暂停后唤醒 Webhook 技能失败（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe mock-received "$MOCK_LOG" "$E2E_WEBHOOK_KEYWORD" "$DEVICE_ID" 4 >/dev/null 2>&1; then
    fail_test "Webhook 技能未向 mock 服务转发语音请求"
    return 0
  fi
  if ! xe http-hold /api/v1/devices "$MEDIA_NO_RESUME_HOLD_SECONDS" '((dev.get("active_media") or {}).get("state"))=="paused_by_user"' >/dev/null 2>&1; then
    st=$(xe dev-get active_media.state 2>/dev/null || true)
    fail_test "手动暂停的媒体在技能回复后状态变化为：${st:-无}"
    return 0
  fi
  if ! no_resume_requested_since "$mark_ms"; then
    fail_test "手动暂停的媒体仍收到 resume_requested"
    return 0
  fi
  if xe logs-has "$MEDIA_SKILL" "$mark_ms" "resume_requested" 0.3 >/dev/null 2>&1; then
    fail_test "媒体技能日志中出现 resume_requested"
    return 0
  fi
  pass_test "手动暂停的媒体在 Webhook 技能回复后保持 paused_by_user 超过 ${MEDIA_NO_RESUME_HOLD_SECONDS} 秒，未自动续播"
}

test_music_global_stop() {
  TEST_NAME="停止指令终止播放"
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  announce_test "测试七" "播放中发出停止指令" "播放中说出全局停止指令（安静），媒体立即停止并释放焦点，之后不会自动续播"
  if ! ensure_media_playing; then
    fail_test "无法开始媒体播放（skill=${MEDIA_SKILL}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体未能持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  local mark_ms
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "安静" 'e.get("matched_skill")=="core:quiet" and e.get("handled") is True'; then
    fail_test "全局停止语音指令未按预期响应（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe http-wait /api/v1/devices 8 'dev.get("active_media") is None' >/dev/null 2>&1; then
    fail_test "停止指令后媒体焦点未释放（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if ! xe server-log-wait "event=media.focus_lost&skill_id=${MEDIA_SKILL}" "$mark_ms" 6 \
    'e.get("reason")=="stopped_by_user"' >/dev/null 2>&1; then
    fail_test "核心未向媒体技能发送 focus_lost(stopped_by_user) 回调"
    return 0
  fi
  if ! xe logs-match "$MEDIA_SKILL" "$mark_ms" "focus_lost|lost media focus" 6 >/dev/null 2>&1; then
    fail_test "媒体技能日志中未出现 focus_lost 处理记录"
    return 0
  fi
  if ! xe http-hold /api/v1/devices "$MEDIA_NO_RESUME_HOLD_SECONDS" 'dev.get("active_media") is None and dev.get("playback_status")!="playing"' >/dev/null 2>&1; then
    fail_test "停止后媒体又恢复播放（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if ! no_resume_requested_since "$mark_ms"; then
    fail_test "全局停止后仍收到 resume_requested"
    return 0
  fi
  pass_test "全局停止指令释放媒体焦点，保持静音 ${MEDIA_NO_RESUME_HOLD_SECONDS} 秒且未自动续播"
}

test_tts_interrupt() {
  TEST_NAME="长文本播报打断"
  announce_test "测试八" "长文本播报被打断" "长文本播报过程中唤醒并执行固定回复，旧播报立即终止（旧请求被中止而非播完），只保留新回复"
  wait_activity_idle 8
  local rcfile="$TMP_DIR/long_tts.rc" outfile="$TMP_DIR/long_tts.out" bg_pid i done_rc=0 mark_ms
  rm -f "$rcfile" "$outfile"
  mark_ms=$(xe now-ms)
  (
    printf '{"device_id":"%s","text":"%s"}' "$DEVICE_ID" "$LONG_TTS_TEXT" | xe api POST /api/v1/speak - >"$outfile" 2>&1
    echo $? >"$rcfile"
  ) &
  bg_pid=$!
  if ! xe http-wait /api/v1/devices 6 'dev.get("activity")=="announcing"' >/dev/null 2>&1; then
    fail_test "长文本播报未进入 announcing 状态"
    kill "$bg_pid" 2>/dev/null || true
    return 0
  fi
  if ! xe server-log-wait "event=tts.requested" "$mark_ms" 4 'e.get("device_id")==DEV' >/dev/null 2>&1; then
    fail_test "未在日志中检测到长文本播报请求（tts.requested）"
    kill "$bg_pid" 2>/dev/null || true
    return 0
  fi
  sleep "$LONG_TTS_START_DELAY"
  local interrupt_mark echo_dialog old_rc
  interrupt_mark=$(xe now-ms)
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]' 1 "$INTERRUPT_REPLY_TIMEOUT" 1; then
    fail_test "长文本播报中唤醒固定回复失败或未在 ${INTERRUPT_REPLY_TIMEOUT} 秒内被打断（最后事件：${LAST_VOICE_EVENT:-无}）"
    kill "$bg_pid" 2>/dev/null || true
    return 0
  fi
  echo_dialog=$(printf '%s' "$LAST_VOICE_EVENT" | xe get dialog_id 2>/dev/null || true)
  for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    if [[ -f "$rcfile" ]]; then
      done_rc=1
      break
    fi
    sleep 0.25
  done
  if [[ "$done_rc" != "1" ]]; then
    fail_test "旧的 /api/v1/speak 请求在被打断后未及时结束"
    kill "$bg_pid" 2>/dev/null || true
    return 0
  fi
  wait "$bg_pid" 2>/dev/null || true
  old_rc=$(cat "$rcfile" 2>/dev/null || echo 1)
  if [[ "$DEVICE_MODE" == "agent" && "$old_rc" == "0" ]]; then
    fail_test "旧长文本播报请求完整返回成功，说明未被真正打断（输出：$(cat "$outfile" 2>/dev/null)）"
    return 0
  fi
  if ! xe server-log-wait "event=playback.interrupted&dialog_id=${echo_dialog}" "$interrupt_mark" 3 'True' >/dev/null 2>&1; then
    fail_test "未在日志中检测到打断前台播报事件（playback.interrupted）"
    return 0
  fi
  sleep 1.5
  if ! xe http-wait /api/v1/devices 6 'dev.get("activity") is None and dev.get("playback_status")!="playing"' >/dev/null 2>&1; then
    fail_test "打断后音箱未恢复空闲（activity=$(xe dev-get activity 2>/dev/null)）"
    return 0
  fi
  pass_test "旧长文本播报已被中止（请求退出码 ${old_rc}），固定回复在 ${INTERRUPT_REPLY_TIMEOUT} 秒内完成"
}

test_dnd_proactive() {
  TEST_NAME="勿扰模式（主动播报）"
  announce_test "测试九" "勿扰模式（主动播报）" "开启静音时段后普通主动文字播报被跳过，携带 force 的强制播报仍可通过"
  MODIFIED_DND=1
  if ! xe dnd-apply "$DND_BACKUP" 1 1 1 >/dev/null 2>&1; then
    fail_test "设置全时段 DND 失败"
    return 0
  fi
  if ! xe http-wait /api/v1/system/queue 4 'd.get("dnd_active_now") is True' >/dev/null 2>&1; then
    fail_test "DND 未进入生效状态"
    return 0
  fi
  wait_activity_idle 5
  local resp
  if ! resp=$(printf '{"device_id":"%s","text":"这条静音时段播报应当被跳过"}' "$DEVICE_ID" | xe api POST /api/v1/speak - 2>/dev/null); then
    fail_test "静音时段普通播报请求调用失败"
    return 0
  fi
  if ! expect_valid "$resp" 'd.get("accepted") is False and d.get("skipped_reason")=="dnd_active"' "静音时段普通播报未被跳过"; then
    return 0
  fi
  if ! resp=$(printf '{"device_id":"%s","text":"紧急通知突破静音","force":true}' "$DEVICE_ID" | xe api POST /api/v1/speak - 2>/dev/null); then
    fail_test "强制播报请求调用失败"
    return 0
  fi
  if ! expect_valid "$resp" 'd.get("accepted") is True' "force 强制播报未被接受"; then
    return 0
  fi
  pass_test "静音时段普通播报被跳过，force 强制播报成功朗读"
}

test_dnd_voice_reply() {
  TEST_NAME="勿扰模式（语音技能）"
  announce_test "测试十" "勿扰模式（语音技能回复）" "静音时段内唤醒音箱执行固定回复，语音技能回复不受勿扰模式影响"
  if ! xe http-wait /api/v1/system/queue 2 'd.get("dnd_active_now") is True' >/dev/null 2>&1; then
    xe dnd-apply "$DND_BACKUP" 1 1 1 >/dev/null 2>&1 || true
  fi
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]'; then
    fail_test "静音时段语音技能回复失败（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  pass_test "静音时段语音技能固定回复正常"
}

test_dnd_no_resume() {
  TEST_NAME="勿扰策略关闭续播"
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  announce_test "测试十一" "勿扰策略关闭自动续播" "关闭中断后自动续播开关，媒体持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒后被唤醒回复打断后，应保持 suspended 至少 ${MEDIA_NO_RESUME_HOLD_SECONDS} 秒且不自动恢复播放"
  MODIFIED_DND=1
  if ! xe dnd-apply "$DND_BACKUP" 0 0 0 >/dev/null 2>&1; then
    fail_test "设置 resume_music_after_interrupt=false 失败"
    return 0
  fi
  xe http-wait /api/v1/system/queue 4 'd.get("dnd_active_now") is False' >/dev/null 2>&1 || true
  if ! ensure_media_playing; then
    fail_test "无法开始媒体播放（skill=${MEDIA_SKILL}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体未能持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  local mark_ms st
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]'; then
    fail_test "播放中唤醒固定回复失败（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe http-hold /api/v1/devices "$MEDIA_NO_RESUME_HOLD_SECONDS" '((dev.get("active_media") or {}).get("state"))=="suspended"' >/dev/null 2>&1; then
    st=$(xe dev-get active_media.state 2>/dev/null || true)
    if [[ "$st" == "playing" ]]; then
      fail_test "关闭自动续播后媒体仍自动恢复播放"
    else
      fail_test "预期媒体停留在 suspended，实际状态：${st:-无}"
    fi
    return 0
  fi
  if ! no_resume_requested_since "$mark_ms"; then
    fail_test "关闭自动续播后仍收到 resume_requested"
    return 0
  fi
  if xe logs-has "$MEDIA_SKILL" "$mark_ms" "resume_requested" 0.3 >/dev/null 2>&1; then
    fail_test "媒体技能日志中出现 resume_requested"
    return 0
  fi
  xe dnd-apply "$DND_BACKUP" 0 0 1 >/dev/null 2>&1 || true
  stop_all_playback
  pass_test "关闭自动续播后媒体保持 suspended ${MEDIA_NO_RESUME_HOLD_SECONDS} 秒且未收到 resume_requested"
}

test_factory_interrupt() {
  TEST_NAME="打断原厂播报"
  if [[ "$SKIP_FACTORY" == "1" ]]; then
    skip_test "已指定 --skip-factory"
    return 0
  fi
  if ! factory_supported; then
    skip_test "原厂交互测试需要音箱助手模式且语音输入为 xiaomi_aivs_hook（mode=${DEVICE_MODE}，input=$(xe dev-get input_provider_active 2>/dev/null || true)）"
    return 0
  fi
  announce_test "测试十二" "打断原厂播报" "先向原厂提出较长问题，原厂开始播报后唤醒并执行固定回复技能，原厂播报应立即停止，仅播报技能回复"
  wait_activity_idle 8
  local ask_mark mark_ms echo_dialog
  ask_mark=$(xe now-ms)
  if ! voice_say_expect "$FACTORY_LONG_QUERY" \
    'e.get("matched_skill") is None and e.get("handled") is False'; then
    fail_test "原厂问题未被识别为原厂处理（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe server-log-wait "event=factory.dialog.started" "$ask_mark" 8 'e.get("device_id")==DEV' >/dev/null 2>&1; then
    fail_test "未检测到原厂对话开始事件（请确认原厂服务可用、Hook 已生效）"
    return 0
  fi
  sleep "$FACTORY_SPEECH_DELAY"
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "$E2E_ECHO_KEYWORD" \
    'e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]' 1 "$INTERRUPT_REPLY_TIMEOUT" 1; then
    fail_test "原厂播报中唤醒固定回复失败或未在 ${INTERRUPT_REPLY_TIMEOUT} 秒内打断（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  echo_dialog=$(printf '%s' "$LAST_VOICE_EVENT" | xe get dialog_id 2>/dev/null || true)
  if ! xe server-log-wait "event=playback.interrupted&dialog_id=${echo_dialog}" "$mark_ms" 3 'True' >/dev/null 2>&1; then
    fail_test "未发送打断原厂播报的指令（缺少 playback.interrupted 日志）"
    return 0
  fi
  if ! xe server-log-wait "event=preempt.suppressed&dialog_id=${echo_dialog}" "$mark_ms" 3 'True' >/dev/null 2>&1; then
    fail_test "语音拦截未记录接管事件（preempt.suppressed）"
    return 0
  fi
  wait_activity_idle 6
  pass_test "原厂长播报被技能语音指令打断并仅播报技能回复：${E2E_ECHO_REPLY}"
}

test_factory_interruption_music_resume() {
  TEST_NAME="被原厂播报打断"
  if [[ "$SKIP_FACTORY" == "1" ]]; then
    skip_test "已指定 --skip-factory"
    return 0
  fi
  if ! media_available; then
    skip_test "${MEDIA_SKIP_REASON:-未检测到可用的 music/radio 技能或可播放曲目}"
    return 0
  fi
  if ! factory_supported; then
    skip_test "原厂交互测试需要音箱助手模式且语音输入为 xiaomi_aivs_hook（mode=${DEVICE_MODE}，input=$(xe dev-get input_provider_active 2>/dev/null || true)）"
    return 0
  fi
  announce_test "测试十三" "音乐播放中被原厂问答打断" "音乐持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒后向原厂提问，原厂回答结束后音乐应从原位置自动续播，并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认"
  if ! ensure_media_playing; then
    fail_test "无法开始媒体播放（skill=${MEDIA_SKILL}）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_MIN_PLAY_SECONDS"; then
    fail_test "媒体未能持续播放 ${MEDIA_MIN_PLAY_SECONDS} 秒（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  local mark_ms title_before after_title resume_json seek_ms min_seek_ms
  title_before=$(xe dev-get active_media.title 2>/dev/null || true)
  mark_ms=$(xe now-ms)
  if ! voice_say_expect "$FACTORY_QUERY" \
    'e.get("matched_skill") is None and e.get("handled") is False'; then
    fail_test "音乐播放中原厂问题未被识别为原厂处理（最后事件：${LAST_VOICE_EVENT:-无}）"
    return 0
  fi
  if ! xe server-log-wait "event=factory.dialog.started" "$mark_ms" 8 'e.get("device_id")==DEV' >/dev/null 2>&1; then
    fail_test "未检测到原厂对话开始事件"
    return 0
  fi
  if ! xe server-log-wait "event=factory.dialog.finished" "$mark_ms" "$FACTORY_REPLY_TIMEOUT" 'e.get("device_id")==DEV' >/dev/null 2>&1; then
    fail_test "等待原厂对话结束超时（${FACTORY_REPLY_TIMEOUT}s）"
    return 0
  fi
  if ! xe server-log-wait "event=media.resume.requested&skill_id=${MEDIA_SKILL}" "$mark_ms" "$FACTORY_RESUME_TIMEOUT" \
    'e.get("media_session_id")==ENV.get("E2E_MEDIA_SESSION_ID")' >/dev/null 2>&1; then
    fail_test "原厂回答结束后核心未发送 resume_requested（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if ! resume_json=$(xe server-log-wait "event=media.started&skill_id=${MEDIA_SKILL}" "$mark_ms" "$FACTORY_RESUME_TIMEOUT" \
    'e.get("media_session_id")==ENV.get("E2E_MEDIA_SESSION_ID")' 2>/dev/null); then
    fail_test "原厂回答结束后媒体未自动续播（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    seek_ms=$(log_seek_ms "$resume_json")
    if [[ -z "$seek_ms" ]]; then
      fail_test "原厂打断后续播日志中缺少暂停位置 seek_ms（日志：$(printf '%s' "$resume_json" | xe get 0.fields.seek_ms)）"
      return 0
    fi
    min_seek_ms=$((MEDIA_MIN_PLAY_SECONDS * 1000 - 5000))
    if (( seek_ms < min_seek_ms )); then
      fail_test "原厂打断后续播位置过小：seek_ms=${seek_ms}ms（预期 >= ${min_seek_ms}ms），疑似从头重新播放"
      return 0
    fi
  fi
  if ! wait_resumed_playing; then
    fail_test "原厂打断后续播未恢复 playing（active_media=$(xe dev-get active_media 2>/dev/null)，playback_status=$(xe dev-get playback_status 2>/dev/null)）"
    return 0
  fi
  if ! media_wait_playing_for "$MEDIA_RESUME_PLAY_SECONDS"; then
    fail_test "原厂打断后续播未能持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒，人工无法确认续播效果（active_media=$(xe dev-get active_media 2>/dev/null)）"
    return 0
  fi
  after_title=$(xe dev-get active_media.title 2>/dev/null || true)
  if [[ -n "$title_before" && "$after_title" != "$title_before" ]]; then
    fail_test "原厂打断后续播曲目发生变化：原=${title_before} 现=${after_title}"
    return 0
  fi
  if [[ "$MEDIA_SKILL" == "music" ]]; then
    pass_test "原厂回答结束后媒体从 ${seek_ms}ms 处自动续播并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认：${after_title:-$MEDIA_SKILL}"
  else
    pass_test "原厂回答结束后媒体自动续播并持续播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认：${after_title:-$MEDIA_SKILL}"
  fi
}

test_custom_wake_word() {
  TEST_NAME="自定义唤醒词"
  if [[ "$SKIP_CUSTOM_WAKE" == "1" ]]; then
    skip_test "已指定 --skip-custom-wake"
    return 0
  fi
  if ! printf '%s' "$DEVICE_JSON" | xe check \
    'any(i.get("id")=="xiaomi_aec_uplink" for i in ((d.get("speaker_caps") or {}).get("inputs") or []))' >/dev/null 2>&1; then
    skip_test "当前音箱不支持 xiaomi_aec_uplink 语音输入"
    return 0
  fi
  MODIFIED_VOICE=1
  if ! xe voice-engine-merge "$VOICE_BACKUP" "$CUSTOM_WAKE_WORD" >/dev/null 2>&1; then
    skip_test "无法更新独立语音引擎配置"
    return 0
  fi
  if ! xe http-wait /api/v1/system/voice-engine 12 \
    'd.get("connected") is True and (d.get("settings") or {}).get("enabled") is True' >/dev/null 2>&1; then
    local err
    err=$(xe api GET /api/v1/system/voice-engine 2>/dev/null | xe get last_error 2>/dev/null || true)
    xe voice-engine-restore "$VOICE_BACKUP" >/dev/null 2>&1 || true
    skip_test "xa-voice 未连接（${err:-请检查语音引擎地址与服务}）"
    return 0
  fi
  sleep 0.8
  announce_test "测试十四" "自定义唤醒词" "独立语音引擎检测到自定义唤醒词后唤醒音箱，并正确执行固定回复指令"
  MODIFIED_PROVIDER=1
  if ! printf '{"provider_id":"xiaomi_aec_uplink"}' | xe api PUT "/api/v1/devices/${DEVICE_ID}/input-provider" - >/dev/null 2>&1; then
    fail_test "切换语音输入方案为 xiaomi_aec_uplink 失败"
    return 0
  fi
  if ! xe http-wait /api/v1/devices 12 'dev.get("input_provider_active")=="xiaomi_aec_uplink"' >/dev/null 2>&1; then
    fail_test "音箱未切换到 xiaomi_aec_uplink（当前：$(xe dev-get input_provider_active 2>/dev/null)）"
    return 0
  fi
  if ! xe http-wait /api/v1/system/voice-engine 10 \
    'any(u.get("device_id")==DEV for u in (d.get("active_uplinks") or []))' >/dev/null 2>&1; then
    fail_test "独立语音引擎未收到音箱音频上行"
    return 0
  fi
  sleep 1.0
  local detected=0 attempt wake_ev ev
  for attempt in 1 2 3; do
    sse_mark
    say_text "$CUSTOM_WAKE_WORD"
    if wake_ev=$(xe sse-wait "$SSE_MARK" 12 preempt_event \
      "e.get('device_id')==DEV and e.get('stage')=='wake_detected' and ENV['E2E_CUSTOM_WAKE_WORD'] in (e.get('detail') or '')" 2>/dev/null); then
      detected=1
      break
    fi
    echo "  [warn] 第 ${attempt}/3 次未检测到自定义唤醒词（${CUSTOM_WAKE_WORD}）" >&2
  done
  if [[ "$detected" != "1" ]]; then
    fail_test "自定义唤醒词未被独立语音引擎检测到（${CUSTOM_WAKE_WORD}）"
    return 0
  fi
  echo "  检测到自定义唤醒词：${CUSTOM_WAKE_WORD}"
  sleep "$CUSTOM_CMD_DELAY"
  sse_mark
  say_text "$E2E_ECHO_KEYWORD"
  if ! ev=$(xe sse-wait "$SSE_MARK" "$REPLY_TIMEOUT" voice_activity \
    'e.get("device_id")==DEV and str(e.get("dialog_id","")).startswith("xv-") and e.get("matched_skill")=="echo" and e.get("handled") is True and (e.get("reply") or "")==ENV["E2E_ECHO_REPLY"]' 2>/dev/null); then
    fail_test "自定义唤醒词唤醒后未能执行固定回复技能"
    return 0
  fi
  pass_test "自定义唤醒词 ${CUSTOM_WAKE_WORD} 唤醒并执行固定回复成功"
}

# ============================================================================
# 预检查与主流程
# ============================================================================

echo "==> 检查运行环境..."
command -v say >/dev/null 2>&1 || die "未找到 macOS 的 say 命令（本脚本仅支持 macOS）"
command -v python3 >/dev/null 2>&1 || die "未找到 python3"
command -v curl >/dev/null 2>&1 || die "未找到 curl"
if ! say -v '?' 2>/dev/null | grep -q "^${SAY_VOICE}[[:space:]]"; then
  die "say 发音人不可用: ${SAY_VOICE}（可用 say -v '?' 查看）"
fi

if ! curl -sS --max-time 5 -o /dev/null "$BASE_URL/api/v1/health" 2>/dev/null; then
  die "无法连接 xa-server: ${BASE_URL}"
fi
if ! xe api GET /api/v1/health >/dev/null 2>&1; then
  die "xa-server 健康检查失败（如启用了管理员令牌请传入 --token）: ${BASE_URL}"
fi
HEALTH_OK=1

if ! DEVICE_JSON=$(xe pick-device "$REQUESTED_DEVICE" 2>"$TMP_DIR/device.err"); then
  die "$(cat "$TMP_DIR/device.err" 2>/dev/null || echo '选择目标音箱失败')"
fi
DEVICE_ID=$(printf '%s' "$DEVICE_JSON" | xe get device_id)
export E2E_DEVICE_ID="$DEVICE_ID"
DEVICE_NAME=$(printf '%s' "$DEVICE_JSON" | xe get name)
DEVICE_MODE=$(printf '%s' "$DEVICE_JSON" | xe get mode)
DEVICE_MODEL=$(printf '%s' "$DEVICE_JSON" | xe get model)
DEVICE_PROVIDER=$(printf '%s' "$DEVICE_JSON" | xe get input_provider_active)

echo "    服务端: ${BASE_URL}"
echo "    目标音箱: ${DEVICE_ID}（${DEVICE_NAME:-未命名}, ${DEVICE_MODEL:-未知型号}, mode=${DEVICE_MODE}, input=${DEVICE_PROVIDER:-未知}）"
if [[ "$DEVICE_MODE" != "agent" ]]; then
  echo "    [warn] 目标音箱接入方式不是 agent，音乐/播放状态相关断言可能不适用" >&2
fi

SKILLS_JSON=$(xe api GET /api/v1/skills 2>/dev/null || true)
if [[ -z "$SKILLS_JSON" ]]; then
  die "获取技能列表失败"
fi
HAS_ECHO=0
HAS_WEBHOOK=0
HAS_MUSIC=0
HAS_RADIO=0
if printf '%s' "$SKILLS_JSON" | xe check 'any(s.get("id")=="echo" and s.get("status")=="running" for s in d)' >/dev/null 2>&1; then
  HAS_ECHO=1
fi
if printf '%s' "$SKILLS_JSON" | xe check 'any(s.get("id")=="webhook" and s.get("status")=="running" for s in d)' >/dev/null 2>&1; then
  HAS_WEBHOOK=1
fi
if printf '%s' "$SKILLS_JSON" | xe check 'any(s.get("id")=="music" and s.get("status")=="running" for s in d)' >/dev/null 2>&1; then
  HAS_MUSIC=1
fi
if printf '%s' "$SKILLS_JSON" | xe check 'any(s.get("id")=="radio" and s.get("status")=="running" for s in d)' >/dev/null 2>&1; then
  HAS_RADIO=1
fi
if [[ "$HAS_ECHO" != "1" ]]; then
  die "内置技能 echo 未处于 running 状态，无法执行端到端测试"
fi
if [[ "$HAS_WEBHOOK" != "1" ]]; then
  die "内置技能 webhook 未处于 running 状态，无法执行端到端测试"
fi

DEPLOY_JSON=$(xe api GET /api/v1/skills/deploy/info 2>/dev/null || true)
ORIG_PROVIDER=$(printf '%s' "$DEVICE_JSON" | xe get input_provider_id)
if [[ -z "$ORIG_PROVIDER" ]]; then
  ORIG_PROVIDER=$(printf '%s' "$DEVICE_JSON" | xe get input_provider_active)
fi
if [[ -z "$ORIG_PROVIDER" ]]; then
  ORIG_PROVIDER=$(printf '%s' "$DEVICE_JSON" | xe get speaker_caps.inputs.0.id)
fi
export E2E_ORIG_PROVIDER="$ORIG_PROVIDER"

if [[ "$DRY_RUN" == "1" ]]; then
  echo
  echo "== 测试计划（dry-run，不发声、不修改任何配置）=="
  echo "  唤醒词: ${WAKE_WORD}（say -v ${SAY_VOICE}）"
  echo "  [执行] 1. 简单技能回复（Echo）"
  echo "  [执行] 2. 文字播报（HTTP TTS）"
  echo "  [执行] 3. 出站 Webhook（本机 mock 接收端）"
  if [[ "$SKIP_MUSIC" == "1" ]]; then
    echo "  [跳过] 4-7, 11. 语音播放媒体与中断（已指定 --skip-music）"
  elif [[ "$HAS_MUSIC" == "1" || "$HAS_RADIO" == "1" ]]; then
    echo "  [执行] 4-7, 11. 语音播放媒体与中断（优先 music，回退 radio；续播后播放 ${MEDIA_RESUME_PLAY_SECONDS} 秒供人工确认）"
  else
    echo "  [跳过] 4-7, 11. 语音播放媒体与中断（music/radio 技能未运行）"
  fi
  echo "  [执行] 8. 长文本播报被打断（旧请求被中止且新回复在 ${INTERRUPT_REPLY_TIMEOUT} 秒内完成）"
  echo "  [执行] 9. 勿扰模式：主动播报跳过与 force 强制播报"
  echo "  [执行] 10. 勿扰模式：语音技能回复不受限"
  echo "  [执行] 11. 勿扰模式：关闭自动续播"
  if [[ "$SKIP_FACTORY" == "1" ]]; then
    echo "  [跳过] 12-13. 原厂响应交互（已指定 --skip-factory）"
  else
    echo "  [执行] 12-13. 原厂响应交互（打断原厂 / 被原厂打断；需要 xiaomi_aivs_hook）"
  fi
  if [[ "$SKIP_CUSTOM_WAKE" == "1" ]]; then
    echo "  [跳过] 14. 自定义唤醒词（已指定 --skip-custom-wake）"
  else
    VOICE_SNAP=$(xe api GET /api/v1/system/voice-engine 2>/dev/null || true)
    if printf '%s' "$VOICE_SNAP" | xe check 'd.get("connected") is True' >/dev/null 2>&1; then
      echo "  [执行] 14. 自定义唤醒词（xa-voice 已连接，唤醒词：${CUSTOM_WAKE_WORD}）"
    else
      echo "  [尝试] 14. 自定义唤醒词（将启用 xa-voice 并等待连接，唤醒词：${CUSTOM_WAKE_WORD}）"
    fi
  fi
  echo
  echo "预检查通过。去掉 --dry-run 即可开始真机测试。"
  exit 0
fi

echo "==> 备份当前配置..."
if ! xe echo-sanitize > "$ECHO_BACKUP" 2>"$TMP_DIR/backup.err"; then
  die "备份 echo 配置失败: $(cat "$TMP_DIR/backup.err" 2>/dev/null)"
fi
if ! xe webhook-sanitize > "$WEBHOOK_BACKUP" 2>"$TMP_DIR/backup.err"; then
  die "备份 webhook 配置失败: $(cat "$TMP_DIR/backup.err" 2>/dev/null)"
fi
if ! xe api GET /api/v1/system/dnd > "$DND_BACKUP" 2>"$TMP_DIR/backup.err"; then
  die "备份 DND 配置失败: $(cat "$TMP_DIR/backup.err" 2>/dev/null)"
fi
if ! xe api GET /api/v1/system/voice-engine > "$VOICE_BACKUP" 2>"$TMP_DIR/backup.err"; then
  die "备份语音引擎配置失败: $(cat "$TMP_DIR/backup.err" 2>/dev/null)"
fi

echo "==> 准备媒体播放源..."
MEDIA_ITEM_FILE="$TMP_DIR/media_item.json"
if [[ "$SKIP_MUSIC" == "1" ]]; then
  MEDIA_SKIP_REASON="已指定 --skip-music"
elif [[ "$HAS_MUSIC" == "1" ]]; then
  if xe pick-music-track "$MUSIC_QUERY" > "$MEDIA_ITEM_FILE" 2>"$TMP_DIR/music_pick.err"; then
    MEDIA_SKILL="music"
  else
    MEDIA_SKIP_REASON="music 技能未能找到可播放曲目"
  fi
fi
if [[ -z "$MEDIA_SKILL" && "$SKIP_MUSIC" != "1" && "$HAS_RADIO" == "1" ]]; then
  if xe pick-radio > "$MEDIA_ITEM_FILE" 2>"$TMP_DIR/radio_pick.err"; then
    MEDIA_SKILL="radio"
    MEDIA_SKIP_REASON=""
  fi
fi
if [[ -z "$MEDIA_SKILL" && -z "$MEDIA_SKIP_REASON" ]]; then
  if [[ "$HAS_MUSIC" != "1" && "$HAS_RADIO" != "1" ]]; then
    MEDIA_SKIP_REASON="music/radio 技能未安装或未运行"
  else
    MEDIA_SKIP_REASON="${MEDIA_SKIP_REASON:-没有可播放的媒体源}"
  fi
fi
if [[ -n "$MEDIA_SKILL" ]]; then
  MEDIA_DISPLAY=$(xe get title < "$MEDIA_ITEM_FILE" 2>/dev/null || true)
  echo "    媒体测试技能: ${MEDIA_SKILL}（语音指令：$(media_voice_command)；候选条目：${MEDIA_DISPLAY:-未知}）"
else
  echo "    媒体测试将跳过：${MEDIA_SKIP_REASON}"
fi
export E2E_MEDIA_SKILL="$MEDIA_SKILL"

echo "==> 设置测试基线（关闭 DND 并写入临时固定回复规则）..."
MODIFIED_DND=1
if ! xe dnd-apply "$DND_BACKUP" 0 0 1 >/dev/null 2>"$TMP_DIR/dnd.err"; then
  die "关闭 DND 失败: $(cat "$TMP_DIR/dnd.err" 2>/dev/null)"
fi
if ! xe http-wait /api/v1/system/queue 4 'd.get("dnd_active_now") is False' >/dev/null 2>&1; then
  echo "    [warn] DND 当前仍显示生效，继续测试" >&2
fi
stop_all_playback

MODIFIED_ECHO=1
if ! xe echo-add-rule "$E2E_ECHO_KEYWORD" "$E2E_ECHO_REPLY" "$E2E_ECHO_RULE_ID" >/dev/null 2>"$TMP_DIR/echo.err"; then
  die "写入固定回复测试规则失败: $(cat "$TMP_DIR/echo.err" 2>/dev/null)"
fi
sleep 0.6

echo "==> 订阅实时事件流..."
: > "$SSE_FILE"
if [[ -n "$ADMIN_TOKEN" ]]; then
  curl -sN -H "Authorization: Bearer ${ADMIN_TOKEN}" "$BASE_URL/api/v1/events" > "$SSE_FILE" 2>"$SSE_ERR" &
else
  curl -sN "$BASE_URL/api/v1/events" > "$SSE_FILE" 2>"$SSE_ERR" &
fi
SSE_PID=$!
sleep 0.6
if ! kill -0 "$SSE_PID" 2>/dev/null; then
  echo "    [warn] 实时事件流连接可能失败: $(cat "$SSE_ERR" 2>/dev/null)" >&2
fi

echo
echo "========== 开始语音端到端测试（唤醒词：${WAKE_WORD}）=========="

test_echo
test_tts
test_webhook
test_music_play
test_music_resume
test_music_user_pause
test_music_global_stop
test_tts_interrupt
test_dnd_proactive
test_dnd_voice_reply
test_dnd_no_resume
# 恢复 DND 为关闭状态供后续测试使用（最终由 cleanup 还原原始策略）
if [[ "$MODIFIED_DND" == "1" ]]; then
  xe dnd-apply "$DND_BACKUP" 0 0 1 >/dev/null 2>&1 || true
fi
test_factory_interrupt
test_factory_interruption_music_resume
test_custom_wake_word

echo
echo "================ 测试汇总 ================"
if [[ ${#RESULTS[@]} -gt 0 ]]; then
  for ((i = 0; i < ${#RESULTS[@]}; i++)); do
    IFS='|' read -r status name detail <<<"${RESULTS[$i]}"
    printf '  %-4s  %s — %s\n' "$status" "$name" "$detail"
  done
fi
echo "通过: ${PASS}  失败: ${FAIL}  跳过: ${SKIP}"

if [[ "$FAIL" -gt 0 ]]; then
  exit 1
fi
exit 0

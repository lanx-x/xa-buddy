#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

WEB_DIR="$ROOT_DIR/packages/xa-web"
VOICE_DIR="$ROOT_DIR/packages/xa-voice"

BIND_ADDR="${XA_DEV_BIND:-0.0.0.0:37890}"
PORT="${BIND_ADDR##*:}"
PID_FILE="${XA_DEV_PID:-$ROOT_DIR/data/xa-server-dev.pid}"
LOG_FILE="${XA_DEV_LOG:-$ROOT_DIR/data/xa-server-dev.log}"
RUST_LOG_VAL="${RUST_LOG:-info,xa_server=debug}"

VOICE_PORT="${XA_VOICE_PORT:-37900}"
VOICE_PID_FILE="${XA_VOICE_DEV_PID:-$ROOT_DIR/data/xa-voice-dev.pid}"
VOICE_LOG_FILE="${XA_VOICE_DEV_LOG:-$ROOT_DIR/data/xa-voice-dev.log}"

mkdir -p "$(dirname "$PID_FILE")" "$(dirname "$LOG_FILE")"

usage() {
  cat <<'EOF'
xa-buddy 统一开发、构建与镜像发布脚本

Usage: ./scripts/xa.sh <command> [subcommand/options]

Commands:
  docker-dev [start|stop|web|agent|logs|shell|runtime]  Docker 增量开发
  dev <action> [options]
      start   [--build] [--release] [--with-voice] [-- <xa-server args...>]
              启动本地开发服务（默认端口 37890；--build 重建前端+全部 Rust 项目+音箱端 xa-agent；--with-voice 同时启动 xa-voice）
      stop    停止本地开发服务（xa-server 与 xa-voice）
      restart [--build] [--release] [--with-voice] [-- <xa-server args...>]
              重启本地开发服务
      status  查看开发服务运行状态与日志路径
      logs    [server|voice] [-n LINES] [--once]
              查看/跟踪开发日志（默认 server）

  build [target] [options]
      all     构建全部：前端 + Rust workspace + xa-voice 环境与模型 + xa-agent + Docker 镜像（默认）
      web     仅构建前端（packages/xa-web/dist）
      rust    构建前端 + Rust workspace（--release 可启用 Release）
      voice   准备 xa-voice Python 环境（.venv + 依赖安装 + 语法编译检查 + 模型下载）
      agent   交叉编译音箱端静态 xa-agent（--target aarch64-unknown-linux-musl | armv7-unknown-linux-musleabihf）
      docker  本地构建 Docker 镜像（xa-buddy 与 xa-buddy-voice）
    Options:
      --release             Rust 使用 --release 模式
      --skip-models         build voice / all 时跳过预训练模型下载
      --target <triple>     指定 xa-agent 交叉编译目标（默认 aarch64-unknown-linux-musl）
      --owner <user>        镜像命名空间（默认读取 GHCR_USER 或 local）
      --tag <tag>           镜像标签（默认 latest）
      --only <all|server|voice>  仅构建指定镜像（默认 all）

  push-docker [options]   (别名: publish)
      多架构构建并推送 Docker 镜像至 GitHub Container Registry (ghcr.io)
    Options:
      --owner <user>        GitHub 用户名/组织名（小写；也可通过环境变量 GHCR_USER 提供）
      --tag <tag>           版本标签（如 v0.1.0；默认同时推送 latest）
      --platform <plats>    目标平台（默认 linux/amd64,linux/arm64）
      --only <all|server|voice>  仅推送指定镜像（默认 all）
      --no-latest           仅推送 --tag 指定标签，不更新 latest

  test [all|web|rust|voice]
      运行单元测试与前端构建校验（默认 all）

  clean
      清理 target/ 与 packages/xa-web/dist

Environment variables:
  XA_DEV_BIND        dev xa-server 监听地址（默认 0.0.0.0:37890）
  XA_DEV_WITH_VOICE  设为 1 时 dev start 默认同时启动 xa-voice
  RUST_LOG           Tracing 日志级别（默认 info,xa_server=debug）
  GHCR_USER          GitHub 用户名/组织名（用于 ghcr.io/<user>/...）
  GHCR_TOKEN         GitHub PAT（含 write:packages 权限，设置后 push-docker 自动登录）
EOF
}

is_pid_running() {
  local pid="$1"
  [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null
}

read_pid_file() {
  local file="$1"
  if [[ -f "$file" ]]; then
    tr -d '[:space:]' < "$file"
  fi
}

port_listener_pid() {
  local p="$1"
  lsof -nP -iTCP:"$p" -sTCP:LISTEN -t 2>/dev/null | head -n 1 || true
}

stop_pid_cleanly() {
  local name="$1"
  local pid_file="$2"
  local port="$3"
  local match_proc="$4"

  local pid
  pid="$(read_pid_file "$pid_file")"

  if is_pid_running "$pid" && [[ "$(ps -p "$pid" -o comm= 2>/dev/null || true)" != *"$match_proc"* ]]; then
    echo "Ignoring stale $name PID file." >&2
    pid=""
  fi
  if [[ -z "$pid" ]] || ! is_pid_running "$pid"; then
    rm -f "$pid_file"
    local existing
    existing="$(port_listener_pid "$port")"
    if [[ -n "$existing" ]]; then
      local comm
      comm="$(ps -p "$existing" -o comm= 2>/dev/null | xargs || true)"
      if [[ "$comm" == *"$match_proc"* ]]; then
        echo "No PID file, found $name (PID $existing) on port $port; stopping it..."
        pid="$existing"
      else
        echo "$name is not running (port $port is held by $comm PID $existing)."
        return 0
      fi
    else
      echo "$name is not running."
      return 0
    fi
  fi

  echo "Stopping $name (PID $pid)..."
  kill -TERM "$pid" 2>/dev/null || true

  for _ in $(seq 1 50); do
    if ! is_pid_running "$pid"; then
      rm -f "$pid_file"
      echo "$name stopped."
      return 0
    fi
    sleep 0.1
  done

  echo "$name still running after 5s, sending SIGKILL to PID $pid..."
  kill -KILL "$pid" 2>/dev/null || true
  rm -f "$pid_file"
  echo "$name stopped (forced)."
}

# -----------------------------------------------------------------------------
# Build functions
# -----------------------------------------------------------------------------
do_build_web() {
  echo "==> Building web frontend (packages/xa-web/dist)..."
  if [[ ! -d "$WEB_DIR/node_modules" ]]; then
    npm --prefix "$WEB_DIR" ci
  fi
  npm --prefix "$WEB_DIR" run build
}

do_build_rust() {
  local profile="${1:-debug}"
  do_build_web
  echo "==> Building Rust workspace ($profile)..."
  if [[ "$profile" == "release" ]]; then
    cargo build --release --workspace
  else
    cargo build --workspace
  fi
}

resolve_voice_python() {
  if [[ -n "${XA_VOICE_PYTHON:-}" ]] && command -v "$XA_VOICE_PYTHON" >/dev/null 2>&1; then
    command -v "$XA_VOICE_PYTHON"
    return 0
  fi
  for cand in python3.11 python3.12 python3.13 python3.10; do
    if command -v "$cand" >/dev/null 2>&1; then
      command -v "$cand"
      return 0
    fi
  done
  if command -v python3 >/dev/null 2>&1; then
    local py
    py="$(command -v python3)"
    local minor
    minor="$("$py" -c 'import sys; print(sys.version_info.minor)' 2>/dev/null || echo 99)"
    if [[ "$minor" -ge 10 && "$minor" -le 13 ]]; then
      echo "$py"
      return 0
    fi
  fi
  return 1
}

do_build_voice() {
  local skip_models="${1:-0}"
  local venv_py="$VOICE_DIR/.venv/bin/python"

  # Recreate .venv if it was created with an unsupported Python version (e.g. 3.14+/3.15)
  if [[ -x "$venv_py" ]]; then
    local vminor
    vminor="$("$venv_py" -c 'import sys; print(sys.version_info.minor)' 2>/dev/null || echo 99)"
    if [[ "$vminor" -lt 10 || "$vminor" -gt 13 ]]; then
      echo "==> Removing incompatible xa-voice .venv (Python 3.${vminor}; onnxruntime requires 3.10-3.13)..."
      rm -rf "$VOICE_DIR/.venv"
    fi
  fi

  if [[ ! -x "$venv_py" ]]; then
    local py
    if py="$(resolve_voice_python)"; then
      echo "==> Creating xa-voice .venv with $py..."
      "$py" -m venv "$VOICE_DIR/.venv"
    elif command -v uv >/dev/null 2>&1; then
      echo "==> Creating xa-voice .venv with uv (Python 3.11)..."
      uv venv --python 3.11 --seed "$VOICE_DIR/.venv"
    else
      echo "Error: xa-voice requires Python 3.10-3.13 (onnxruntime has no wheels for Python 3.14+)." >&2
      echo "Install Python 3.11 (or uv) or set XA_VOICE_PYTHON=/path/to/python3.11." >&2
      exit 1
    fi
  fi

  echo "==> Installing xa-voice dependencies..."
  "$VOICE_DIR/.venv/bin/pip" install -q -r "$VOICE_DIR/requirements.txt"
  "$venv_py" -m compileall -q "$VOICE_DIR/xa_voice" "$VOICE_DIR/tests"
  if [[ "$skip_models" -eq 0 ]]; then
    echo "==> Ensuring xa-voice models are downloaded..."
    (cd "$VOICE_DIR" && "$venv_py" download_models.py)
  else
    echo "==> Skipping xa-voice model download (--skip-models)."
  fi
}

do_build_agent() {
  local target="${1:-aarch64-unknown-linux-musl}"
  case "$target" in
    aarch64-unknown-linux-musl|armv7-unknown-linux-musleabihf) ;;
    *)
      echo "Unsupported xa-agent target: $target" >&2
      echo "Supported: aarch64-unknown-linux-musl, armv7-unknown-linux-musleabihf" >&2
      exit 1
      ;;
  esac

  if ! command -v cargo-zigbuild >/dev/null 2>&1; then
    echo "Error: cargo-zigbuild not found. Install with:" >&2
    echo "  cargo install cargo-zigbuild && rustup target add $target" >&2
    exit 1
  fi

  echo "==> Cross-compiling xa-agent ($target)..."
  rustup target add "$target" >/dev/null
  cargo zigbuild --locked --release --package xa-agent --target "$target"
  local bin="target/$target/release/xa-agent"
  echo "Built: $bin"
  ls -lh "$bin"
  if command -v file >/dev/null 2>&1; then
    file "$bin"
  fi
}

do_build_docker() {
  local owner="${1:-${GHCR_USER:-local}}"
  local tag="${2:-latest}"
  local only="${3:-all}"
  owner="$(printf '%s' "$owner" | tr '[:upper:]' '[:lower:]')"

  if ! command -v docker >/dev/null 2>&1; then
    echo "Error: docker not found in PATH." >&2
    exit 1
  fi

  if [[ "$only" == "all" || "$only" == "server" ]]; then
    local img="ghcr.io/${owner}/xa-buddy:${tag}"
    echo "==> Building Docker image: $img"
    docker build -t "$img" -f "$ROOT_DIR/Dockerfile" "$ROOT_DIR"
  fi
  if [[ "$only" == "all" || "$only" == "voice" ]]; then
    local img="ghcr.io/${owner}/xa-buddy-voice:${tag}"
    echo "==> Building Docker image: $img"
    docker build -t "$img" -f "$VOICE_DIR/Dockerfile" "$VOICE_DIR"
  fi
}

cmd_build() {
  local target="all"
  if [[ $# -gt 0 && "$1" != --* ]]; then
    target="$1"
    shift
  fi

  local profile="debug"
  local skip_models=0
  local agent_target="aarch64-unknown-linux-musl"
  local owner="${GHCR_USER:-local}"
  local tag="latest"
  local only="all"

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --release)     profile="release"; shift ;;
      --skip-models) skip_models=1; shift ;;
      --target)      agent_target="${2:?missing --target value}"; shift 2 ;;
      --owner)       owner="${2:?missing --owner value}"; shift 2 ;;
      --tag)         tag="${2:?missing --tag value}"; shift 2 ;;
      --only)        only="${2:?missing --only value}"; shift 2 ;;
      -h|--help)     usage; return 0 ;;
      *) echo "Unknown build option: $1" >&2; exit 1 ;;
    esac
  done

  case "$target" in
    web)    do_build_web ;;
    rust)   do_build_rust "$profile" ;;
    voice)  do_build_voice "$skip_models" ;;
    agent)  do_build_agent "$agent_target" ;;
    docker) do_build_docker "$owner" "$tag" "$only" ;;
    all)
      do_build_rust "$profile"
      if command -v python3 >/dev/null 2>&1; then
        do_build_voice "$skip_models"
      else
        echo "==> Skipping xa-voice setup (python3 not installed)."
      fi
      if command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
        do_build_agent "$agent_target"
      else
        echo "==> Skipping xa-agent cross-compile (cargo-zigbuild/zig not installed)."
      fi
      if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
        do_build_docker "$owner" "$tag" "$only"
      else
        echo "==> Skipping Docker image build (docker daemon not available)."
      fi
      ;;
    *)
      echo "Unknown build target: $target (expected: all|web|rust|voice|agent|docker)" >&2
      exit 1
      ;;
  esac
}

# -----------------------------------------------------------------------------
# Docker multi-arch push to GHCR
# -----------------------------------------------------------------------------
cmd_push_docker() {
  local owner="${GHCR_USER:-}"
  local tag=""
  local platforms="linux/amd64,linux/arm64"
  local only="all"
  local push_latest=1

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --owner)     owner="${2:?missing --owner value}"; shift 2 ;;
      --tag)       tag="${2:?missing --tag value}"; shift 2 ;;
      --platform)  platforms="${2:?missing --platform value}"; shift 2 ;;
      --only)      only="${2:?missing --only value}"; shift 2 ;;
      --no-latest) push_latest=0; shift ;;
      -h|--help)   usage; return 0 ;;
      *) echo "Unknown push-docker option: $1" >&2; exit 1 ;;
    esac
  done

  if [[ -z "$owner" ]]; then
    # Try to infer owner from git remote origin
    local remote_url
    remote_url="$(git remote get-url origin 2>/dev/null || true)"
    if [[ "$remote_url" =~ github\.com[:/]([^/]+)/ ]]; then
      owner="${BASH_REMATCH[1]}"
    fi
  fi
  if [[ -z "$owner" ]]; then
    echo "Error: please specify --owner <github_user> or set GHCR_USER." >&2
    exit 1
  fi
  owner="$(printf '%s' "$owner" | tr '[:upper:]' '[:lower:]')"

  if [[ -z "$tag" && "$push_latest" -eq 0 ]]; then
    echo "Error: --no-latest requires --tag <version>." >&2
    exit 1
  fi

  if ! command -v docker >/dev/null 2>&1; then
    echo "Error: docker not found in PATH." >&2
    exit 1
  fi

  if [[ -n "${GHCR_TOKEN:-}" ]]; then
    echo "==> Logging into ghcr.io as $owner..."
    printf '%s' "$GHCR_TOKEN" | docker login ghcr.io -u "$owner" --password-stdin
  fi

  # Ensure multi-arch buildx builder exists
  local builder_name="xa-builder"
  if ! docker buildx inspect "$builder_name" >/dev/null 2>&1; then
    echo "==> Creating docker buildx builder '$builder_name'..."
    docker buildx create --name "$builder_name" --use --bootstrap
  else
    docker buildx use "$builder_name" >/dev/null
  fi

  push_one() {
    local image_name="$1"
    local context_dir="$2"
    local dockerfile="$3"
    local tag_args=()
    if [[ "$push_latest" -eq 1 ]]; then
      tag_args+=(-t "ghcr.io/${owner}/${image_name}:latest")
    fi
    if [[ -n "$tag" ]]; then
      tag_args+=(-t "ghcr.io/${owner}/${image_name}:${tag}")
    fi
    echo "==> Building & pushing ghcr.io/${owner}/${image_name} (${platforms})..."
    docker buildx build \
      --platform "$platforms" \
      -f "$dockerfile" \
      "${tag_args[@]}" \
      --push "$context_dir"
  }

  if [[ "$only" == "all" || "$only" == "server" ]]; then
    push_one "xa-buddy" "$ROOT_DIR" "$ROOT_DIR/Dockerfile"
  fi
  if [[ "$only" == "all" || "$only" == "voice" ]]; then
    push_one "xa-buddy-voice" "$VOICE_DIR" "$VOICE_DIR/Dockerfile"
  fi
  echo "==> Docker images pushed successfully."
}

# -----------------------------------------------------------------------------
# Dev server management (xa-server + optional xa-voice)
# -----------------------------------------------------------------------------
start_dev_voice() {
  local pid
  pid="$(read_pid_file "$VOICE_PID_FILE")"
  if [[ -n "$pid" ]] && is_pid_running "$pid"; then
    echo "xa-voice dev is already running (PID $pid, port $VOICE_PORT)."
    return 0
  fi
  rm -f "$VOICE_PID_FILE"

  local py="python3"
  if [[ -x "$VOICE_DIR/.venv/bin/python" ]]; then
    py="$VOICE_DIR/.venv/bin/python"
  fi

  echo "Starting xa-voice dev on port $VOICE_PORT..."
  {
    echo ""
    echo "===== $(date '+%Y-%m-%d %H:%M:%S') starting xa-voice on port $VOICE_PORT ====="
  } >> "$VOICE_LOG_FILE"

  (
    cd "$VOICE_DIR"
    XA_VOICE_PORT="$VOICE_PORT" nohup "$py" -m xa_voice.server \
      >> "$VOICE_LOG_FILE" 2>&1 < /dev/null &
    echo $! > "$VOICE_PID_FILE"
  )

  local vpid
  vpid="$(read_pid_file "$VOICE_PID_FILE")"
  sleep 0.5
  if is_pid_running "$vpid"; then
    echo "Started xa-voice PID=$vpid (ws://127.0.0.1:$VOICE_PORT/ws, Log: $VOICE_LOG_FILE)"
  else
    rm -f "$VOICE_PID_FILE"
    echo "Warning: xa-voice exited immediately. Check $VOICE_LOG_FILE" >&2
  fi
}

dev_start() {
  local profile="debug"
  local do_build=0
  local with_voice="${XA_DEV_WITH_VOICE:-0}"
  local extra_args=()

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --release)    profile="release"; shift ;;
      --build)      do_build=1; shift ;;
      --with-voice) with_voice=1; shift ;;
      --)           shift; extra_args=("$@"); break ;;
      *)            extra_args+=("$1"); shift ;;
    esac
  done

  if [[ "$with_voice" -eq 1 ]]; then
    start_dev_voice
  fi

  local pid
  pid="$(read_pid_file "$PID_FILE")"
  if [[ -n "$pid" ]] && is_pid_running "$pid"; then
    echo "xa-server dev is already running (PID $pid, bind $BIND_ADDR)."
    echo "Log: $LOG_FILE"
    return 0
  fi
  rm -f "$PID_FILE"

  local existing
  existing="$(port_listener_pid "$PORT")"
  if [[ -n "$existing" ]]; then
    local comm
    comm="$(ps -p "$existing" -o comm= 2>/dev/null | xargs || true)"
    echo "Error: port $PORT is already in use by $comm (PID $existing)." >&2
    echo "Stop it first (or run: ./scripts/xa.sh dev restart)." >&2
    return 1
  fi

  local bin="$ROOT_DIR/target/$profile/xa-server"
  if [[ "$do_build" -eq 1 ]] || [[ ! -x "$bin" ]]; then
    do_build_rust "$profile"
  fi

  local agent_bin="$ROOT_DIR/target/aarch64-unknown-linux-musl/release/xa-agent"
  if [[ "$do_build" -eq 1 ]] || [[ ! -x "$agent_bin" ]]; then
    if command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
      do_build_agent "aarch64-unknown-linux-musl"
    elif [[ ! -x "$agent_bin" ]]; then
      echo "Warning: cargo-zigbuild/zig not found; xa-agent binary not prepared." >&2
    fi
  fi

  {
    echo ""
    echo "===== $(date '+%Y-%m-%d %H:%M:%S') starting xa-server ($profile) on $BIND_ADDR ====="
  } >> "$LOG_FILE"

  RUST_LOG="$RUST_LOG_VAL" \
    nohup "$bin" --bind "$BIND_ADDR" ${extra_args[@]+"${extra_args[@]}"} \
    >> "$LOG_FILE" 2>&1 < /dev/null &

  local new_pid=$!
  echo "$new_pid" > "$PID_FILE"

  for _ in $(seq 1 20); do
    if ! is_pid_running "$new_pid"; then
      rm -f "$PID_FILE"
      echo "xa-server exited immediately. Last 30 log lines:" >&2
      tail -n 30 "$LOG_FILE" >&2 || true
      return 1
    fi
    if [[ -n "$(port_listener_pid "$PORT")" ]]; then
      break
    fi
    sleep 0.1
  done

  echo "Started xa-server ($profile) PID=$new_pid"
  echo "  URL : http://127.0.0.1:$PORT"
  echo "  Log : $LOG_FILE"
  echo "  Tail: ./scripts/xa.sh dev logs"
}

dev_stop() {
  stop_pid_cleanly "xa-server" "$PID_FILE" "$PORT" "xa-server"
  if [[ -f "$VOICE_PID_FILE" ]]; then
    stop_pid_cleanly "xa-voice" "$VOICE_PID_FILE" "$VOICE_PORT" "python"
  fi
}

dev_status() {
  local pid
  pid="$(read_pid_file "$PID_FILE")"
  if [[ -n "$pid" ]] && is_pid_running "$pid"; then
    local cmdline
    cmdline="$(ps -p "$pid" -o args= 2>/dev/null || true)"
    echo "xa-server: RUNNING  PID=$pid  Bind=$BIND_ADDR"
    echo "  Cmd : $cmdline"
    echo "  Log : $LOG_FILE"
  else
    local existing
    existing="$(port_listener_pid "$PORT")"
    if [[ -n "$existing" ]]; then
      local comm
      comm="$(ps -p "$existing" -o comm= 2>/dev/null | xargs || true)"
      echo "xa-server: UNMANAGED  port $PORT held by ${comm:-unknown} (PID $existing)"
    else
      echo "xa-server: STOPPED"
    fi
    echo "  Log : $LOG_FILE"
  fi

  local vpid
  vpid="$(read_pid_file "$VOICE_PID_FILE")"
  if [[ -n "$vpid" ]] && is_pid_running "$vpid"; then
    echo "xa-voice : RUNNING  PID=$vpid  Port=$VOICE_PORT"
    echo "  Log : $VOICE_LOG_FILE"
  else
    echo "xa-voice : STOPPED"
  fi
}

dev_logs() {
  local target="server"
  if [[ $# -gt 0 && ( "$1" == "server" || "$1" == "voice" ) ]]; then
    target="$1"
    shift
  fi
  local file="$LOG_FILE"
  [[ "$target" == "voice" ]] && file="$VOICE_LOG_FILE"

  local lines=80
  local follow=1
  while [[ $# -gt 0 ]]; do
    case "$1" in
      -n) lines="${2:-80}"; shift 2 ;;
      --once|--no-follow) follow=0; shift ;;
      *) shift ;;
    esac
  done
  touch "$file"
  if [[ "$follow" -eq 1 ]]; then
    exec tail -n "$lines" -f "$file"
  else
    tail -n "$lines" "$file"
  fi
}

cmd_dev() {
  local action="${1:-start}"
  shift || true
  case "$action" in
    start)   dev_start "$@" ;;
    stop)    dev_stop ;;
    restart) dev_stop; dev_start "$@" ;;
    status)  dev_status ;;
    logs)    dev_logs "$@" ;;
    -h|--help) usage ;;
    *)
      echo "Unknown dev action: $action (expected: start|stop|restart|status|logs)" >&2
      exit 1
      ;;
  esac
}

# -----------------------------------------------------------------------------
# Test & Clean
# -----------------------------------------------------------------------------
run_voice_pytest() {
  if [[ -x "$VOICE_DIR/.venv/bin/pytest" ]]; then
    (cd "$VOICE_DIR" && "$VOICE_DIR/.venv/bin/pytest" -q)
  elif command -v pytest >/dev/null 2>&1; then
    (cd "$VOICE_DIR" && pytest -q)
  else
    return 1
  fi
}

cmd_test() {
  local target="${1:-all}"
  case "$target" in
    web)   do_build_web ;;
    rust)  cargo test --workspace ;;
    voice) run_voice_pytest || { echo "Error: pytest not found." >&2; exit 1; } ;;
    all)
      do_build_web
      cargo test --workspace
      if ! run_voice_pytest; then
        echo "==> Skipping xa-voice pytest (pytest not installed)."
      fi
      ;;
    *)
      echo "Unknown test target: $target (expected: all|web|rust|voice)" >&2
      exit 1
      ;;
  esac
}

cmd_clean() {
  cargo clean
  rm -rf "$WEB_DIR/dist"
  echo "Cleaned target/ and packages/xa-web/dist."
}

# -----------------------------------------------------------------------------
# Entrypoint
# -----------------------------------------------------------------------------
subcmd="${1:-}"
shift || true

case "$subcmd" in
  docker-dev)          source "$ROOT_DIR/scripts/docker-dev.sh" "$@" ;;
  dev)                 cmd_dev "$@" ;;
  build)               cmd_build "$@" ;;
  push-docker|publish) cmd_push_docker "$@" ;;
  test)                cmd_test "$@" ;;
  clean)               cmd_clean ;;
  -h|--help|"")        usage ;;
  *)
    echo "Unknown command: $subcmd" >&2
    usage >&2
    exit 1
    ;;
esac

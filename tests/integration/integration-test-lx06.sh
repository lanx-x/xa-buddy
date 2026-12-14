#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "${REPO_ROOT}"

SSH_HOST="xiaoai"
REMOTE_DIR="/data/xa-companion"
TARGET="aarch64-unknown-linux-musl"
SKIP_BUILD=false
CLEANUP_ON_EXIT=false
SERVER_ARGS=()

usage() {
  cat <<'EOF'
Usage: scripts/integration-test-lx06.sh [OPTIONS]

Build (optional), deploy xa-agent to Xiaomi AI Speaker Pro (LX06) via SSH,
start xa-agent in /data/xa-companion, and launch local xa-server for Phase 1
end-to-end integration testing.

Options:
  --host <ssh_host>       SSH host alias or user@ip (default: xiaoai)
  --remote-dir <dir>      Remote install directory (default: /data/xa-companion)
  --target <triple>       Cross-compile target: aarch64-unknown-linux-musl (default)
                          or armv7-unknown-linux-musleabihf
  --skip-build            Reuse existing release binary without rebuilding
  --no-smoke              Skip TTS / PCM / GetStatus smoke tests; only monitor events
  --skip-pcm              Skip PCM audio stream test during smoke run
  --exit-after-smoke      Exit xa-server automatically after smoke tests finish
  --tts-text <text>       Custom TTS text for smoke test
  --secret <token>        Bearer token if [listen].secret is configured on agent
  --cleanup               Stop remote xa-agent when this script exits
  -h, --help              Show this help message
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --host)
      SSH_HOST="$2"
      shift 2
      ;;
    --remote-dir)
      REMOTE_DIR="$2"
      shift 2
      ;;
    --target)
      TARGET="$2"
      shift 2
      ;;
    --skip-build)
      SKIP_BUILD=true
      shift
      ;;
    --cleanup)
      CLEANUP_ON_EXIT=true
      shift
      ;;
    --no-smoke|--skip-pcm|--exit-after-smoke)
      SERVER_ARGS+=("$1")
      shift
      ;;
    --tts-text|--secret)
      SERVER_ARGS+=("$1" "$2")
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5)
BIN="target/${TARGET}/release/xa-agent"

# 1. Cross-compile xa-agent for LX06
if [[ "${SKIP_BUILD}" == "false" ]]; then
  echo "==> [1/5] Cross-compiling xa-agent (${TARGET})..."
  ./scripts/xa.sh build agent --target "${TARGET}"
else
  echo "==> [1/5] Skipping build (--skip-build)"
fi

if [[ ! -f "${BIN}" ]]; then
  echo "Error: xa-agent binary not found at ${BIN}" >&2
  echo "Run without --skip-build or execute ./scripts/xa.sh build agent --target ${TARGET}" >&2
  exit 1
fi

# 2. Verify SSH connectivity & probe LX06 environment
echo "==> [2/5] Checking SSH connectivity to '${SSH_HOST}'..."
if ! ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "echo connected" >/dev/null 2>&1; then
  echo "Error: failed to connect to '${SSH_HOST}' via SSH key auth." >&2
  exit 1
fi

AGENT_IP="$(ssh -G "${SSH_HOST}" | awk '$1 == "hostname" { print $2; exit }')"
if [[ -z "${AGENT_IP}" || "${AGENT_IP}" == "${SSH_HOST}" ]]; then
  AGENT_IP="$(ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "ip route get 1.1.1.1 2>/dev/null | awk '{for(i=1;i<=NF;i++) if(\$i==\"src\") {print \$(i+1); exit}}'" || true)"
fi
echo "    Resolved speaker address: ${AGENT_IP:-<auto-discover>}"

echo "==> [3/5] Probing speaker environment..."
ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "
  echo '    Kernel: ' \$(uname -a)
  echo '    Model:  ' \$(micocfg_model 2>/dev/null || echo unknown)
  echo '    Status: ' \$(mphelper mute_stat 2>/dev/null || echo unavailable)
  echo '    ALSA PCM devices (first 12 lines):'
  aplay -L 2>/dev/null | head -n 12 | sed 's/^/      /' || true
"

# 3. Deploy binary & config to /data/xa-companion and start xa-agent
echo "==> [4/5] Deploying xa-agent to ${SSH_HOST}:${REMOTE_DIR}..."
ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "
  mkdir -p '${REMOTE_DIR}'
  if [ -f '${REMOTE_DIR}/xa-agent.pid' ]; then
    OLD_PID=\$(cat '${REMOTE_DIR}/xa-agent.pid' 2>/dev/null || true)
    if [ -n \"\${OLD_PID}\" ]; then
      kill \"\${OLD_PID}\" 2>/dev/null || true
    fi
  fi
  killall xa-agent 2>/dev/null || true
  sleep 1
"

# Stream binary over SSH stdin to avoid relying on sftp-server on OpenWrt/LEDE
ssh "${SSH_OPTS[@]}" "${SSH_HOST}" \
  "cat > '${REMOTE_DIR}/xa-agent.new' && chmod +x '${REMOTE_DIR}/xa-agent.new' && mv '${REMOTE_DIR}/xa-agent.new' '${REMOTE_DIR}/xa-agent'" \
  < "${BIN}"

# Upload default config only if agent.toml does not already exist on the speaker
if ! ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "test -f '${REMOTE_DIR}/agent.toml'"; then
  echo "    Uploading default config to ${REMOTE_DIR}/agent.toml..."
  ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "cat > '${REMOTE_DIR}/agent.toml'" <<'EOF'
ws_bind = "0.0.0.0:9090"
discovery_port = 19090
platform = "xiaomi_lx06"
input_provider = "xiaomi_aivs_hook"
EOF
else
  echo "    Preserving existing ${REMOTE_DIR}/agent.toml"
fi

echo "    Starting xa-agent daemon on speaker..."
ssh "${SSH_OPTS[@]}" "${SSH_HOST}" \
  "sh -c \"cd '${REMOTE_DIR}' && RUST_LOG=info ./xa-agent --config '${REMOTE_DIR}/agent.toml' </dev/null >'${REMOTE_DIR}/xa-agent.log' 2>&1 & echo \\\$! > '${REMOTE_DIR}/xa-agent.pid'\""

sleep 1
if ! ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "kill -0 \$(cat '${REMOTE_DIR}/xa-agent.pid') 2>/dev/null"; then
  echo "Error: xa-agent exited immediately on speaker. Remote log:" >&2
  ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "cat '${REMOTE_DIR}/xa-agent.log' 2>/dev/null || true" >&2
  exit 1
fi
echo "    xa-agent is running (PID: $(ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "cat '${REMOTE_DIR}/xa-agent.pid'"))."

cleanup() {
  if [[ "${CLEANUP_ON_EXIT}" == "true" ]]; then
    echo ""
    echo "==> Stopping remote xa-agent (--cleanup)..."
    ssh "${SSH_OPTS[@]}" "${SSH_HOST}" "
      if [ -f '${REMOTE_DIR}/xa-agent.pid' ]; then
        kill \$(cat '${REMOTE_DIR}/xa-agent.pid') 2>/dev/null || true
      fi
      killall xa-agent 2>/dev/null || true
    " || true
  else
    echo ""
    echo "==> Local xa-server stopped. Remote xa-agent remains running on ${SSH_HOST}."
    echo "    View logs: ssh ${SSH_HOST} 'tail -f ${REMOTE_DIR}/xa-agent.log'"
    echo "    Stop it:   ssh ${SSH_HOST} 'kill \$(cat ${REMOTE_DIR}/xa-agent.pid)'"
  fi
}
trap cleanup EXIT

# 4. Launch local xa-server microkernel (Web UI: http://127.0.0.1:37891)
echo "==> [5/5] Starting local xa-server (Web UI: http://127.0.0.1:37891)..."
if [[ -n "${AGENT_IP}" ]]; then
  cargo run --package xa-server -- --agent-ip "${AGENT_IP}" ${SERVER_ARGS[@]+"${SERVER_ARGS[@]}"}
else
  cargo run --package xa-server -- ${SERVER_ARGS[@]+"${SERVER_ARGS[@]}"}
fi

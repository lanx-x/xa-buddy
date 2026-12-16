# Sourced by xa.sh. Publish files by rename so a running container can finish
# using the previous executable even when Cargo replaces its build output.
DEV_APP="$ROOT_DIR/target/docker-dev"

dev_compose() {
  docker compose -p xa-buddy-dev -f docker-compose.dev.yml "$@"
}

publish_dev_binary() {
  local src="$1" dest="$DEV_APP/$2"
  mkdir -p "$DEV_APP"
  if [[ ! -f "$dest" || "$src" -nt "$dest" ]] || ! cmp -s "$src" "$dest"; then
    install -m 755 "$src" "$dest.new"
    mv -f "$dest.new" "$dest"
  fi
}

publish_dev_agent() {
  local target="$1" arch="${1%%-*}"
  publish_dev_binary "target/$target/release/xa-agent" "xa-agent-$arch"
  if [[ "$arch" == aarch64 ]]; then
    ln -sfn xa-agent-aarch64 "$DEV_APP/xa-agent"
  fi
}

prepare_dev_app() {
  local target skill dir
  local web_sources=("$WEB_DIR/src" "$WEB_DIR/public" "$WEB_DIR/scripts" "$WEB_DIR"/*.json
                     "$WEB_DIR/vite.config.ts" "$WEB_DIR/index.html" docs/SKILL_DEV_GUIDE.md)
  case "$(docker info --format '{{.Architecture}}')" in
    arm64|aarch64) target=aarch64-unknown-linux-musl ;;
    amd64|x86_64) target=x86_64-unknown-linux-musl ;;
    *) echo "Docker needs a running arm64 or amd64 Linux engine." >&2; return 1 ;;
  esac
  if [[ ! -f "$WEB_DIR/dist/index.html" || -e "$WEB_DIR/dist/404.html" ]] ||
     [[ -n "$(find "${web_sources[@]}" -newer "$WEB_DIR/dist/index.html" -print -quit)" ]]; then
    do_build_web
  fi
  rustup target list --installed | grep -Fxq "$target" || rustup target add "$target"
  CARGO_PROFILE_DEV_DEBUG=0 cargo zigbuild --locked --target "$target" -p xa-server -p xa-skills-builtin
  mkdir -p "$DEV_APP/data" "$DEV_APP/web" data
  publish_dev_binary "target/$target/debug/xa-server" xa-server
  publish_dev_binary "target/$target/debug/xa-skills-builtin" xa-skills-builtin
  for skill in echo schedule webhook; do
    dir="$DEV_APP/skills/xa-skill-$skill"
    mkdir -p "$dir/bin" "$dir/ui"
    cp "packages/xa-server/xa-skill/xa-skill-$skill/skill.toml" "$dir/skill.toml"
    ln -sfn ../../../xa-skills-builtin "$dir/bin/xa-skill-$skill"
  done
  for target in aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf; do
    if [[ -x "target/$target/release/xa-agent" ]]; then
      publish_dev_agent "$target"
    fi
  done
}

# The container's default route points at a private bridge. Use the host
# address for speaker downloads unless the developer has chosen an override.
configure_dev_audio() {
  local ip="" iface
  if [[ -n "${XA_AUDIO_BASE_URL:-}" ]] || grep -q '^XA_AUDIO_BASE_URL=' .env 2>/dev/null; then
    return
  fi
  case "$(uname -s)" in
    Darwin)
      iface="$(route -n get default 2>/dev/null | awk '/interface:/{print $2}' || true)"
      ip="$(ipconfig getifaddr "$iface" 2>/dev/null || true)" ;;
    Linux)
      ip="$(ip -4 route get 192.0.2.1 2>/dev/null | awk '{for(i=1;i<NF;i++) if($i=="src") print $(i+1)}' || true)" ;;
  esac
  if [[ -n "$ip" ]]; then
    export XA_AUDIO_BASE_URL="http://$ip:37890"
  else
    echo "Set XA_AUDIO_BASE_URL to a host URL reachable by the speaker." >&2
  fi
}

start_dev_container() {
  local pid network
  pid="$(read_pid_file "$PID_FILE")"
  if is_pid_running "$pid"; then
    echo "Native dev server is running. Run make dev-native-stop first." >&2
    return 1
  fi
  if [[ -n "$(docker ps -q --filter publish=37890 --filter name='^/xa-server$')" ]]; then
    echo "xa-server already publishes 37890. Stop it before sharing ./data." >&2
    return 1
  fi
  prepare_dev_app
  if ! docker image inspect xa-buddy:dev-runtime >/dev/null 2>&1; then
    dev_compose build xa-server
  fi
  # Reuse the optional voice service's network when started from this checkout.
  if [[ "$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' xa-voice 2>/dev/null || true)" == "$ROOT_DIR" ]]; then
    network="$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' xa-voice)_default"
    if docker network inspect "$network" >/dev/null 2>&1; then
      export XA_DEV_NETWORK="$network" XA_DEV_EXTERNAL_NETWORK=true
    fi
  fi
  configure_dev_audio
  dev_compose up -d --no-build --force-recreate xa-server
  for _ in {1..50}; do
    if curl --noproxy '*' -fs --max-time 1 http://127.0.0.1:37890/ >/dev/null; then
      echo "http://127.0.0.1:37890 (make dev-logs to follow logs)"
      return
    fi
    sleep .2
  done
  echo "Web UI did not become ready. Check make dev-logs." >&2
  return 1
}

case "${1:-start}" in
  start) start_dev_container ;;
  stop) dev_compose stop xa-server ;;
  logs) dev_compose logs -f --tail=80 xa-server ;;
  shell) dev_compose exec xa-server sh ;;
  runtime) dev_compose build xa-server ;;
  web) do_build_web ;;
  agent)
    target="${XA_AGENT_TARGET:-aarch64-unknown-linux-musl}"
    do_build_agent "$target"
    publish_dev_agent "$target"
    ;;
  *) echo "Unknown docker-dev action: $1" >&2; exit 1 ;;
esac

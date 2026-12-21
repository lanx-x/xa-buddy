use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::fs;
use tokio::sync::Mutex;
use uuid::Uuid;

const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const AGENT_VERSION: &str = env!("XA_AGENT_TARGET_VERSION");
const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Arch {
    Aarch64,
    Armv7,
    X86_64,
}

impl Arch {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "aarch64" | "arm64" => Some(Self::Aarch64),
            "armv7" | "armv7l" | "arm" | "armhf" => Some(Self::Armv7),
            "x86_64" | "amd64" => Some(Self::X86_64),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Aarch64 => "aarch64",
            Self::Armv7 => "armv7",
            Self::X86_64 => "x86_64",
        }
    }

    fn filename(self) -> String {
        format!("xa-agent-linux-{}", self.name())
    }
}

pub struct Distribution {
    root: PathBuf,
    dev_dir: Option<PathBuf>,
    base: String,
    client: reqwest::Client,
    locks: [Mutex<()>; 3],
}

pub struct Binary {
    pub bytes: Vec<u8>,
    pub version: String,
    pub sha256: String,
}

impl Distribution {
    pub fn new(data_dir: &Path) -> Result<Self> {
        Ok(Self {
            root: data_dir.join("agent").join(AGENT_VERSION),
            dev_dir: std::env::var_os("XA_DEV_AGENT_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            base: format!("https://github.com/lanx-x/xa-buddy/releases/download/v{VERSION}"),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(90))
                .build()?,
            locks: Default::default(),
        })
    }

    async fn fetch(&self, name: &str, limit: usize) -> Result<Vec<u8>> {
        let response = self
            .client
            .get(format!("{}/{name}", self.base))
            .send()
            .await?;
        if !response.status().is_success() {
            bail!(
                "下载 {name} 失败（HTTP {}），请检查服务端网络和 v{VERSION} 发布附件",
                response.status().as_u16()
            )
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            bail!("{name} 超出大小限制")
        }
        let mut bytes = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > limit - bytes.len() {
                bail!("{name} 超出大小限制")
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    /// Version embedded in the locally served development agent binary, if configured.
    pub async fn local_version(&self, arch: Arch) -> Option<String> {
        let dev = self.dev_dir.as_ref()?;
        let local = dev.join(arch.filename());
        let bytes = match fs::read(&local).await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
            Err(err) => {
                tracing::warn!(
                    event_name = "agent.local_version",
                    path = %local.display(),
                    error = %err,
                    "读取本地开发助手失败"
                );
                return None;
            }
        };
        match extract_embedded_agent_version(&bytes) {
            Some(version) => Some(version),
            None => {
                tracing::warn!(
                    event_name = "agent.local_version",
                    path = %local.display(),
                    "本地开发助手缺少版本标识"
                );
                None
            }
        }
    }

    // Each request verifies the exact bytes returned, including offline cache hits.
    pub async fn get(&self, arch: Arch) -> Result<Binary> {
        let _guard = self.locks[arch as usize].lock().await;
        let name = arch.filename();
        if let Some(dev) = &self.dev_dir {
            let local = dev.join(&name);
            if local.try_exists()? {
                return verify(fs::read(local).await?, arch, None)
                    .context("本地开发助手无效，请重新执行 make dev-agent");
            }
        }
        let path = self.root.join(&name);
        let digest = self.root.join(format!("{name}.sha256"));
        if let (Ok(bytes), Ok(hash)) = (fs::read(&path).await, fs::read_to_string(&digest).await) {
            match verify(bytes, arch, Some(hash.trim())) {
                Ok(binary) => return Ok(binary),
                Err(e) => {
                    tracing::warn!(event_name="agent.cache",%name,error=%e,"缓存校验失败，重新下载助手")
                }
            }
        }

        tracing::info!(event_name="agent.download",%name,version=AGENT_VERSION,"正在下载音箱助手");
        let manifest = self.fetch("checksums.txt", 64 * 1024).await?;
        let expected = checksum(std::str::from_utf8(&manifest)?, &name)?;
        let binary = verify(self.fetch(&name, MAX_BYTES).await?, arch, Some(expected))?;
        fs::create_dir_all(&self.root).await?;
        atomic_write(&path, &binary.bytes).await?;
        atomic_write(&digest, binary.sha256.as_bytes()).await?;
        Ok(binary)
    }
}

fn checksum<'a>(text: &'a str, name: &str) -> Result<&'a str> {
    let mut matches = text
        .lines()
        .filter_map(|line| line.split_once("  "))
        .filter(|(_, file)| *file == name);
    let (hash, _) = matches.next().context("发布清单缺少对应架构的助手")?;
    if matches.next().is_some() || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        bail!("助手校验清单无效")
    }
    Ok(hash)
}

async fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_file_name(format!(".tmp-{}", Uuid::new_v4()));
    let result = async {
        fs::write(&tmp, bytes).await?;
        fs::rename(&tmp, path).await
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&tmp).await;
    }
    result.context("保存音箱助手缓存失败")
}

fn verify(bytes: Vec<u8>, arch: Arch, expected: Option<&str>) -> Result<Binary> {
    if bytes.len() > MAX_BYTES
        || bytes.len() < 20
        || !bytes.starts_with(b"\x7fELF")
        || bytes[5] != 1
    {
        bail!("无效的 Linux 助手程序")
    }
    let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    let actual = match (bytes[4], machine) {
        (2, 183) => Arch::Aarch64,
        (1, 40) => Arch::Armv7,
        (2, 62) => Arch::X86_64,
        _ => bail!("不支持的助手架构"),
    };
    if actual != arch {
        bail!("助手架构与音箱不匹配")
    }
    let sha256 = xa_agent_protocol::sha256_hex(&bytes);
    if expected.is_some_and(|hash| !sha256.eq_ignore_ascii_case(hash)) {
        bail!("音箱助手 SHA-256 校验失败")
    }
    let version = extract_embedded_agent_version(&bytes).context("缺少助手版本标识")?;
    if version.split('+').next() != Some(AGENT_VERSION) {
        bail!("助手版本 {version} 与目标版本 {AGENT_VERSION} 不匹配")
    }
    Ok(Binary {
        bytes,
        version,
        sha256,
    })
}

fn extract_embedded_agent_version(bytes: &[u8]) -> Option<String> {
    const PREFIX: &[u8] = b"XA_AGENT_VER=";
    bytes
        .windows(PREFIX.len())
        .enumerate()
        .filter(|(_, w)| *w == PREFIX)
        .find_map(|(i, _)| {
            let rest = &bytes[i + PREFIX.len()..];
            let end = rest.iter().take(96).position(|&b| b == 0)?;
            let version = std::str::from_utf8(&rest[..end]).ok()?;
            semver::Version::parse(version).ok()?;
            Some(version.into())
        })
}

fn escape_sh_single(s: &str) -> String {
    s.replace('\'', "'\\''")
}

/// Derives the reverse WebSocket endpoint URL and `allow_insecure_ws` flag from an HTTP(S) server base URL.
pub fn derive_reverse_ws_url(server_base_url: &str) -> (String, bool) {
    let trimmed = server_base_url.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        (format!("wss://{rest}/api/v1/agent/ws"), false)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (format!("ws://{rest}/api/v1/agent/ws"), true)
    } else if trimmed.starts_with("wss://") {
        if trimmed.ends_with("/api/v1/agent/ws") {
            (trimmed.to_string(), false)
        } else {
            (format!("{trimmed}/api/v1/agent/ws"), false)
        }
    } else if trimmed.starts_with("ws://") {
        if trimmed.ends_with("/api/v1/agent/ws") {
            (trimmed.to_string(), true)
        } else {
            (format!("{trimmed}/api/v1/agent/ws"), true)
        }
    } else {
        (format!("ws://{trimmed}/api/v1/agent/ws"), true)
    }
}

/// Renders a POSIX `sh` bootstrap script compatible with LX06 OpenWrt BusyBox `ash`.
pub fn render_install_script(
    server_base_url: &str,
    requires_secret: bool,
    device_id: Option<&str>,
) -> String {
    let base = escape_sh_single(server_base_url.trim_end_matches('/'));
    let (reverse_ws_url, allow_insecure_ws) = derive_reverse_ws_url(server_base_url);
    let reverse_ws_escaped = serde_json::to_string(&reverse_ws_url).unwrap();
    let device_id_line = device_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("device_id = {}", serde_json::to_string(id).unwrap()))
        .unwrap_or_default();
    let prompt = if requires_secret {
        r#"
if [ -z "$XA_AGENT_SECRET" ]; then
  printf '请输入服务器连接密钥：' >/dev/tty
  saved_tty=$(stty -g </dev/tty)
  trap 'stty "$saved_tty" </dev/tty' EXIT
  stty -echo </dev/tty
  IFS= read -r XA_AGENT_SECRET </dev/tty
  stty "$saved_tty" </dev/tty
  trap - EXIT
  printf '\n' >/dev/tty
fi
[ -n "$XA_AGENT_SECRET" ] || exit 1
"#
    } else {
        ""
    };

    format!(
        r#"#!/bin/sh
set -eu

SERVER_URL='{base}'
XA_AGENT_SECRET=${{XA_AGENT_SECRET:-}}
{prompt}

echo "==> [xa-agent] Detecting environment..."
RAW_ARCH="$(uname -m 2>/dev/null || echo unknown)"
case "$RAW_ARCH" in
  aarch64|arm64) ARCH="aarch64" ;;
  armv7*|armv8l|armhf)   ARCH="armv7" ;;
  x86_64|amd64)  ARCH="x86_64" ;;
  *) echo "Unsupported speaker architecture: $RAW_ARCH" >&2; exit 1 ;;
esac

if [ -d /data ] && [ -w /data ]; then
  INSTALL_DIR="/data/xa-agent"
else
  INSTALL_DIR="/tmp/xa-agent"
fi
mkdir -p "$INSTALL_DIR"

BIN_PATH="$INSTALL_DIR/xa-agent"
TMP_PATH="$INSTALL_DIR/.xa-agent.new.$$"
trap 'rm -f "$TMP_PATH"' EXIT
CFG_PATH="$INSTALL_DIR/agent.toml"
LOG_PATH="/tmp/xa-agent.log"
DOWNLOAD_URL="$SERVER_URL/api/v1/agent/binary?arch=$ARCH"

echo "==> [xa-agent] Downloading binary ($ARCH) from $DOWNLOAD_URL ..."
if command -v curl >/dev/null 2>&1; then
  curl -fsSL -o "$TMP_PATH" "$DOWNLOAD_URL"
elif command -v wget >/dev/null 2>&1; then
  wget -O "$TMP_PATH" "$DOWNLOAD_URL"
else
  echo "ERROR: neither curl nor wget is available on this device" >&2
  exit 1
fi

if [ ! -s "$TMP_PATH" ]; then
  echo "ERROR: downloaded xa-agent binary is empty" >&2
  rm -f "$TMP_PATH"
  exit 1
fi

chmod 755 "$TMP_PATH"

echo "==> [xa-agent] Stopping any existing xa-agent process..."
killall xa-agent 2>/dev/null || true
sleep 1

mv -f "$TMP_PATH" "$BIN_PATH"

umask 077
touch "$CFG_PATH"
chmod 600 "$CFG_PATH"
cat > "$CFG_PATH" <<'EOF'
{device_id_line}

[watcher]
instruction_log_path = "/tmp/mico_aivs_lab/instruction.log"
poll_interval_ms = 40

[playback]
status_poll_interval_ms = 1000
default_interrupt_mode = "soft"
suppress_mute_volume = true
suppress_ttl_ms = 12000

[server]
url = {reverse_ws_escaped}
allow_insecure_ws = {allow_insecure_ws}
EOF
if [ -n "$XA_AGENT_SECRET" ]; then
  escaped=$(printf '%s' "$XA_AGENT_SECRET" | sed 's/\\/\\\\/g; s/"/\\"/g')
  printf 'secret = "%s"\n' "$escaped" >> "$CFG_PATH"
fi
unset XA_AGENT_SECRET

START_SCRIPT="$INSTALL_DIR/start.sh"
cat > "$START_SCRIPT" <<EOF
#!/bin/sh
if ps 2>/dev/null | grep -v grep | grep -q "$BIN_PATH"; then
  exit 0
fi
if command -v setsid >/dev/null 2>&1; then
  setsid "$BIN_PATH" --config "$CFG_PATH" </dev/null >"$LOG_PATH" 2>&1 &
elif command -v nohup >/dev/null 2>&1; then
  nohup "$BIN_PATH" --config "$CFG_PATH" </dev/null >"$LOG_PATH" 2>&1 &
else
  ( trap '' HUP; exec "$BIN_PATH" --config "$CFG_PATH" </dev/null >"$LOG_PATH" 2>&1 ) &
fi
EOF
chmod 755 "$START_SCRIPT"

if [ -f /data/init.sh ] && [ -w /data/init.sh ]; then
  if grep -q "$START_SCRIPT" /data/init.sh 2>/dev/null; then
    echo "==> [xa-agent] Boot autostart already configured in /data/init.sh"
  else
    printf '\n# xa-agent autostart\n%s\n' "$START_SCRIPT" >> /data/init.sh
    echo "==> [xa-agent] Added boot autostart to /data/init.sh"
  fi
fi

echo "==> [xa-agent] Starting xa-agent in background..."
"$START_SCRIPT"
sleep 1

if ps 2>/dev/null | grep -v grep | grep -q "$BIN_PATH"; then
  echo "✅ xa-agent is running! (dir: $INSTALL_DIR)"
  echo "   Logs: tail -f $LOG_PATH"
else
  echo "⚠️  xa-agent started, check logs if not visible in ps: tail -n 30 $LOG_PATH"
fi
"#
    )
}

#[cfg(test)]
mod install_tests {
    use super::*;

    #[test]
    fn installer_has_one_server_and_no_embedded_credentials() {
        for (url, ws, prompt) in [
            (
                "https://example.local",
                "wss://example.local/api/v1/agent/ws",
                true,
            ),
            (
                "http://example.local:37890",
                "ws://example.local:37890/api/v1/agent/ws",
                false,
            ),
        ] {
            let script = render_install_script(url, prompt, Some("speaker-01"));
            let raw = script
                .split_once("<<'EOF'\n")
                .unwrap()
                .1
                .split_once("\nEOF")
                .unwrap()
                .0;
            let config: toml::Value = toml::from_str(raw).unwrap();
            assert_eq!(config["server"]["url"].as_str(), Some(ws));
            assert_eq!(
                config["server"]["allow_insecure_ws"].as_bool(),
                Some(!prompt)
            );
            assert!(config["server"].get("secret").is_none());
            assert_eq!(script.contains("read -r XA_AGENT_SECRET"), prompt);
            assert!(std::process::Command::new("sh")
                .args(["-n", "-c", &script])
                .status()
                .unwrap()
                .success());
        }
    }
}

#[cfg(test)]
mod distribution_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    fn fixture(version: &str) -> Vec<u8> {
        let mut buf = vec![0; 64];
        buf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        buf[18] = 183;
        buf.extend_from_slice(format!("XA_AGENT_VER={version}+test\0").as_bytes());
        buf
    }

    #[test]
    fn reject_bad_arch_version_and_digest() {
        assert_eq!(Arch::parse("arm"), Some(Arch::Armv7));
        assert_eq!(Arch::parse("../arm64"), None);
        assert_eq!(Arch::parse(""), None);
        assert!(verify(fixture(AGENT_VERSION), Arch::Armv7, None).is_err());
        assert!(verify(fixture("999.0.0"), Arch::Aarch64, None).is_err());
        assert!(verify(fixture(AGENT_VERSION), Arch::Aarch64, Some(&"0".repeat(64))).is_err());
        let line = format!("{}  xa-agent-linux-aarch64\n", "a".repeat(64));
        assert!(checksum(&line, "xa-agent-linux-armv7").is_err());
        assert!(checksum(&line.repeat(2), "xa-agent-linux-aarch64").is_err());
        assert!(checksum("bad  file", "file").is_err());
    }

    #[tokio::test]
    async fn download_once_repair_corruption_and_serve_offline() -> Result<()> {
        use axum::{routing::get, Router};
        let dir = std::env::temp_dir().join(format!("xa-dist-{}", Uuid::new_v4()));
        let mut dist = Distribution::new(&dir)?;
        dist.dev_dir = None;
        dist.client = reqwest::Client::builder().no_proxy().build()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        dist.base = format!("http://{}", listener.local_addr()?);
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let hash = xa_agent_protocol::sha256_hex(&fixture(AGENT_VERSION));
        let app = Router::new()
            .route(
                "/checksums.txt",
                get(move || async move {
                    format!(
                        "{hash}  xa-agent-linux-aarch64\n{}  xa-agent-linux-armv7\n",
                        "0".repeat(64)
                    )
                }),
            )
            .route(
                "/xa-agent-linux-aarch64",
                get(move || async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    fixture(AGENT_VERSION)
                }),
            )
            .route(
                "/xa-agent-linux-armv7",
                get(|| async {
                    let mut file = fixture(AGENT_VERSION);
                    file[4] = 1;
                    file[18] = 40;
                    file
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let arch = Arch::Aarch64;
        let (first, second) = tokio::join!(dist.get(arch), dist.get(arch));
        assert_eq!(first?.bytes, second?.bytes);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(dist.get(Arch::Armv7).await.is_err());
        assert!(!dist.root.join(Arch::Armv7.filename()).exists());
        fs::write(dist.root.join(arch.filename()), b"broken").await?;
        assert_eq!(dist.get(arch).await?.bytes, fixture(AGENT_VERSION));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
        let _ = server.await;
        let mut offline = Distribution::new(&dir)?;
        offline.dev_dir = None;
        offline.base = dist.base;
        offline.client = dist.client;
        assert_eq!(offline.get(arch).await?.version, format!("{AGENT_VERSION}+test"));
        fs::remove_dir_all(dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn reads_local_dev_agent_version() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("xa-dist-dev-{}", Uuid::new_v4()));
        let mut dist = Distribution::new(&dir)?;
        dist.dev_dir = Some(dir.join("agents"));
        let arch = Arch::Aarch64;
        assert_eq!(dist.local_version(arch).await, None);
        fs::create_dir_all(dist.dev_dir.as_ref().unwrap()).await?;
        fs::write(
            dist.dev_dir.as_ref().unwrap().join(arch.filename()),
            fixture(AGENT_VERSION),
        )
        .await?;
        assert_eq!(
            dist.local_version(arch).await,
            Some(format!("{AGENT_VERSION}+test"))
        );
        fs::remove_dir_all(dir).await?;
        Ok(())
    }
}

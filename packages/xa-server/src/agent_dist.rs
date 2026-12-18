use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_AGENT_BINARY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostedAgentInfo {
    pub available: bool,
    pub arch: String,
    pub version: String,
    pub sha256: Option<String>,
    pub size_bytes: Option<u64>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StoredAgentMeta {
    version: Option<String>,
    arch: Option<String>,
    sha256: Option<String>,
}

pub fn normalize_arch(raw: Option<&str>) -> String {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("aarch64") | Some("arm64") => "aarch64".to_string(),
        Some("armv7") | Some("armv7l") | Some("arm") | Some("armhf") => "armv7".to_string(),
        Some("x86_64") | Some("amd64") => "x86_64".to_string(),
        _ => "aarch64".to_string(),
    }
}

pub fn resolve_agent_binary(
    data_dir: &Path,
    requested_arch: Option<&str>,
) -> Option<(PathBuf, String, String)> {
    let arch = normalize_arch(requested_arch);
    let agent_dir = data_dir.join("agent");

    let mut candidates: Vec<(PathBuf, String, String)> = Vec::new();
    if requested_arch.is_some() {
        candidates.push((
            agent_dir.join(format!("xa-agent-{arch}")),
            arch.clone(),
            "uploaded".to_string(),
        ));
    }
    if requested_arch.is_none() || load_meta(data_dir).arch.as_deref() == Some(arch.as_str()) {
        candidates.push((
            agent_dir.join("xa-agent"),
            arch.clone(),
            "uploaded".to_string(),
        ));
    }
    // Check cargo cross-compile output directories (LX06 primary aarch64 + armv7 fallback)
    let target_order: &[(&str, &str)] = match arch.as_str() {
        "armv7" => &[
            ("armv7-unknown-linux-musleabihf", "armv7"),
            ("aarch64-unknown-linux-musl", "aarch64"),
        ],
        "x86_64" => &[
            ("x86_64-unknown-linux-musl", "x86_64"),
            ("aarch64-unknown-linux-musl", "aarch64"),
        ],
        _ => &[
            ("aarch64-unknown-linux-musl", "aarch64"),
            ("armv7-unknown-linux-musleabihf", "armv7"),
        ],
    };

    for (triple, a) in target_order {
        candidates.push((
            PathBuf::from(format!("target/{triple}/release/xa-agent")),
            (*a).to_string(),
            format!("target/{triple}/release"),
        ));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push((
                dir.join(format!("xa-agent-{arch}")),
                arch.clone(),
                "bin".to_string(),
            ));
            if requested_arch.is_none() || arch == "aarch64" {
                candidates.push((dir.join("xa-agent"), arch.clone(), "bin".to_string()));
            }
        }
    }

    for (path, resolved_arch, source) in candidates {
        if (requested_arch.is_none() || resolved_arch == arch) && path.is_file() {
            return Some((path, resolved_arch, source));
        }
    }
    None
}

pub fn inspect_hosted_agent(data_dir: &Path, requested_arch: Option<&str>) -> HostedAgentInfo {
    let meta = load_meta(data_dir);
    let Some((path, arch, source)) = resolve_agent_binary(data_dir, requested_arch) else {
        return HostedAgentInfo {
            available: false,
            arch: normalize_arch(requested_arch),
            version: env!("CARGO_PKG_VERSION").to_string(),
            sha256: None,
            size_bytes: None,
            source: None,
        };
    };

    let size_bytes = std::fs::metadata(&path).ok().map(|m| m.len());
    let binary_bytes = std::fs::read(&path).ok();
    let sha256 = binary_bytes
        .as_deref()
        .map(xa_agent_protocol::sha256_hex)
        .or(meta.sha256);
    let embedded_ver = binary_bytes
        .as_deref()
        .and_then(extract_embedded_agent_version);
    let version = if let Some(ver) = embedded_ver {
        ver
    } else if source == "uploaded" {
        meta.version
            .or_else(|| {
                sha256
                    .as_deref()
                    .map(|h| format!("{}+{}", env!("CARGO_PKG_VERSION"), &h[..8.min(h.len())]))
            })
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
    } else if let Some(h) = sha256.as_deref() {
        format!("{}+{}", env!("CARGO_PKG_VERSION"), &h[..8.min(h.len())])
    } else {
        env!("CARGO_PKG_VERSION").to_string()
    };

    HostedAgentInfo {
        available: true,
        arch: if source == "uploaded" {
            meta.arch.unwrap_or(arch)
        } else {
            arch
        },
        version,
        sha256,
        size_bytes,
        source: Some(source),
    }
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

pub fn update_artifact(bytes: &[u8], arch: &str) -> Option<(String, String)> {
    if !bytes.starts_with(b"\x7fELF") || bytes.len() < 20 || bytes[5] != 1 {
        return None;
    }
    let actual = match u16::from_le_bytes([bytes[18], bytes[19]]) {
        183 => "aarch64",
        40 => "armv7",
        62 => "x86_64",
        _ => return None,
    };
    if actual != arch {
        return None;
    }
    Some((
        extract_embedded_agent_version(bytes)?,
        xa_agent_protocol::sha256_hex(bytes),
    ))
}

#[test]
fn require_matching_elf_and_exact_version() {
    let mut b = vec![0; 20];
    b[..4].copy_from_slice(b"\x7fELF");
    b[5] = 1;
    b[18] = 183;
    assert!(update_artifact(&b, "aarch64").is_none());
    b.extend_from_slice(b"XA_AGENT_VER=bad\0XA_AGENT_VER=1.0.3+build\0");
    assert!(update_artifact(&b, "armv7").is_none());
    assert_eq!(update_artifact(&b, "aarch64").unwrap().0, "1.0.3+build");
}

pub fn save_uploaded_binary(
    data_dir: &Path,
    arch: Option<&str>,
    version: Option<&str>,
    bytes: &[u8],
) -> Result<HostedAgentInfo> {
    if bytes.len() < 4096 {
        bail!(
            "上传的文件过小（{} 字节），不是有效的 xa-agent 可执行文件",
            bytes.len()
        );
    }
    if bytes.len() > MAX_AGENT_BINARY_BYTES {
        bail!("文件超过 64 MiB 大小限制");
    }

    let agent_dir = data_dir.join("agent");
    std::fs::create_dir_all(&agent_dir)
        .with_context(|| format!("failed to create {}", agent_dir.display()))?;

    let norm_arch = normalize_arch(arch);
    let sha256 = xa_agent_protocol::sha256_hex(bytes);
    let ver = version
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    let dst = agent_dir.join("xa-agent");
    let tmp = agent_dir.join(format!("xa-agent.{}.tmp", Uuid::new_v4()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, &dst)?;

    // Also store arch-specific copy when arch is specified
    if arch.is_some() {
        let arch_dst = agent_dir.join(format!("xa-agent-{norm_arch}"));
        let arch_tmp = agent_dir.join(format!("xa-agent-{norm_arch}.{}.tmp", Uuid::new_v4()));
        std::fs::write(&arch_tmp, bytes)?;
        std::fs::rename(&arch_tmp, &arch_dst)?;
    }

    let meta = StoredAgentMeta {
        version: Some(ver.clone()),
        arch: Some(norm_arch.clone()),
        sha256: Some(sha256.clone()),
    };
    let meta_json = serde_json::to_string_pretty(&meta)?;
    std::fs::write(agent_dir.join("meta.json"), meta_json)?;

    Ok(HostedAgentInfo {
        available: true,
        arch: norm_arch,
        version: ver,
        sha256: Some(sha256),
        size_bytes: Some(bytes.len() as u64),
        source: Some("uploaded".to_string()),
    })
}

fn load_meta(data_dir: &Path) -> StoredAgentMeta {
    let path = data_dir.join("agent").join("meta.json");
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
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
RAW_ARCH="$(uname -m 2>/dev/null || echo aarch64)"
case "$RAW_ARCH" in
  aarch64|arm64) ARCH="aarch64" ;;
  armv7*|arm*)   ARCH="armv7" ;;
  x86_64|amd64)  ARCH="x86_64" ;;
  *)             ARCH="aarch64" ;;
esac

if [ -d /data ] && [ -w /data ]; then
  INSTALL_DIR="/data/xa-agent"
else
  INSTALL_DIR="/tmp/xa-agent"
fi
mkdir -p "$INSTALL_DIR"

BIN_PATH="$INSTALL_DIR/xa-agent"
TMP_PATH="/tmp/xa-agent.new.$$"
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

rm -f "$BIN_PATH"
cp "$TMP_PATH" "$BIN_PATH"
chmod 755 "$BIN_PATH"
rm -f "$TMP_PATH"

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

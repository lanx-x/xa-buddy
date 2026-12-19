use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../xa-web/dist");
    println!("cargo:rerun-if-changed=../xa-web/dist/index.html");

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let agent_manifest = manifest_dir.join("../xa-agent/Cargo.toml");
    println!("cargo:rerun-if-changed={}", agent_manifest.display());

    let text = std::fs::read_to_string(&agent_manifest)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", agent_manifest.display()));
    let version = package_version(&text)
        .unwrap_or_else(|| panic!("missing [package] version in {}", agent_manifest.display()));
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        panic!("invalid xa-agent version: {version}");
    }
    println!("cargo:rustc-env=XA_AGENT_TARGET_VERSION={version}");
}

fn package_version(text: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "version" {
            let value = value.trim();
            return value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .map(ToOwned::to_owned);
        }
    }
    None
}

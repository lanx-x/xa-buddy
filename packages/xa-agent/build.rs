use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=hook/xa_aivs_hook.c");
    println!("cargo:rerun-if-changed=hook/xa_pns_hook.c");
    watch_dir(&manifest_dir.join("src"));
    watch_dir(&manifest_dir.join("../xa-agent-protocol/src"));
    println!("cargo:rustc-check-cfg=cfg(has_embedded_aivs_hook)");
    println!("cargo:rustc-check-cfg=cfg(has_embedded_pns_hook)");

    let pkg_ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let build_stamp = compute_build_stamp();
    println!("cargo:rustc-env=XA_AGENT_VERSION={pkg_ver}+{build_stamp}");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    // Cross-compile 32-bit ARM glibc 2.25 LD_PRELOAD hooks for LX06
    let hooks = [
        ("hook/xa_aivs_hook.c", "xa-aivs-hook.so", "has_embedded_aivs_hook"),
        ("hook/xa_pns_hook.c", "xa-pns-hook.so", "has_embedded_pns_hook"),
    ];

    for (src_rel, so_name, cfg_flag) in hooks {
        let src = manifest_dir.join(src_rel);
        let out_so = out_dir.join(so_name);
        let status = Command::new("zig")
            .args([
                "cc",
                "-target",
                "arm-linux-gnueabihf.2.25",
                "-shared",
                "-fPIC",
                "-Os",
                "-s",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-o",
            ])
            .arg(&out_so)
            .arg(&src)
            .status();

        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-cfg={cfg_flag}");
            }
            Ok(s) => {
                panic!("zig cc failed to build {so_name} with status: {s}");
            }
            Err(err) => {
                println!(
                    "cargo:warning=zig not found ({err}); building xa-agent without embedded {so_name}"
                );
            }
        }
    }
}

fn watch_dir(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            watch_dir(&path);
        } else {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn compute_build_stamp() -> String {
    if let Ok(out) = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
    {
        if out.status.success() {
            let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !hash.is_empty() {
                let dirty = Command::new("git")
                    .args(["status", "--porcelain"])
                    .output()
                    .ok()
                    .is_some_and(|out| {
                        out.status.success() && out.stdout.iter().any(|b| !b.is_ascii_whitespace())
                    });
                if !dirty {
                    return hash;
                }
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                return format!("{hash}-dirty.{stamp}");
            }
        }
    }
    if let Ok(out) = Command::new("date").args(["+%Y%m%d.%H%M%S"]).output() {
        if out.status.success() {
            let ts = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ts.is_empty() {
                return ts;
            }
        }
    }
    "dev".to_string()
}

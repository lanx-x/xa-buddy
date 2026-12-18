"""Build and verify the standalone assets for one xa-buddy release."""
import argparse
import hashlib
import re
import shutil
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "release-assets"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
LINUX = {"aarch64": "aarch64-unknown-linux-musl", "x86_64": "x86_64-unknown-linux-musl"}
TARGETS = {
    "server-linux": LINUX,
    "server-macos": {arch: f"{arch}-apple-darwin" for arch in LINUX},
    "agent-linux": {**LINUX, "armv7": "armv7-unknown-linux-musleabihf"},
}
RELEASE_GROUPS = ("agent-linux", "server-linux")


def assets(group):
    package, system = group.split("-")
    for arch, target in TARGETS[group].items():
        yield f"xa-{package}", target, f"xa-{package}-{system}-{arch}"


def verify(path):
    data = path.read_bytes()
    arch = path.name.rsplit("-", 1)[1]
    if "-linux-" in path.name:
        machine = {"aarch64": 183, "armv7": 40, "x86_64": 62}[arch]
        header = b"\x7fELF" + bytes([1 if arch == "armv7" else 2, 1])
        if not data.startswith(header) or int.from_bytes(data[18:20], "little") != machine:
            raise ValueError(f"Wrong Linux binary: {path}")
    else:
        cpu = {"aarch64": 0x0100000C, "x86_64": 0x01000007}[arch]
        if not data.startswith(b"\xcf\xfa\xed\xfe" + cpu.to_bytes(4, "little")):
            raise ValueError(f"Wrong macOS binary: {path}")
    if path.name.startswith("xa-agent-"):
        marker = re.escape(f"XA_AGENT_VER={VERSION}+".encode())
        if not re.search(marker + rb"[a-zA-Z0-9.-]+\x00", data):
            raise ValueError(f"Missing agent version marker: {path}")
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("group", choices=[*TARGETS, "checksums"])
    parser.add_argument("--tag", default=f"v{VERSION}")
    args = parser.parse_args()
    if args.tag != f"v{VERSION}":
        parser.error(f"Expected tag v{VERSION}")
    OUT.mkdir(parents=True, exist_ok=True)
    if args.group == "checksums":
        names = sorted(name for group in RELEASE_GROUPS for _, _, name in assets(group))
        lines = [f"{verify(OUT / name)}  {name}\n" for name in names]
        (OUT / "checksums.txt").write_text("".join(lines))
        return
    linux = args.group.endswith("-linux")
    if linux and not shutil.which("zig"):
        parser.error("Zig is required for Linux releases")
    web = ROOT / "packages/xa-web/dist"
    if args.group.startswith("server-") and (
        not (web / "index.html").is_file() or (web / "404.html").exists()
    ):
        parser.error("Build the production Web UI first (npm --prefix packages/xa-web run build)")
    for package, target, name in assets(args.group):
        subprocess.run(["rustup", "target", "add", target], cwd=ROOT, check=True)
        subprocess.run(["cargo", "zigbuild" if linux else "build", "--locked", "--release",
                        "--target", target, "-p", package], cwd=ROOT, check=True)
        shutil.copy2(ROOT / "target" / target / "release" / package, OUT / name)
        verify(OUT / name)


if __name__ == "__main__":
    main()

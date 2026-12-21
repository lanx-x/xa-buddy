"""Build, verify and publish assets and images for one xa-buddy release."""
import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "release-assets"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
AGENT_VERSION = tomllib.loads((ROOT / "packages/xa-agent/Cargo.toml").read_text())["package"]["version"]
LINUX = {"aarch64": "aarch64-unknown-linux-musl", "x86_64": "x86_64-unknown-linux-musl"}
TARGETS = {
    "server-linux": LINUX,
    "server-macos": {arch: f"{arch}-apple-darwin" for arch in LINUX},
    "agent-linux": {**LINUX, "armv7": "armv7-unknown-linux-musleabihf"},
}
RELEASE_GROUPS = ("agent-linux", "server-linux")
IMAGE_SUFFIXES = {"basic": "", "python": "-python", "voice": "-voice"}
AGENT_MACHINES = {"x86_64": (2, 62), "aarch64": (2, 183), "armv7": (1, 40)}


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
        marker = re.escape(f"XA_AGENT_VER={AGENT_VERSION}+".encode())
        if not re.search(marker + rb"[a-zA-Z0-9.-]+\x00", data):
            raise ValueError(f"Missing agent version marker: {path}")
    return hashlib.sha256(data).hexdigest()


def fail(message):
    print(message, file=sys.stderr)
    raise SystemExit(1)


def run(argv, *, check=True, capture=False, stderr=None):
    return subprocess.run(
        argv,
        check=check,
        stdout=subprocess.PIPE if capture else None,
        stderr=(subprocess.STDOUT if capture and stderr is None else stderr),
        text=capture,
    )


def verify_agent_payload(data, arch, version):
    elf_class, machine = AGENT_MACHINES[arch]
    if len(data) < 20 or data[:4] != b"\x7fELF" or data[4] != elf_class or data[5] != 1:
        fail(f"invalid ELF header for {arch}")
    if int.from_bytes(data[18:20], "little") != machine:
        fail(f"wrong ELF machine for {arch}")
    match = re.search(rb"XA_AGENT_VER=([^\x00]+)\x00", data)
    if not match:
        fail(f"missing xa-agent version marker for {arch}")
    embedded = match.group(1).decode("utf-8", errors="replace")
    if not embedded.startswith(version + "+"):
        fail(f"xa-agent version does not match {version}")
    return embedded


def release_version(tag):
    version = tag[1:] if tag.startswith("v") else tag
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?", version):
        fail(f"Unsupported release tag: {tag}")
    stable = bool(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version))
    return version, stable


def repository_slug(value):
    repository = (value or os.environ.get("GITHUB_REPOSITORY") or "").strip().lower()
    if not re.fullmatch(r"[a-z0-9_.-]+/[a-z0-9_.-]+", repository):
        fail("A repository (--repository or GITHUB_REPOSITORY) is required")
    return repository


def image_name(repository, runtime):
    if runtime not in IMAGE_SUFFIXES:
        fail(f"Unsupported runtime: {runtime}")
    return f"ghcr.io/{repository}{IMAGE_SUFFIXES[runtime]}"


def fetch_json(url, timeout=3.0):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        return json.loads(response.read().decode("utf-8"))


def fetch_bytes(url, timeout=60.0):
    with urllib.request.urlopen(url, timeout=timeout) as response:
        return response.read()


def terminate_process(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def verify_voice_image(image):
    run(
        [
            "docker", "run", "--rm", "--entrypoint", "/bin/sh", image, "-ec",
            "test -f /app/download_models.py && test -d /app/xa_voice",
        ]
    )
    run(
        [
            "docker", "run", "--rm", "--entrypoint", "python3", image, "-c",
            "import numpy, onnxruntime, pypinyin, sherpa_onnx, websockets, xa_voice.server; "
            "print('xa-voice import ok')",
        ]
    )


def verify_server_image(image, runtime, arch, candidate_tag, agent_assets):
    run(
        [
            "docker", "run", "--rm", "--entrypoint", "/bin/sh", image, "-ec",
            "test -x /app/xa-server",
        ]
    )
    if not agent_assets:
        fail("--agent-assets is required for server image smoke tests")
    assets_dir = Path(agent_assets)
    work = tempfile.mkdtemp(prefix="xa-release-smoke-")
    try:
            temp = Path(work)
            data_dir = temp / "agent-data"
            agent_cache = data_dir / "agent" / AGENT_VERSION
            agent_cache.mkdir(parents=True)
            for agent_arch in AGENT_MACHINES:
                asset_name = f"xa-agent-linux-{agent_arch}"
                source = assets_dir / asset_name
                if not source.is_file():
                    fail(f"missing agent artifact: {source}")
                target = agent_cache / asset_name
                shutil.copy2(source, target)
                (agent_cache / f"{asset_name}.sha256").write_text(
                    hashlib.sha256(target.read_bytes()).hexdigest(), encoding="utf-8"
                )

            name = f"xa-server-smoke-{candidate_tag}-{runtime}-{arch}"
            started = False
            agent_proc = None
            try:
                run(
                    [
                        "docker", "run", "-d", "--name", name,
                        "-p", "127.0.0.1:37890:37890",
                        "-v", f"{data_dir}:/app/data",
                        image,
                    ]
                )
                started = True

                health_ok = False
                for _ in range(30):
                    try:
                        body = fetch_json("http://127.0.0.1:37890/api/v1/health")
                        if body.get("status") == "ok":
                            print(json.dumps(body, ensure_ascii=False))
                            health_ok = True
                            break
                    except Exception:
                        pass
                    inspected = run(
                        ["docker", "inspect", "--format", "{{.State.Running}}", name],
                        check=False,
                        capture=True,
                    )
                    if inspected.stdout.strip() != "true":
                        fail("Container exited before the health check passed")
                    time.sleep(2)
                if not health_ok:
                    fail("Timed out waiting for /api/v1/health")

                downloaded = {}
                for agent_arch in AGENT_MACHINES:
                    data = fetch_bytes(
                        f"http://127.0.0.1:37890/api/v1/agent/binary?arch={agent_arch}"
                    )
                    embedded = verify_agent_payload(data, agent_arch, AGENT_VERSION)
                    print(f"verified xa-agent {agent_arch}: {embedded}")
                    path = temp / f"xa-agent-{agent_arch}"
                    path.write_bytes(data)
                    path.chmod(0o755)
                    downloaded[agent_arch] = path

                # The runner has no microphone or ALSA capture device. Provide
                # a synthetic `arecord` that streams 20ms of 16kHz mono S16_LE
                # silence (640 bytes) so agent activation succeeds during the
                # server image smoke test.
                smoke_bin = temp / "smoke-bin"
                smoke_bin.mkdir()
                fake_arecord = smoke_bin / "arecord"
                fake_arecord.write_text(
                    "#!/usr/bin/env python3\n"
                    "import sys, time\n"
                    "chunk = bytes(640)\n"
                    "out = sys.stdout.buffer\n"
                    "try:\n"
                    "    while True:\n"
                    "        out.write(chunk)\n"
                    "        out.flush()\n"
                    "        time.sleep(0.02)\n"
                    "except (BrokenPipeError, KeyboardInterrupt):\n"
                    "    pass\n",
                    encoding="utf-8",
                )
                fake_arecord.chmod(0o755)
                smoke_env = os.environ.copy()
                smoke_env["PATH"] = f"{smoke_bin}:{smoke_env.get('PATH', '')}"

                if arch == "amd64":
                    native_arches = ["x86_64"]
                    if runtime == "basic":
                        native_arches.append("armv7")
                elif arch == "arm64":
                    native_arches = ["aarch64"]
                else:
                    fail(f"Unsupported arch: {arch}")

                for native_arch in native_arches:
                    device_id = f"release-smoke-{candidate_tag}-{runtime}-{arch}-{native_arch}"
                    config = temp / f"xa-agent-{native_arch}-smoke.toml"
                    agent_log = temp / f"xa-agent-{native_arch}-smoke.log"
                    instruction_log = temp / f"xa-agent-{native_arch}-instructions.log"
                    config.write_text(
                        f"device_id = {json.dumps(device_id)}\n\n"
                        "[watcher]\n"
                        "enable_aivs_hook = false\n"
                        f"instruction_log_path = {json.dumps(str(instruction_log))}\n\n"
                        "[server]\n"
                        'url = "ws://127.0.0.1:37890/api/v1/agent/ws"\n'
                        "allow_insecure_ws = true\n",
                        encoding="utf-8",
                    )
                    with agent_log.open("wb") as log_file:
                        agent_proc = subprocess.Popen(
                            [str(downloaded[native_arch]), "--config", str(config)],
                            stdout=log_file,
                            stderr=subprocess.STDOUT,
                            env=smoke_env,
                        )
                    try:
                        connected = False
                        timeout = 60 if native_arch == "armv7" else 30
                        for _ in range(timeout):
                            try:
                                devices = fetch_json("http://127.0.0.1:37890/api/v1/devices", timeout=3)
                                match = next(
                                    (
                                        device for device in devices
                                        if device.get("device_id") == device_id
                                        and device.get("agent_connected") is True
                                        and str(device.get("agent_version") or "").startswith(AGENT_VERSION + "+")
                                    ),
                                    None,
                                )
                                if match is not None:
                                    print(json.dumps(match, ensure_ascii=False, separators=(",", ":")))
                                    connected = True
                                    break
                            except Exception:
                                pass
                            if agent_proc.poll() is not None:
                                print(agent_log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
                                fail(f"xa-agent ({native_arch}) exited before connecting to xa-server")
                            time.sleep(1)
                        if not connected:
                            print(agent_log.read_text(encoding="utf-8", errors="replace"), file=sys.stderr)
                            fail(f"xa-agent ({native_arch}) did not register with xa-server")
                    finally:
                        terminate_process(agent_proc)
                        agent_proc = None
            except BaseException:
                terminate_process(agent_proc)
                if started:
                    run(["docker", "logs", name], check=False)
                raise
            finally:
                if started:
                    run(["docker", "rm", "-f", name], check=False, capture=True)
    finally:
        shutil.rmtree(work, ignore_errors=True)


def verify_image(args):
    repository = repository_slug(args.repository)
    image = f"{image_name(repository, args.runtime)}:{args.candidate_tag}"
    run(["docker", "pull", image])
    inspected = run(
        ["docker", "image", "inspect", "--format", "{{.Os}}/{{.Architecture}}", image],
        capture=True,
    )
    actual = inspected.stdout.strip()
    expected = f"linux/{args.arch}"
    if actual != expected:
        fail(f"unexpected image platform {actual!r}, expected {expected!r}")
    if args.runtime == "voice":
        verify_voice_image(image)
    else:
        verify_server_image(
            image,
            args.runtime,
            args.arch,
            args.candidate_tag,
            args.agent_assets,
        )


def promote_images(args):
    repository = repository_slug(args.repository)
    version, stable = release_version(args.tag)
    for runtime in IMAGE_SUFFIXES:
        image = image_name(repository, runtime)
        run(
            [
                "docker", "buildx", "imagetools", "create",
                "-t", f"{image}:{version}",
                f"{image}:{args.candidate_tag}",
            ]
        )
        if stable:
            minor = ".".join(version.split(".")[:2])
            for tag in (minor, "latest"):
                run(
                    [
                        "docker", "buildx", "imagetools", "create",
                        "-t", f"{image}:{tag}",
                        f"{image}:{args.candidate_tag}",
                    ]
                )


def update_pages_index(repository, tag):
    releases = run(
        ["gh", "api", "--paginate", "--slurp", f"repos/{repository}/releases?per_page=100"],
        capture=True,
    )
    with tempfile.TemporaryDirectory(prefix="xa-updates-") as work:
        index_path = Path(work) / "version.json"
        subprocess.run(
            [sys.executable, str(ROOT / "scripts" / "version_index.py"), str(index_path)],
            input=releases.stdout,
            text=True,
            check=True,
        )
        if not index_path.is_file():
            fail("No stable release found while building version.json")
        content = index_path.read_text(encoding="utf-8")
    current = run(
        ["gh", "api", f"repos/{repository}/contents/version.json?ref=gh-pages"],
        check=False,
        capture=True,
    )
    if current.returncode != 0:
        fail(f"无法读取 gh-pages 分支的 version.json: {current.stdout.strip()}")
    try:
        sha = json.loads(current.stdout)["sha"]
    except (KeyError, TypeError, json.JSONDecodeError):
        fail(f"gh-pages 分支的 version.json 响应无效: {current.stdout.strip()}")
    encoded = base64.b64encode(content.encode("utf-8")).decode("ascii")
    run(
        [
            "gh", "api", "-X", "PUT",
            f"repos/{repository}/contents/version.json",
            "-f", f"message=chore(updates): publish {tag}",
            "-f", f"content={encoded}",
            "-f", f"sha={sha}",
            "-f", "branch=gh-pages",
        ],
        capture=True,
    )


def publish_release(args):
    tag = args.tag
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag):
        print(f"Skipping GitHub release for non-stable tag {tag}")
        return
    assets_dir = Path(OUT)
    checksums = assets_dir / "checksums.txt"
    binaries = sorted(assets_dir.glob("xa-*"))
    if not checksums.is_file() or not binaries:
        fail(f"release assets missing in {assets_dir}")

    viewed = run(["gh", "release", "view", tag], check=False, capture=True)
    if viewed.returncode != 0:
        run(["gh", "release", "create", tag, "--draft", "--verify-tag", "--generate-notes"])
    draft = run(
        ["gh", "release", "view", tag, "--json", "isDraft", "-q", ".isDraft"],
        capture=True,
    )
    run(
        [
            "gh", "release", "upload", tag,
            *[str(path) for path in binaries],
            str(checksums),
            "--clobber",
        ]
    )
    if draft.stdout.strip() == "true":
        run(["gh", "release", "edit", tag, "--draft=false"])
    update_pages_index(repository_slug(args.repository), tag)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "action",
        choices=[*TARGETS, "checksums", "verify-image", "promote-images", "publish-release"],
    )
    parser.add_argument("--tag", default=f"v{VERSION}")
    parser.add_argument("--candidate-tag")
    parser.add_argument("--runtime", choices=IMAGE_SUFFIXES)
    parser.add_argument("--arch", choices=("amd64", "arm64"))
    parser.add_argument("--agent-assets")
    parser.add_argument("--repository")
    args = parser.parse_args()
    if args.tag != f"v{VERSION}":
        parser.error(f"Expected tag v{VERSION}")

    if args.action == "verify-image":
        if not (args.runtime and args.arch and args.candidate_tag):
            parser.error("verify-image requires --runtime, --arch and --candidate-tag")
        verify_image(args)
        return
    if args.action == "promote-images":
        if not args.candidate_tag:
            parser.error("promote-images requires --candidate-tag")
        promote_images(args)
        return
    if args.action == "publish-release":
        publish_release(args)
        return

    OUT.mkdir(parents=True, exist_ok=True)
    if args.action == "checksums":
        names = sorted(name for group in RELEASE_GROUPS for _, _, name in assets(group))
        lines = [f"{verify(OUT / name)}  {name}\n" for name in names]
        (OUT / "checksums.txt").write_text("".join(lines))
        return
    linux = args.action.endswith("-linux")
    if linux and not shutil.which("zig"):
        parser.error("Zig is required for Linux releases")
    web = ROOT / "packages/xa-web/dist"
    if args.action.startswith("server-") and (
        not (web / "index.html").is_file() or (web / "404.html").exists()
    ):
        parser.error("Build the production Web UI first (npm --prefix packages/xa-web run build)")
    for package, target, name in assets(args.action):
        subprocess.run(["rustup", "target", "add", target], cwd=ROOT, check=True)
        subprocess.run(["cargo", "zigbuild" if linux else "build", "--locked", "--release",
                        "--target", target, "-p", package], cwd=ROOT, check=True)
        shutil.copy2(ROOT / "target" / target / "release" / package, OUT / name)
        verify(OUT / name)


if __name__ == "__main__":
    main()

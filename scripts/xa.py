#!/usr/bin/env python3
"""xa-buddy unified development, build and Docker image release script."""

from __future__ import annotations

import filecmp
import hashlib
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.request

ROOT_DIR = Path(__file__).resolve().parents[1]
WEB_DIR = ROOT_DIR / "packages/xa-web"
VOICE_DIR = ROOT_DIR / "packages/xa-voice"
DEV_APP = ROOT_DIR / "target/docker-dev"
DEMO_WEB_DIR = ROOT_DIR / "target/demo-web"


def env_or_default(name: str, default: str) -> str:
    value = os.environ.get(name)
    return value if value else default


BIND_ADDR = env_or_default("XA_DEV_BIND", "0.0.0.0:37890")
PORT = BIND_ADDR.rsplit(":", 1)[-1]
PID_FILE = Path(env_or_default("XA_DEV_PID", str(ROOT_DIR / "data/xa-server-dev.pid")))
LOG_FILE = Path(env_or_default("XA_DEV_LOG", str(ROOT_DIR / "data/xa-server-dev.log")))
RUST_LOG_VAL = env_or_default("RUST_LOG", "info,xa_server=debug")

VOICE_PORT = env_or_default("XA_VOICE_PORT", "37900")
VOICE_PID_FILE = Path(
    env_or_default("XA_VOICE_DEV_PID", str(ROOT_DIR / "data/xa-voice-dev.pid"))
)
VOICE_LOG_FILE = Path(
    env_or_default("XA_VOICE_DEV_LOG", str(ROOT_DIR / "data/xa-voice-dev.log"))
)

USAGE = """xa-buddy 统一开发、构建与镜像发布脚本

Usage: ./scripts/xa.py <command> [subcommand/options]

Commands:
  docker-dev [start|all|voice|stop|web|agent|logs|shell|runtime|voice-runtime]  Docker 增量开发
  dev <action> [options]
      start   [--build] [--release] [--with-voice] [-- <xa-server args...>]
              启动本地开发服务（默认端口 37890；--build 重建前端和服务端；--with-voice 同时启动 xa-voice）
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
      agent   交叉编译音箱端静态 xa-agent（--target aarch64-unknown-linux-musl | armv7-unknown-linux-musleabihf | x86_64-unknown-linux-musl）
      docker  本地构建 Docker 镜像（xa-buddy、xa-buddy-python 和 xa-buddy-voice）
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

  release [version] [options]
      升级版本号、提交、创建 Git 标签并推送至远端
    Arguments:
      version                目标版本（x.y.z）或 patch|minor|major（默认 patch）
    Options:
      --agent <spec>         xa-agent 版本策略：auto（默认，按上次发布标签后的变更自动判断）、
                             none、patch|minor|major 或 x.y.z
      --remote <name>        Git 远端（默认 origin）
      --no-push              仅本地修改版本、提交并打标签，不推送
      --dry-run              仅显示将要执行的变更，不修改文件

  test [all|web|rust|voice]
      运行单元测试与前端构建校验（默认 all）

  demo [--port 4173] [--host 127.0.0.1]
      构建并本地预览静态 Demo（输出到 target/demo-web，不影响生产构建）

  clean
      清理 target/ 与 packages/xa-web/dist

Environment variables:
  XA_DEV_BIND        dev xa-server 监听地址（默认 0.0.0.0:37890）
  XA_DEV_WITH_VOICE  设为 1 时 dev start 默认同时启动 xa-voice
  RUST_LOG           Tracing 日志级别（默认 info,xa_server=debug）
  GHCR_USER          GitHub 用户名/组织名（用于 ghcr.io/<user>/...）
  GHCR_TOKEN         GitHub PAT（含 write:packages 权限，设置后 push-docker 自动登录）
"""


def usage(stream=sys.stdout) -> None:
    print(USAGE, file=stream, end="")


def fail(message: str) -> None:
    print(message, file=sys.stderr)
    raise SystemExit(1)


def cmd(name: str, *args) -> list[str]:
    """Build an external command argv, handling Windows batch shims."""
    name = str(name)
    resolved = shutil.which(name) or name
    if os.name == "nt" and Path(resolved).suffix.lower() in (".cmd", ".bat"):
        return ["cmd", "/c", name, *map(str, args)]
    if os.path.sep in name or (os.altsep and os.altsep in name):
        resolved = name
    return [resolved, *map(str, args)]


def run(
    argv: list[str],
    *,
    cwd=None,
    env=None,
    check: bool = True,
    input_data: str | None = None,
    stdout=None,
    stderr=None,
) -> subprocess.CompletedProcess:
    try:
        proc = subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            input=input_data,
            stdout=stdout,
            stderr=stderr,
            text=input_data is not None,
        )
    except FileNotFoundError as exc:
        print(f"Error: command not found: {exc.filename}", file=sys.stderr)
        if check:
            raise SystemExit(127)
        return subprocess.CompletedProcess(argv, 127)
    if check and proc.returncode != 0:
        raise SystemExit(proc.returncode)
    return proc


def capture(argv: list[str], *, cwd=None, env=None, stderr=subprocess.DEVNULL):
    try:
        return subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=stderr,
            text=True,
        )
    except FileNotFoundError:
        return subprocess.CompletedProcess(argv, 127, "", "")


def exe(name: str) -> str:
    return f"{name}.exe" if os.name == "nt" else name


def is_executable(path: Path) -> bool:
    if not path.is_file():
        return False
    return os.name == "nt" or os.access(path, os.X_OK)


def human_size(size: int) -> str:
    value = float(size)
    for unit in ("B", "K", "M", "G", "T"):
        if value < 1024 or unit == "T":
            return f"{value:.0f}{unit}" if unit == "B" else f"{value:.1f}{unit}"
        value /= 1024
    return f"{value:.1f}T"


# -----------------------------------------------------------------------------
# Process & PID helpers
# -----------------------------------------------------------------------------


def is_pid_running(pid: int | None) -> bool:
    if not pid or pid <= 0:
        return False
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes

        process_query_limited_information = 0x1000
        still_active = 259
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.OpenProcess.argtypes = [
            wintypes.DWORD,
            wintypes.BOOL,
            wintypes.DWORD,
        ]
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.GetExitCodeProcess.argtypes = [
            wintypes.HANDLE,
            ctypes.POINTER(wintypes.DWORD),
        ]
        kernel32.GetExitCodeProcess.restype = wintypes.BOOL
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.restype = wintypes.BOOL
        handle = kernel32.OpenProcess(process_query_limited_information, False, pid)
        if not handle:
            return False
        code = wintypes.DWORD()
        ok = kernel32.GetExitCodeProcess(handle, ctypes.byref(code))
        kernel32.CloseHandle(handle)
        return bool(ok) and code.value == still_active
    try:
        # Reap the process if it happens to be our direct child and already exited.
        if os.waitpid(pid, os.WNOHANG)[0] == pid:
            return False
    except ChildProcessError:
        pass
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    except OSError:
        return False
    return True


def terminate_pid(pid: int, force: bool = False) -> None:
    if os.name == "nt":
        argv = ["taskkill", "/PID", str(pid), "/T"]
        if force:
            argv.append("/F")
        subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return
    try:
        os.kill(pid, signal.SIGKILL if force else signal.SIGTERM)
    except OSError:
        pass


def read_pid_file(path: Path) -> int | None:
    try:
        text = path.read_text().strip()
    except OSError:
        return None
    if not text:
        return None
    try:
        return int(text)
    except ValueError:
        return None


def write_pid_file(path: Path, pid: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"{pid}\n")


def process_comm(pid: int | str) -> str:
    if os.name == "nt":
        result = capture(["tasklist", "/FI", f"PID eq {pid}", "/FO", "CSV", "/NH"])
        for line in result.stdout.splitlines():
            match = re.match(r'"([^"]+)"', line)
            if match:
                return match.group(1)
        return ""
    ps = shutil.which("ps")
    if ps:
        result = capture([ps, "-p", str(pid), "-o", "comm="])
        return result.stdout.strip()
    try:
        return Path(f"/proc/{pid}/comm").read_text().strip()
    except OSError:
        return ""


def process_cmdline(pid: int) -> str:
    if os.name == "nt":
        return ""
    ps = shutil.which("ps")
    if ps:
        result = capture([ps, "-p", str(pid), "-o", "args="])
        return result.stdout.strip()
    try:
        parts = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
        return " ".join(p.decode(errors="replace") for p in parts if p)
    except OSError:
        return ""


def port_listener_pid(port: str) -> str | None:
    lsof = shutil.which("lsof")
    if lsof:
        result = capture([lsof, "-nP", f"-iTCP:{port}", "-sTCP:LISTEN", "-t"])
        lines = result.stdout.split()
        return lines[0] if lines else None
    ss = shutil.which("ss")
    if ss:
        result = capture([ss, "-ltnpH", f"sport = :{port}"])
        match = re.search(r"pid=(\d+)", result.stdout)
        return match.group(1) if match else None
    if os.name == "nt":
        result = capture(["netstat", "-ano"])
        for line in result.stdout.splitlines():
            parts = line.split()
            if (
                len(parts) >= 5
                and parts[0].upper() == "TCP"
                and parts[3].upper() == "LISTENING"
                and parts[1].rsplit(":", 1)[-1] == str(port)
            ):
                return parts[-1]
    return None


def stop_pid_cleanly(name: str, pid_file: Path, port: str, match_proc: str) -> None:
    pid = read_pid_file(pid_file)

    if pid and is_pid_running(pid) and match_proc not in process_comm(pid):
        print(f"Ignoring stale {name} PID file.", file=sys.stderr)
        pid = None
    if not pid or not is_pid_running(pid):
        pid_file.unlink(missing_ok=True)
        existing = port_listener_pid(port)
        if existing:
            comm = process_comm(existing)
            if match_proc in comm:
                print(
                    f"No PID file, found {name} (PID {existing}) on port {port}; stopping it..."
                )
                pid = int(existing)
            else:
                print(
                    f"{name} is not running (port {port} is held by {comm} PID {existing})."
                )
                return
        else:
            print(f"{name} is not running.")
            return

    print(f"Stopping {name} (PID {pid})...")
    terminate_pid(pid)

    for _ in range(50):
        if not is_pid_running(pid):
            pid_file.unlink(missing_ok=True)
            print(f"{name} stopped.")
            return
        time.sleep(0.1)

    print(f"{name} still running after 5s, sending SIGKILL to PID {pid}...")
    terminate_pid(pid, force=True)
    pid_file.unlink(missing_ok=True)
    print(f"{name} stopped (forced).")


def spawn_background(
    argv: list[str], log_path: Path, *, cwd=None, env=None
) -> subprocess.Popen:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with open(log_path, "ab") as log:
        kwargs = dict(
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            cwd=cwd,
            env=env,
            close_fds=True,
        )
        if os.name == "nt":
            kwargs["creationflags"] = (
                subprocess.CREATE_NEW_PROCESS_GROUP | subprocess.DETACHED_PROCESS
            )
        else:
            kwargs["start_new_session"] = True
        try:
            return subprocess.Popen(argv, **kwargs)
        except FileNotFoundError as exc:
            print(f"Error: command not found: {exc.filename}", file=sys.stderr)
            raise SystemExit(127)


def write_log_header(log_path: Path, message: str) -> None:
    log_path.parent.mkdir(parents=True, exist_ok=True)
    timestamp = time.strftime("%Y-%m-%d %H:%M:%S")
    with open(log_path, "a", encoding="utf-8") as log:
        log.write(f"\n===== {timestamp} {message} =====\n")


def write_stdout_bytes(data: bytes) -> None:
    if data:
        sys.stdout.write(data.decode("utf-8", errors="replace"))
        sys.stdout.flush()


def read_tail(path: Path, lines: int) -> bytes:
    if lines <= 0:
        return b""
    try:
        with open(path, "rb") as file:
            file.seek(0, os.SEEK_END)
            size = file.tell()
            if size == 0:
                return b""
            block = 65536
            pos = size
            chunks = []
            newlines = 0
            while pos > 0 and newlines <= lines:
                step = min(block, pos)
                pos -= step
                file.seek(pos)
                chunk = file.read(step)
                chunks.append(chunk)
                newlines += chunk.count(b"\n")
            data = b"".join(reversed(chunks))
        return b"".join(data.splitlines(keepends=True)[-lines:])
    except OSError:
        return b""


# -----------------------------------------------------------------------------
# Build functions
# -----------------------------------------------------------------------------


def do_build_web() -> None:
    print("==> Building web frontend (packages/xa-web/dist)...")
    if not (WEB_DIR / "node_modules").is_dir():
        run(cmd("npm", "--prefix", WEB_DIR, "ci"))
    run(cmd("npm", "--prefix", WEB_DIR, "run", "build"))


def do_build_demo() -> None:
    print(f"==> Building static Demo ({DEMO_WEB_DIR})...")
    if not (WEB_DIR / "node_modules").is_dir():
        run(cmd("npm", "--prefix", WEB_DIR, "ci"))
    shutil.rmtree(DEMO_WEB_DIR, ignore_errors=True)
    env = os.environ.copy()
    env["VITE_BASE_PATH"] = "/"
    env["VITE_BUILD_OUT_DIR"] = str(DEMO_WEB_DIR)
    run(cmd("npm", "--prefix", WEB_DIR, "run", "build:demo"), env=env)


def cmd_demo(args: list[str]) -> int:
    args = list(args)
    host = env_or_default("XA_DEMO_HOST", "127.0.0.1")
    port = env_or_default("XA_DEMO_PORT", "4173")
    while args:
        option = args.pop(0)
        if option == "--port":
            if not args:
                fail("missing --port value")
            port = args.pop(0)
        elif option == "--host":
            if not args:
                fail("missing --host value")
            host = args.pop(0)
        elif option in ("-h", "--help"):
            usage()
            return 0
        else:
            fail(f"Unknown demo option: {option}")
    try:
        port_num = int(port)
    except ValueError:
        fail(f"Invalid port: {port}")
    if not 1 <= port_num <= 65535:
        fail(f"Port out of range: {port}")

    do_build_demo()
    env = os.environ.copy()
    env["VITE_BASE_PATH"] = "/"
    print(f"==> Previewing Demo at http://{host}:{port_num}/ (Ctrl+C to stop)")
    try:
        run(
            cmd(
                "npm",
                "--prefix",
                WEB_DIR,
                "run",
                "preview",
                "--",
                "--host",
                host,
                "--port",
                str(port_num),
                "--strictPort",
                "--outDir",
                str(DEMO_WEB_DIR),
            ),
            env=env,
        )
    except KeyboardInterrupt:
        print("\n==> Demo preview stopped.")
        return 0
    return 0


def do_build_rust(profile: str = "debug") -> None:
    do_build_web()
    print(f"==> Building Rust workspace ({profile})...")
    argv = cmd("cargo", "build")
    if profile == "release":
        argv.append("--release")
    argv.append("--workspace")
    run(argv)


def voice_venv_python() -> Path | None:
    candidate = (
        VOICE_DIR / ".venv" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
    )
    return candidate if candidate.is_file() else None


def python_minor_version(py_prefix: list[str]) -> int | None:
    result = capture(
        [*py_prefix, "-c", "import sys; print(sys.version_info.minor)"]
    )
    if result.returncode != 0:
        return None
    try:
        return int(result.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        return None


def resolve_voice_python() -> list[str] | None:
    override = os.environ.get("XA_VOICE_PYTHON")
    if override:
        resolved = shutil.which(override)
        if resolved:
            return [resolved]
    for candidate in ("python3.11", "python3.12", "python3.13", "python3.10"):
        resolved = shutil.which(candidate)
        if resolved:
            return [resolved]
    if os.name == "nt":
        py = shutil.which("py")
        if py:
            for version in ("3.11", "3.12", "3.13", "3.10"):
                prefix = [py, f"-{version}"]
                if python_minor_version(prefix) is not None:
                    return prefix
    python3 = shutil.which("python3")
    if not python3 and os.name == "nt":
        python3 = shutil.which("python")
    if python3:
        minor = python_minor_version([python3])
        if minor is not None and 10 <= minor <= 13:
            return [python3]
    return None


def do_build_voice(skip_models: bool = False) -> None:
    venv_dir = VOICE_DIR / ".venv"
    venv_py = voice_venv_python()

    # Recreate .venv if it was created with an unsupported Python version (e.g. 3.14+/3.15)
    if venv_py:
        vminor = python_minor_version([str(venv_py)])
        if vminor is None or vminor < 10 or vminor > 13:
            shown = 99 if vminor is None else vminor
            print(
                f"==> Removing incompatible xa-voice .venv (Python 3.{shown}; "
                "onnxruntime requires 3.10-3.13)..."
            )
            shutil.rmtree(venv_dir, ignore_errors=True)
            venv_py = None

    if not venv_py:
        py = resolve_voice_python()
        if py:
            print(f"==> Creating xa-voice .venv with {' '.join(py)}...")
            run([*py, "-m", "venv", str(venv_dir)])
        elif shutil.which("uv"):
            print("==> Creating xa-voice .venv with uv (Python 3.11)...")
            run(cmd("uv", "venv", "--python", "3.11", venv_dir))
        else:
            print(
                "Error: xa-voice requires Python 3.10-3.13 "
                "(onnxruntime has no wheels for Python 3.14+).",
                file=sys.stderr,
            )
            print(
                "Install Python 3.11 (or uv) or set XA_VOICE_PYTHON=/path/to/python3.11.",
                file=sys.stderr,
            )
            raise SystemExit(1)
        venv_py = voice_venv_python()
        if not venv_py:
            fail("Error: failed to create xa-voice .venv Python interpreter.")

    print("==> Installing xa-voice dependencies...")
    if shutil.which("uv"):
        run(
            cmd(
                "uv",
                "pip",
                "install",
                "--python",
                str(venv_py),
                "-q",
                "-r",
                VOICE_DIR / "requirements.txt",
            )
        )
    else:
        run(
            cmd(
                venv_py,
                "-m",
                "pip",
                "install",
                "-q",
                "-r",
                VOICE_DIR / "requirements.txt",
            )
        )
    run(
        cmd(
            venv_py,
            "-m",
            "compileall",
            "-q",
            VOICE_DIR / "xa_voice",
            VOICE_DIR / "tests",
        )
    )
    if not skip_models:
        print("==> Ensuring xa-voice models are downloaded...")
        run(cmd(venv_py, "download_models.py"), cwd=VOICE_DIR)
    else:
        print("==> Skipping xa-voice model download (--skip-models).")


def do_build_agent(target: str = "aarch64-unknown-linux-musl") -> None:
    supported = (
        "aarch64-unknown-linux-musl",
        "armv7-unknown-linux-musleabihf",
        "x86_64-unknown-linux-musl",
    )
    if target not in supported:
        print(f"Unsupported xa-agent target: {target}", file=sys.stderr)
        print(
            "Supported: aarch64-unknown-linux-musl, armv7-unknown-linux-musleabihf, x86_64-unknown-linux-musl",
            file=sys.stderr,
        )
        raise SystemExit(1)

    if not shutil.which("cargo-zigbuild"):
        print("Error: cargo-zigbuild not found. Install with:", file=sys.stderr)
        print(
            f"  cargo install cargo-zigbuild && rustup target add {target}",
            file=sys.stderr,
        )
        raise SystemExit(1)

    print(f"==> Cross-compiling xa-agent ({target})...")
    run(
        cmd("rustup", "target", "add", target),
        stdout=subprocess.DEVNULL,
    )
    run(
        cmd(
            "cargo",
            "zigbuild",
            "--locked",
            "--release",
            "--package",
            "xa-agent",
            "--target",
            target,
        )
    )
    binary = ROOT_DIR / "target" / target / "release" / "xa-agent"
    print(f"Built: {binary}")
    try:
        print(f"{human_size(binary.stat().st_size)}  {binary}")
    except OSError:
        pass
    if shutil.which("file"):
        run(cmd("file", binary))


SERVER_IMAGES = {
    "basic": "xa-buddy",
    "python": "xa-buddy-python",
}


def do_build_docker(
    owner: str = "local", tag: str = "latest", only: str = "all"
) -> None:
    owner = owner.lower()
    if not shutil.which("docker"):
        fail("Error: docker not found in PATH.")

    if only in ("all", "server"):
        for runtime, image_name in SERVER_IMAGES.items():
            image = f"ghcr.io/{owner}/{image_name}:{tag}"
            print(f"==> Building Docker image: {image}")
            run(
                cmd(
                    "docker",
                    "build",
                    "--build-arg",
                    f"XA_RUNTIME={runtime}",
                    "-t",
                    image,
                    "-f",
                    ROOT_DIR / "Dockerfile",
                    ROOT_DIR,
                )
            )
    if only in ("all", "voice"):
        image = f"ghcr.io/{owner}/xa-buddy-voice:{tag}"
        print(f"==> Building Docker image: {image}")
        run(
            cmd(
                "docker",
                "build",
                "-t",
                image,
                "-f",
                VOICE_DIR / "Dockerfile",
                VOICE_DIR,
            )
        )


def cmd_build(args: list[str]) -> int:
    args = list(args)
    target = "all"
    if args and not args[0].startswith("--"):
        target = args.pop(0)

    profile = "debug"
    skip_models = False
    agent_target = "aarch64-unknown-linux-musl"
    owner = env_or_default("GHCR_USER", "local")
    tag = "latest"
    only = "all"

    def take_value(option: str) -> str:
        if not args:
            fail(f"missing {option} value")
        return args.pop(0)

    while args:
        option = args.pop(0)
        if option == "--release":
            profile = "release"
        elif option == "--skip-models":
            skip_models = True
        elif option == "--target":
            agent_target = take_value(option)
        elif option == "--owner":
            owner = take_value(option)
        elif option == "--tag":
            tag = take_value(option)
        elif option == "--only":
            only = take_value(option)
        elif option in ("-h", "--help"):
            usage()
            return 0
        else:
            fail(f"Unknown build option: {option}")

    if target == "web":
        do_build_web()
    elif target == "rust":
        do_build_rust(profile)
    elif target == "voice":
        do_build_voice(skip_models)
    elif target == "agent":
        do_build_agent(agent_target)
    elif target == "docker":
        do_build_docker(owner, tag, only)
    elif target == "all":
        do_build_rust(profile)
        do_build_voice(skip_models)
        if shutil.which("cargo-zigbuild") and shutil.which("zig"):
            do_build_agent(agent_target)
        else:
            print("==> Skipping xa-agent cross-compile (cargo-zigbuild/zig not installed).")
        if shutil.which("docker") and capture(cmd("docker", "info")).returncode == 0:
            do_build_docker(owner, tag, only)
        else:
            print("==> Skipping Docker image build (docker daemon not available).")
    else:
        fail(
            f"Unknown build target: {target} "
            "(expected: all|web|rust|voice|agent|docker)"
        )
    return 0


# -----------------------------------------------------------------------------
# Docker multi-arch push to GHCR
# -----------------------------------------------------------------------------


def cmd_push_docker(args: list[str]) -> int:
    args = list(args)
    owner = os.environ.get("GHCR_USER", "")
    tag = ""
    platforms = "linux/amd64,linux/arm64"
    only = "all"
    push_latest = True

    def take_value(option: str) -> str:
        if not args:
            fail(f"missing {option} value")
        return args.pop(0)

    while args:
        option = args.pop(0)
        if option == "--owner":
            owner = take_value(option)
        elif option == "--tag":
            tag = take_value(option)
        elif option == "--platform":
            platforms = take_value(option)
        elif option == "--only":
            only = take_value(option)
        elif option == "--no-latest":
            push_latest = False
        elif option in ("-h", "--help"):
            usage()
            return 0
        else:
            fail(f"Unknown push-docker option: {option}")

    if not owner:
        remote = capture(cmd("git", "remote", "get-url", "origin"))
        match = re.search(r"github\.com[:/]([^/]+)/", remote.stdout)
        if match:
            owner = match.group(1)
    if not owner:
        fail("Error: please specify --owner <github_user> or set GHCR_USER.")
    owner = owner.lower()

    if not tag and not push_latest:
        fail("Error: --no-latest requires --tag <version>.")

    if not shutil.which("docker"):
        fail("Error: docker not found in PATH.")

    token = os.environ.get("GHCR_TOKEN")
    if token:
        print(f"==> Logging into ghcr.io as {owner}...")
        run(
            cmd("docker", "login", "ghcr.io", "-u", owner, "--password-stdin"),
            input_data=token,
        )

    builder_name = "xa-builder"
    if capture(cmd("docker", "buildx", "inspect", builder_name)).returncode != 0:
        print(f"==> Creating docker buildx builder '{builder_name}'...")
        run(cmd("docker", "buildx", "create", "--name", builder_name, "--use", "--bootstrap"))
    else:
        run(cmd("docker", "buildx", "use", builder_name), stdout=subprocess.DEVNULL)

    def push_one(image_name: str, context_dir: Path, dockerfile: Path, *extra: str) -> None:
        tag_args: list[str] = []
        if push_latest:
            tag_args += ["-t", f"ghcr.io/{owner}/{image_name}:latest"]
        if tag:
            tag_args += ["-t", f"ghcr.io/{owner}/{image_name}:{tag}"]
        print(f"==> Building & pushing ghcr.io/{owner}/{image_name} ({platforms})...")
        run(
            cmd(
                "docker",
                "buildx",
                "build",
                "--platform",
                platforms,
                "-f",
                dockerfile,
                *extra,
                *tag_args,
                "--push",
                context_dir,
            )
        )

    if only in ("all", "server"):
        for runtime, image_name in SERVER_IMAGES.items():
            push_one(
                image_name,
                ROOT_DIR,
                ROOT_DIR / "Dockerfile",
                "--build-arg",
                f"XA_RUNTIME={runtime}",
            )
    if only in ("all", "voice"):
        push_one("xa-buddy-voice", VOICE_DIR, VOICE_DIR / "Dockerfile")
    print("==> Docker images pushed successfully.")
    return 0


# -----------------------------------------------------------------------------
# Dev server management (xa-server + optional xa-voice)
# -----------------------------------------------------------------------------


def start_dev_voice() -> None:
    pid = read_pid_file(VOICE_PID_FILE)
    if pid and is_pid_running(pid):
        print(f"xa-voice dev is already running (PID {pid}, port {VOICE_PORT}).")
        return
    VOICE_PID_FILE.unlink(missing_ok=True)

    venv_py = voice_venv_python()
    py_prefix = [str(venv_py)] if venv_py else [sys.executable]

    print(f"Starting xa-voice dev on port {VOICE_PORT}...")
    write_log_header(VOICE_LOG_FILE, f"starting xa-voice on port {VOICE_PORT}")

    env = os.environ.copy()
    env["XA_VOICE_PORT"] = VOICE_PORT
    proc = spawn_background(
        [*py_prefix, "-m", "xa_voice.server"],
        VOICE_LOG_FILE,
        cwd=VOICE_DIR,
        env=env,
    )
    write_pid_file(VOICE_PID_FILE, proc.pid)

    time.sleep(0.5)
    if proc.poll() is None and is_pid_running(proc.pid):
        print(
            f"Started xa-voice PID={proc.pid} "
            f"(ws://127.0.0.1:{VOICE_PORT}/ws, Log: {VOICE_LOG_FILE})"
        )
    else:
        VOICE_PID_FILE.unlink(missing_ok=True)
        print(
            f"Warning: xa-voice exited immediately. Check {VOICE_LOG_FILE}",
            file=sys.stderr,
        )


def dev_start(args: list[str]) -> int:
    args = list(args)
    profile = "debug"
    do_build = False
    with_voice = env_or_default("XA_DEV_WITH_VOICE", "0") == "1"
    extra_args: list[str] = []

    while args:
        option = args.pop(0)
        if option == "--release":
            profile = "release"
        elif option == "--build":
            do_build = True
        elif option == "--with-voice":
            with_voice = True
        elif option == "--":
            extra_args.extend(args)
            break
        else:
            extra_args.append(option)

    if with_voice:
        start_dev_voice()

    pid = read_pid_file(PID_FILE)
    if pid and is_pid_running(pid):
        print(f"xa-server dev is already running (PID {pid}, bind {BIND_ADDR}).")
        print(f"Log: {LOG_FILE}")
        return 0
    PID_FILE.unlink(missing_ok=True)

    existing = port_listener_pid(PORT)
    if existing:
        comm = process_comm(existing)
        print(
            f"Error: port {PORT} is already in use by {comm} (PID {existing}).",
            file=sys.stderr,
        )
        print(
            "Stop it first (or run: ./scripts/xa.py dev restart).",
            file=sys.stderr,
        )
        return 1

    binary = ROOT_DIR / "target" / profile / exe("xa-server")
    if do_build or not is_executable(binary):
        do_build_web()
        build = cmd("cargo", "build", "--locked", "-p", "xa-server")
        if profile == "release":
            build.append("--release")
        run(build)

    write_log_header(
        LOG_FILE, f"starting xa-server ({profile}) on {BIND_ADDR}"
    )

    env = os.environ.copy()
    env["RUST_LOG"] = RUST_LOG_VAL
    env["XA_DEV_AGENT_DIR"] = str(DEV_APP / "agents")
    proc = spawn_background(
        [str(binary), "--bind", BIND_ADDR, *extra_args],
        LOG_FILE,
        env=env,
    )
    write_pid_file(PID_FILE, proc.pid)

    for _ in range(20):
        if proc.poll() is not None:
            PID_FILE.unlink(missing_ok=True)
            print("xa-server exited immediately. Last 30 log lines:", file=sys.stderr)
            tail = read_tail(LOG_FILE, 30)
            if tail:
                print(tail.decode(errors="replace"), file=sys.stderr, end="")
            return 1
        if port_listener_pid(PORT):
            break
        time.sleep(0.1)

    print(f"Started xa-server ({profile}) PID={proc.pid}")
    print(f"  URL : http://127.0.0.1:{PORT}")
    print(f"  Log : {LOG_FILE}")
    print("  Tail: ./scripts/xa.py dev logs")
    return 0


def dev_stop() -> int:
    stop_pid_cleanly("xa-server", PID_FILE, PORT, "xa-server")
    if VOICE_PID_FILE.is_file():
        stop_pid_cleanly("xa-voice", VOICE_PID_FILE, VOICE_PORT, "python")
    return 0


def dev_status() -> int:
    pid = read_pid_file(PID_FILE)
    if pid and is_pid_running(pid):
        print(f"xa-server: RUNNING  PID={pid}  Bind={BIND_ADDR}")
        print(f"  Cmd : {process_cmdline(pid)}")
        print(f"  Log : {LOG_FILE}")
    else:
        existing = port_listener_pid(PORT)
        if existing:
            comm = process_comm(existing)
            print(
                f"xa-server: UNMANAGED  port {PORT} held by {comm or 'unknown'} "
                f"(PID {existing})"
            )
        else:
            print("xa-server: STOPPED")
        print(f"  Log : {LOG_FILE}")

    vpid = read_pid_file(VOICE_PID_FILE)
    if vpid and is_pid_running(vpid):
        print(f"xa-voice : RUNNING  PID={vpid}  Port={VOICE_PORT}")
        print(f"  Log : {VOICE_LOG_FILE}")
    else:
        print("xa-voice : STOPPED")
    return 0


def dev_logs(args: list[str]) -> int:
    args = list(args)
    target = "server"
    if args and args[0] in ("server", "voice"):
        target = args.pop(0)
    log_file = VOICE_LOG_FILE if target == "voice" else LOG_FILE

    lines = 80
    follow = True
    while args:
        option = args.pop(0)
        if option == "-n":
            if args:
                try:
                    lines = int(args.pop(0))
                except ValueError:
                    fail("Error: invalid line count for -n.")
            else:
                lines = 80
        elif option in ("--once", "--no-follow"):
            follow = False

    log_file.parent.mkdir(parents=True, exist_ok=True)
    log_file.touch(exist_ok=True)

    if not follow:
        write_stdout_bytes(read_tail(log_file, lines))
        return 0

    with open(log_file, "rb") as file:
        file.seek(0, os.SEEK_END)
        size = file.tell()
        if lines > 0 and size > 0:
            block = 65536
            pos = size
            chunks = []
            newlines = 0
            while pos > 0 and newlines <= lines:
                step = min(block, pos)
                pos -= step
                file.seek(pos)
                chunk = file.read(step)
                chunks.append(chunk)
                newlines += chunk.count(b"\n")
            data = b"".join(reversed(chunks))
            write_stdout_bytes(b"".join(data.splitlines(keepends=True)[-lines:]))
        file.seek(size)
        while True:
            line = file.readline()
            if line:
                write_stdout_bytes(line)
            else:
                time.sleep(0.2)


def cmd_dev(args: list[str]) -> int:
    args = list(args)
    action = args.pop(0) if args else "start"
    if action == "start":
        return dev_start(args)
    if action == "stop":
        return dev_stop()
    if action == "restart":
        dev_stop()
        return dev_start(args)
    if action == "status":
        return dev_status()
    if action == "logs":
        return dev_logs(args)
    if action in ("-h", "--help"):
        usage()
        return 0
    fail(f"Unknown dev action: {action} (expected: start|stop|restart|status|logs)")
    return 1


# -----------------------------------------------------------------------------
# Docker incremental development
# -----------------------------------------------------------------------------


def dev_compose(*args, check: bool = True) -> subprocess.CompletedProcess:
    return run(
        cmd(
            "docker",
            "compose",
            "-p",
            "xa-buddy-dev",
            "-f",
            ROOT_DIR / "docker-compose.dev.yml",
            *args,
        ),
        check=check,
    )


def docker_image_exists(image: str) -> bool:
    return capture(cmd("docker", "image", "inspect", image)).returncode == 0


def path_newer(path: Path, reference_mtime: float) -> bool:
    try:
        if path.stat().st_mtime > reference_mtime:
            return True
    except OSError:
        return False
    if path.is_dir():
        for child in path.rglob("*"):
            try:
                if child.stat().st_mtime > reference_mtime:
                    return True
            except OSError:
                pass
    return False


def publish_dev_binary(src: Path, name: str) -> None:
    src = Path(src)
    dest = DEV_APP / name
    dest.parent.mkdir(parents=True, exist_ok=True)

    needs_update = dest.is_symlink() or not dest.is_file()
    if not needs_update:
        if src.stat().st_mtime > dest.stat().st_mtime:
            needs_update = True
        else:
            try:
                needs_update = not filecmp.cmp(src, dest, shallow=False)
            except OSError:
                needs_update = True

    if needs_update:
        temp = dest.with_name(dest.name + ".new")
        shutil.copyfile(src, temp)
        os.chmod(temp, 0o755)
        os.replace(temp, dest)


def publish_dev_agent(target: str) -> None:
    arch = target.split("-", 1)[0]
    publish_dev_binary(
        ROOT_DIR / "target" / target / "release" / "xa-agent",
        f"agents/xa-agent-linux-{arch}",
    )


def prepare_dev_app() -> bool:
    web_sources = [
        WEB_DIR / "src",
        WEB_DIR / "public",
        WEB_DIR / "scripts",
        *WEB_DIR.glob("*.json"),
        WEB_DIR / "vite.config.ts",
        WEB_DIR / "index.html",
        ROOT_DIR / "docs/SKILL_DEV_GUIDE.md",
    ]

    info = capture(cmd("docker", "info", "--format", "{{.Architecture}}"))
    architecture = info.stdout.strip() if info.returncode == 0 else ""
    if architecture in ("arm64", "aarch64"):
        arch = "arm64"
        target = "aarch64-unknown-linux-musl"
    elif architecture in ("amd64", "x86_64"):
        arch = "amd64"
        target = "x86_64-unknown-linux-musl"
    else:
        print(
            "Docker needs a running arm64 or amd64 Linux engine.",
            file=sys.stderr,
        )
        return False

    index = WEB_DIR / "dist" / "index.html"
    needs_web = not index.exists() or (WEB_DIR / "dist" / "404.html").exists()
    if not needs_web:
        reference_mtime = index.stat().st_mtime
        needs_web = any(
            path_newer(path, reference_mtime) for path in web_sources
        )
    if needs_web:
        do_build_web()

    listing = capture(cmd("rustup", "target", "list", "--installed"))
    if target not in listing.stdout.split():
        run(cmd("rustup", "target", "add", target))
    env = os.environ.copy()
    env["CARGO_PROFILE_DEV_DEBUG"] = "0"
    run(
        cmd(
            "cargo",
            "zigbuild",
            "--locked",
            "--target",
            target,
            "-p",
            "xa-server",
        ),
        env=env,
    )

    (DEV_APP / "data").mkdir(parents=True, exist_ok=True)
    (DEV_APP / "web").mkdir(parents=True, exist_ok=True)
    (ROOT_DIR / "data").mkdir(parents=True, exist_ok=True)
    publish_dev_binary(
        ROOT_DIR / "target" / target / "debug" / "xa-server", "xa-server"
    )

    staging = Path(tempfile.mkdtemp(prefix=".presets.", dir=DEV_APP))
    try:
        presets = run(
            [
                sys.executable,
                str(ROOT_DIR / "scripts/presets.py"),
                "--arch",
                arch,
                "--output",
                str(staging / "skills"),
            ],
            check=False,
        )
        if presets.returncode != 0:
            shutil.rmtree(staging, ignore_errors=True)
            return False
        skills_dir = DEV_APP / "skills"
        if skills_dir.exists() or skills_dir.is_symlink():
            shutil.move(str(skills_dir), str(staging / "old"))
        shutil.move(str(staging / "skills"), str(skills_dir))
    except BaseException:
        shutil.rmtree(staging, ignore_errors=True)
        raise
    shutil.rmtree(staging, ignore_errors=True)

    return True


def _voice_runtime_fingerprint() -> str:
    h = hashlib.sha256()
    for fname in ("Dockerfile", "requirements.txt", "catalog.json"):
        p = VOICE_DIR / fname
        if p.is_file():
            h.update(fname.encode("utf-8"))
            h.update(p.read_bytes())
    return h.hexdigest()


def prepare_dev_voice(*, rebuild: bool = False) -> None:
    (VOICE_DIR / "models").mkdir(parents=True, exist_ok=True)
    stamp = ROOT_DIR / "data" / ".voice-runtime.sha256"
    fp = _voice_runtime_fingerprint()
    stale = (not stamp.is_file()) or (stamp.read_text(encoding="utf-8").strip() != fp)
    if rebuild or stale or not docker_image_exists("xa-buddy-voice:dev-runtime"):
        dev_compose("--profile", "all", "build", "xa-voice")
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.write_text(fp + "\n", encoding="utf-8")


def http_ready(url: str) -> bool:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=1) as response:
            return response.status < 400
    except Exception:
        return False


def start_dev_container(mode: str | None = None) -> int:
    pid = read_pid_file(PID_FILE)
    if pid and is_pid_running(pid):
        print(
            "Native dev server is running. Run make dev-native-stop first.",
            file=sys.stderr,
        )
        return 1
    result = capture(
        cmd(
            "docker",
            "ps",
            "-q",
            "--filter",
            "publish=37890",
            "--filter",
            "name=^/xa-server$",
        )
    )
    if result.stdout.strip():
        print(
            "xa-server already publishes 37890. Stop it before sharing ./data.",
            file=sys.stderr,
        )
        return 1

    if not prepare_dev_app():
        return 1
    if not docker_image_exists("xa-buddy:dev-runtime"):
        dev_compose("build", "xa-server")

    services = ["xa-server"]
    if mode == "all":
        prepare_dev_voice()
        services.append("xa-voice")

    dev_compose(
        "--profile",
        "all",
        "up",
        "-d",
        "--no-build",
        "--force-recreate",
        *services,
    )

    for _ in range(50):
        if http_ready("http://127.0.0.1:37890/"):
            print("http://127.0.0.1:37890 (make dev-logs to follow logs)")
            return 0
        time.sleep(0.2)
    print("Web UI did not become ready. Check make dev-logs.", file=sys.stderr)
    return 1


def cmd_docker_dev(args: list[str]) -> int:
    args = list(args)
    action = args.pop(0) if args else "start"
    if action == "start":
        return start_dev_container()
    if action == "all":
        return start_dev_container("all")
    if action == "voice":
        prepare_dev_voice()
        dev_compose(
            "--profile",
            "all",
            "up",
            "-d",
            "--no-build",
            "--force-recreate",
            "xa-voice",
        )
        return 0
    if action == "stop":
        dev_compose("--profile", "all", "stop")
        return 0
    if action == "web":
        do_build_web()
        return 0
    if action == "agent":
        target = env_or_default("XA_AGENT_TARGET", "aarch64-unknown-linux-musl")
        do_build_agent(target)
        publish_dev_agent(target)
        return 0
    if action == "logs":
        dev_compose("--profile", "all", "logs", "-f", "--tail=80")
        return 0
    if action == "shell":
        dev_compose("exec", "xa-server", "sh")
        return 0
    if action == "voice-runtime":
        prepare_dev_voice(rebuild=True)
        return 0
    if action == "runtime":
        dev_compose("build", "xa-server")
        return 0
    fail(f"Unknown docker-dev action: {action}")
    return 1


# -----------------------------------------------------------------------------
# Test & Clean
# -----------------------------------------------------------------------------


def voice_pytest_command() -> list[str] | None:
    venv_py = voice_venv_python()
    if venv_py:
        probe = capture(cmd(venv_py, "-m", "pytest", "--version"))
        if probe.returncode == 0:
            return cmd(venv_py, "-m", "pytest", "-q")
    pytest = shutil.which("pytest")
    if pytest:
        return [pytest, "-q"]
    return None


def cmd_test(args: list[str]) -> int:
    target = args[0] if args else "all"
    if target == "web":
        do_build_web()
    elif target == "rust":
        run(cmd("cargo", "test", "--workspace"))
    elif target == "voice":
        pytest_cmd = voice_pytest_command()
        if not pytest_cmd:
            fail("Error: pytest not found.")
        result = run(pytest_cmd, cwd=VOICE_DIR, check=False)
        if result.returncode != 0:
            return result.returncode
    elif target == "all":
        do_build_web()
        run(cmd("cargo", "test", "--workspace"))
        pytest_cmd = voice_pytest_command()
        if not pytest_cmd:
            print("==> Skipping xa-voice pytest (pytest not installed).")
        else:
            result = run(pytest_cmd, cwd=VOICE_DIR, check=False)
            if result.returncode != 0:
                return result.returncode
    else:
        fail(f"Unknown test target: {target} (expected: all|web|rust|voice)")
    return 0


def cmd_clean() -> int:
    run(cmd("cargo", "clean"))
    shutil.rmtree(WEB_DIR / "dist", ignore_errors=True)
    print("Cleaned target/ and packages/xa-web/dist.")
    return 0


# -----------------------------------------------------------------------------
# Release (bump version, commit, tag, push)
# -----------------------------------------------------------------------------


SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
RELEASE_FILES = (
    "Cargo.toml",
    "Cargo.lock",
    "packages/xa-web/package.json",
    "packages/xa-web/package-lock.json",
)
AGENT_CARGO_FILE = "packages/xa-agent/Cargo.toml"
AGENT_CARGO_PATH = ROOT_DIR / AGENT_CARGO_FILE
AGENT_TRACKED_PATHS = (
    "Cargo.toml",
    "Cargo.lock",
    "packages/xa-agent",
    "packages/xa-agent-protocol",
    "packages/xa-speaker-types",
)


def parse_semver(version: str) -> tuple[int, int, int]:
    match = SEMVER_RE.fullmatch(version)
    if not match:
        fail(f"Error: invalid version: {version} (expected X.Y.Z)")
    return int(match.group(1)), int(match.group(2)), int(match.group(3))


def read_current_version() -> str:
    text = (ROOT_DIR / "Cargo.toml").read_text(encoding="utf-8")
    section = re.search(
        r"^\[workspace\.package\]\s*$(.*?)(?=^\[|\Z)",
        text,
        re.M | re.S,
    )
    match = (
        re.search(r'^version\s*=\s*"([^"]+)"', section.group(1), re.M)
        if section
        else None
    )
    if not match:
        fail("Error: [workspace.package] version not found in Cargo.toml.")
    return match.group(1)


def next_release_version(current: str, spec: str | None) -> str:
    major, minor, patch = parse_semver(current)
    if not spec or spec == "patch":
        return f"{major}.{minor}.{patch + 1}"
    if spec == "minor":
        return f"{major}.{minor + 1}.0"
    if spec == "major":
        return f"{major + 1}.0.0"
    new = parse_semver(spec)
    if new <= (major, minor, patch):
        fail(
            f"Error: new version {spec} must be greater than current version {current}."
        )
    return spec


def workspace_package_names() -> list[str]:
    workspace = tomllib.loads((ROOT_DIR / "Cargo.toml").read_text(encoding="utf-8"))
    names: list[str] = []
    for member in workspace.get("workspace", {}).get("members", []):
        manifest = ROOT_DIR / member
        if manifest.is_dir():
            manifest = manifest / "Cargo.toml"
        info = tomllib.loads(manifest.read_text(encoding="utf-8"))
        package = info.get("package", {})
        name = package.get("name")
        version = package.get("version")
        if name and isinstance(version, dict) and version.get("workspace") is True:
            names.append(name)
    return names


def read_agent_version() -> str:
    info = tomllib.loads(AGENT_CARGO_PATH.read_text(encoding="utf-8"))
    version = info.get("package", {}).get("version")
    if not isinstance(version, str):
        fail(f"Error: [package] version not found as a string in {AGENT_CARGO_FILE}.")
    return version


def previous_release_tag() -> str | None:
    tags = capture(cmd("git", "tag", "--merged", "HEAD", "--list", "v*", "--sort=-version:refname"))
    if tags.returncode != 0:
        return None
    for line in tags.stdout.splitlines():
        tag = line.strip()
        if re.fullmatch(r"v\d+\.\d+\.\d+", tag):
            return tag
    return None


def read_agent_version_at(tag: str) -> str | None:
    shown = capture(cmd("git", "show", f"{tag}:{AGENT_CARGO_FILE}"))
    if shown.returncode != 0:
        return None
    try:
        info = tomllib.loads(shown.stdout)
    except tomllib.TOMLDecodeError:
        return None
    version = info.get("package", {}).get("version")
    return version if isinstance(version, str) else None


def agent_changes_since(tag: str) -> list[str]:
    diff = capture(cmd("git", "diff", "--name-only", tag, "--", *AGENT_TRACKED_PATHS))
    if diff.returncode != 0:
        fail(f"Error: failed to inspect xa-agent changes since {tag}.")
    return [line.strip() for line in diff.stdout.splitlines() if line.strip()]


def resolve_agent_version(agent_current: str, agent_spec: str | None) -> tuple[str, str, bool]:
    if agent_spec == "none":
        return agent_current, "已通过 --agent none 跳过", False
    if agent_spec not in (None, "auto"):
        return (
            next_release_version(agent_current, agent_spec),
            f"手动指定 --agent {agent_spec}",
            True,
        )
    previous = previous_release_tag()
    if previous is None:
        return agent_current, "未找到可比较的历史发布标签，保持当前版本", False
    changed = agent_changes_since(previous)
    if not changed:
        return agent_current, f"自 {previous} 以来未修改助手相关文件", False
    previous_version = read_agent_version_at(previous)
    if previous_version is not None and previous_version != agent_current:
        return (
            agent_current,
            f"自 {previous} 以来助手相关文件有变更，但版本已从 {previous_version} 升级到 {agent_current}",
            False,
        )
    new_version = next_release_version(agent_current, "patch")
    sample = ", ".join(changed[:3]) + (" 等" if len(changed) > 3 else "")
    return (
        new_version,
        f"自 {previous} 以来助手相关文件有变更（{sample}），{agent_current} -> {new_version}",
        True,
    )


def bump_cargo_toml(new_version: str) -> None:
    path = ROOT_DIR / "Cargo.toml"
    lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
    in_section = False
    updated = False
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("["):
            in_section = stripped.startswith("[workspace.package]")
            continue
        if in_section and re.match(r'^version\s*=\s*"', line):
            lines[index] = re.sub(
                r'("[^"]*")', f'"{new_version}"', line, count=1
            )
            updated = True
            break
    if not updated:
        fail("Error: failed to update workspace version in Cargo.toml.")
    path.write_text("".join(lines), encoding="utf-8")


def bump_cargo_lock_package(text: str, name: str, new_version: str) -> tuple[str, bool]:
    pattern = re.compile(
        r'(\[\[package\]\]\nname = "'
        + re.escape(name)
        + r'"\nversion = ")[^"]+(")'
    )
    return pattern.subn(
        lambda match: match.group(1) + new_version + match.group(2),
        text,
    )


def bump_cargo_lock(new_version: str) -> None:
    path = ROOT_DIR / "Cargo.lock"
    text = path.read_text(encoding="utf-8")
    updated = False
    for name in workspace_package_names():
        text, count = bump_cargo_lock_package(text, name, new_version)
        updated = updated or count > 0
    if not updated:
        fail("Error: failed to update workspace packages in Cargo.lock.")
    path.write_text(text, encoding="utf-8")


def bump_agent_cargo_toml(new_version: str) -> None:
    lines = AGENT_CARGO_PATH.read_text(encoding="utf-8").splitlines(keepends=True)
    in_section = False
    updated = False
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("["):
            in_section = stripped == "[package]"
            continue
        if in_section and re.match(r'^version\s*=\s*"', line):
            lines[index] = re.sub(
                r'("[^"]*")', f'"{new_version}"', line, count=1
            )
            updated = True
            break
    if not updated:
        fail(f"Error: failed to update version in {AGENT_CARGO_FILE}.")
    AGENT_CARGO_PATH.write_text("".join(lines), encoding="utf-8")


def bump_agent_cargo_lock(new_version: str) -> None:
    path = ROOT_DIR / "Cargo.lock"
    text = path.read_text(encoding="utf-8")
    text, count = bump_cargo_lock_package(text, "xa-agent", new_version)
    if count != 1:
        fail("Error: failed to update xa-agent version in Cargo.lock.")
    path.write_text(text, encoding="utf-8")


def bump_package_json(new_version: str) -> None:
    path = ROOT_DIR / "packages/xa-web/package.json"
    text, count = re.subn(
        r'^(  "version"\s*:\s*")[^"]+(")',
        lambda match: match.group(1) + new_version + match.group(2),
        path.read_text(encoding="utf-8"),
        count=1,
        flags=re.M,
    )
    if count != 1:
        fail("Error: failed to update version in packages/xa-web/package.json.")
    path.write_text(text, encoding="utf-8")


def bump_package_lock(new_version: str) -> None:
    path = ROOT_DIR / "packages/xa-web/package-lock.json"
    text = path.read_text(encoding="utf-8")
    text, top = re.subn(
        r'^(  "version"\s*:\s*")[^"]+(")',
        lambda match: match.group(1) + new_version + match.group(2),
        text,
        count=1,
        flags=re.M,
    )
    text, root = re.subn(
        r'("packages"\s*:\s*\{\s*"":\s*\{\s*"name"\s*:\s*"[^"]+",\s*"version"\s*:\s*")[^"]+(")',
        lambda match: match.group(1) + new_version + match.group(2),
        text,
        count=1,
    )
    if top != 1 or root != 1:
        fail(
            "Error: failed to update version in packages/xa-web/package-lock.json."
        )
    path.write_text(text, encoding="utf-8")


def cmd_release(args: list[str]) -> int:
    args = list(args)
    spec: str | None = None
    agent_spec: str | None = None
    remote = "origin"
    push = True
    dry_run = False

    def take_value(option: str) -> str:
        if not args:
            fail(f"missing {option} value")
        return args.pop(0)

    while args:
        option = args.pop(0)
        if option == "--remote":
            remote = take_value(option)
        elif option == "--agent":
            agent_spec = take_value(option)
        elif option == "--no-push":
            push = False
        elif option == "--dry-run":
            dry_run = True
        elif option in ("-h", "--help"):
            usage()
            return 0
        elif option.startswith("-"):
            fail(f"Unknown release option: {option}")
        elif spec is None:
            spec = option
        else:
            fail(f"Unexpected release argument: {option}")

    status = capture(cmd("git", "status", "--porcelain"))
    if status.returncode != 0:
        fail("Error: not a git repository.")
    if status.stdout.strip():
        fail(
            "Error: working tree has uncommitted changes; "
            "commit or stash them before releasing."
        )

    current = read_current_version()
    new_version = next_release_version(current, spec)
    agent_current = read_agent_version()
    new_agent_version, agent_reason, bump_agent = resolve_agent_version(
        agent_current, agent_spec
    )
    tag = f"v{new_version}"

    if capture(cmd("git", "rev-parse", "-q", "--verify", f"refs/tags/{tag}")).returncode == 0:
        fail(f"Error: tag {tag} already exists.")

    branch = capture(cmd("git", "symbolic-ref", "--short", "-q", "HEAD")).stdout.strip()
    if push and not branch:
        fail("Error: cannot push from a detached HEAD; check out a branch first.")

    release_files = list(RELEASE_FILES)
    if bump_agent:
        release_files.append(AGENT_CARGO_FILE)

    if dry_run:
        print(f"==> Dry run: {current} -> {new_version} (tag {tag})")
        for rel in RELEASE_FILES:
            print(f"  update {rel}")
        if bump_agent:
            print(f"==> xa-agent: {agent_current} -> {new_agent_version} ({agent_reason})")
            print(f"  update {AGENT_CARGO_FILE}")
        else:
            print(f"==> xa-agent remains {agent_current} ({agent_reason})")
        print(f"  git add {' '.join(release_files)}")
        print(f"  git commit -m \"chore: release {tag}\"")
        print(f"  git tag {tag}")
        if push:
            print(f"  git push {remote} {branch}")
            print(f"  git push {remote} {tag}")
        else:
            print("  (push skipped: --no-push)")
        return 0

    print(f"==> Bumping version {current} -> {new_version}...")
    bump_cargo_toml(new_version)
    bump_cargo_lock(new_version)
    bump_package_json(new_version)
    bump_package_lock(new_version)
    if bump_agent:
        print(
            f"==> Bumping xa-agent version {agent_current} -> {new_agent_version} "
            f"({agent_reason})..."
        )
        bump_agent_cargo_toml(new_agent_version)
        bump_agent_cargo_lock(new_agent_version)

    run(cmd("git", "add", "--", *release_files))
    run(cmd("git", "commit", "-m", f"chore: release {tag}"))
    run(cmd("git", "tag", tag))

    if push:
        run(cmd("git", "push", remote, branch))
        run(cmd("git", "push", remote, tag))
        print(f"==> Released {tag} and pushed to {remote} ({branch}).")
    else:
        print(f"==> Created tag {tag} locally (not pushed).")
    return 0


# -----------------------------------------------------------------------------
# Entrypoint
# -----------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    os.chdir(ROOT_DIR)
    for path in (PID_FILE, LOG_FILE, VOICE_PID_FILE, VOICE_LOG_FILE):
        path.parent.mkdir(parents=True, exist_ok=True)

    args = list(sys.argv[1:] if argv is None else argv)
    subcmd = args.pop(0) if args else ""

    try:
        if subcmd == "docker-dev":
            return cmd_docker_dev(args)
        if subcmd == "dev":
            return cmd_dev(args)
        if subcmd == "build":
            return cmd_build(args)
        if subcmd in ("push-docker", "publish"):
            return cmd_push_docker(args)
        if subcmd == "release":
            return cmd_release(args)
        if subcmd == "test":
            return cmd_test(args)
        if subcmd == "demo":
            return cmd_demo(args)
        if subcmd == "clean":
            return cmd_clean()
        if subcmd in ("-h", "--help", ""):
            usage()
            return 0
        print(f"Unknown command: {subcmd}", file=sys.stderr)
        usage(sys.stderr)
        return 1
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    sys.exit(main())

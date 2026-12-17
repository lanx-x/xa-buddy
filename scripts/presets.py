"""Stage trusted skill release ZIPs for the Docker image and local Docker development."""
import argparse
import hashlib
import io
from pathlib import Path, PurePosixPath
import re
import tomllib
from urllib.request import urlopen
from zipfile import ZipFile

ARCHES = ("amd64", "arm64")


def validate(skills):
    seen = set()
    if not isinstance(skills, list):
        raise ValueError("skills must be an array")
    for skill in skills:
        name = skill["id"]
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", name) or name in seen:
            raise ValueError(f"invalid or duplicate skill: {name}")
        seen.add(name)
        if not isinstance(skill["version"], str) or not skill["version"].strip():
            raise ValueError(f"missing version for {name}")
        for arch in ARCHES:
            asset = skill[arch]
            if not asset["url"].startswith("https://") or not re.fullmatch(
                r"[0-9a-f]{64}", asset["sha256"]
            ):
                raise ValueError(f"invalid URL or SHA-256 for {name}/{arch}")


def unpack(skill, arch, data, output):
    name = skill["id"]
    if hashlib.sha256(data).hexdigest() != skill[arch]["sha256"]:
        raise ValueError(f"checksum mismatch for {name}/{arch}")
    dest = output / name
    with ZipFile(io.BytesIO(data)) as archive:
        manifest = tomllib.loads(archive.read("skill.toml").decode())
        if any(manifest[k] != skill[k] for k in ("id", "version")):
            raise ValueError(f"unexpected manifest for {name}")
        entry = PurePosixPath(manifest["entrypoint"])
        for path in [entry, *map(PurePosixPath, archive.namelist())]:
            if path.is_absolute() or ".." in path.parts:
                raise ValueError(f"unsafe path in {name}: {path}")
        archive.extractall(dest)
    binary = dest / entry
    if not binary.is_file():
        raise ValueError(f"missing entrypoint for {name}")
    binary.chmod(0o755)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=ARCHES)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    config = Path(__file__).resolve().parents[1] / "deploy/presets.toml"
    skills = tomllib.loads(config.read_text())["skills"]
    validate(skills)
    if args.check:
        return
    if not args.arch or not args.output:
        parser.error("--arch and --output are required for staging")
    args.output.mkdir(parents=True)
    for skill in skills:
        with urlopen(skill[args.arch]["url"], timeout=60) as response:
            unpack(skill, args.arch, response.read(), args.output)


if __name__ == "__main__":
    main()

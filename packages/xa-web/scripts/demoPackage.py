"""Read a released skill ZIP without unpacking or executing its runtime."""
import base64
import io
import json
from pathlib import PurePosixPath
import sys
import tomllib
from zipfile import ZipFile

with ZipFile(io.BytesIO(sys.stdin.buffer.read())) as archive:
    manifest = tomllib.loads(archive.read("skill.toml").decode())
    files = {}
    ui = manifest.get("ui_dir")
    if ui:
        prefix = PurePosixPath(ui)
        if prefix.is_absolute() or not prefix.parts or ".." in prefix.parts:
            raise ValueError("Invalid skill UI directory")
        for entry in archive.infolist():
            path = PurePosixPath(entry.filename)
            if entry.is_dir() or not path.is_relative_to(prefix):
                continue
            if path.is_absolute() or ".." in path.parts:
                raise ValueError("Invalid skill UI path")
            relative = str(path.relative_to(prefix))
            files[relative] = base64.b64encode(archive.read(entry)).decode()
        if "index.html" not in files:
            raise ValueError("Missing skill UI index.html")
    print(json.dumps({"manifest": manifest, "files": files}))

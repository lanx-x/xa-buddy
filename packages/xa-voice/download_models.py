#!/usr/bin/env python3
"""Explicit CLI model installer for xa-voice (replaces legacy startup auto-downloader).

Usage:
  # Docker build stage (oss flavor prebundles ONLY Chinese KWS into /opt/xa-voice/builtin)
  python3 download_models.py --builtin-only --flavor oss --builtin-dir /opt/xa-voice/builtin

  # Install specific catalog model(s) into managed /models directory
  python3 download_models.py --model vad-silero --model asr-sensevoice-small --models-dir /models
"""

from __future__ import annotations

import argparse
import asyncio
import os
import shutil
import sys
import tempfile
from pathlib import Path

from xa_voice.catalog import ModelCatalog
from xa_voice.model_manager import (
    ModelManager,
    _default_download_file,
    _extract_archive_to_dir,
    _sha256_file,
    _validate_model_dir_structure,
)


def install_builtin_models(builtin_dir: Path, flavor: str) -> None:
    if flavor.strip().lower() != "oss":
        print(f"==> build flavor={flavor}: skipping builtin model prebundling")
        builtin_dir.mkdir(parents=True, exist_ok=True)
        return

    catalog = ModelCatalog.load_file()
    targets = [m for m in catalog.models.values() if m.delivery == "builtin_oss_only"]
    if not targets:
        print("==> no builtin_oss_only models declared in catalog.json")
        return

    for model in targets:
        final_dir = builtin_dir / model.kind / model.id / model.version
        if final_dir.is_dir() and any(final_dir.iterdir()):
            print(f"  [skip] builtin {model.id}@{model.version} already present at {final_dir}")
            continue
        print(f"==> prebundling builtin {model.id}@{model.version} -> {final_dir}")
        with tempfile.TemporaryDirectory(prefix="xa_voice_builtin_") as tmp_str:
            tmp_dir = Path(tmp_str)
            out_dir = tmp_dir / "payload"
            if model.archive_type == "single_file":
                out_dir.mkdir(parents=True, exist_ok=True)
                target = out_dir / (model.target_filename or Path(model.source_url).name)
                _default_download_file(model.source_url, target)
                if model.sha256 and _sha256_file(target).lower() != model.sha256.lower():
                    raise RuntimeError(f"SHA-256 mismatch for {model.id}")
            else:
                arc = tmp_dir / f"archive.{model.archive_type}"
                _default_download_file(model.source_url, arc)
                if model.sha256 and _sha256_file(arc).lower() != model.sha256.lower():
                    raise RuntimeError(f"SHA-256 mismatch for {model.id}")
                _extract_archive_to_dir(
                    arc, out_dir, archive_type=model.archive_type, keep_files=model.keep_files
                )
            _validate_model_dir_structure(model, out_dir)
            final_dir.parent.mkdir(parents=True, exist_ok=True)
            if final_dir.exists():
                shutil.rmtree(final_dir)
            shutil.move(str(out_dir), str(final_dir))
    print("==> builtin models ready")


async def install_managed_models(models_dir: Path, builtin_dir: Path, model_ids: list[str]) -> None:
    mgr = ModelManager(models_root=models_dir, builtin_root=builtin_dir)
    for mid in model_ids:
        print(f"==> installing managed model {mid} into {models_dir}")
        info = await mgr.install_model(mid)
        print(
            f"  [ok] {mid}@{info['active_version']} ({info['actual_disk_bytes'] / (1024 * 1024):.2f} MiB)"
        )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="xa-voice explicit model installer")
    parser.add_argument(
        "--builtin-only",
        action="store_true",
        help="Install only image-builtin model(s) according to --flavor",
    )
    parser.add_argument(
        "--flavor",
        default=os.getenv("XA_VOICE_BUILD_FLAVOR", "oss"),
        choices=["oss", "commercial"],
        help="Build flavor: oss prebundles Chinese KWS; commercial prebundles none",
    )
    parser.add_argument(
        "--builtin-dir",
        type=Path,
        default=Path(os.getenv("XA_VOICE_BUILTIN_DIR", "/opt/xa-voice/builtin")),
    )
    parser.add_argument(
        "--models-dir",
        type=Path,
        default=Path(os.getenv("XA_VOICE_MODELS_DIR", "./models")),
    )
    parser.add_argument(
        "--model",
        dest="models",
        action="append",
        default=[],
        help="Install specific catalog model ID into managed models directory",
    )
    args = parser.parse_args(argv)

    if args.builtin_only:
        install_builtin_models(args.builtin_dir, args.flavor)
        return 0

    if not args.models:
        parser.print_help()
        print("\nNote: xa-voice no longer auto-downloads all models at startup.")
        print("Pass --builtin-only or --model <id> (e.g. --model vad-silero) to install explicitly.")
        return 0

    asyncio.run(install_managed_models(args.models_dir, args.builtin_dir, args.models))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

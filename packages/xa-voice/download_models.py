#!/usr/bin/env python3
"""Downloads pre-trained Sherpa-ONNX models (KWS + Silero VAD + SenseVoice-Small int8)."""

from __future__ import annotations

import os
import shutil
import tarfile
import urllib.request
from pathlib import Path

MODELS_ROOT = Path(os.getenv("XA_VOICE_MODELS_DIR", "./models"))

KWS_URL = (
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models/"
    "sherpa-onnx-kws-zipformer-wenetspeech-3.3M-2024-01-01.tar.bz2"
)
VAD_URL = (
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx"
)
ASR_URL = (
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/"
    "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17.tar.bz2"
)
ASR_HOTWORDS_URL = (
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/"
    "icefall-asr-zipformer-wenetspeech-20230615.tar.bz2"
)
OWW_BASE_URL = "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1"
OWW_FILES = [
    ("melspectrogram.onnx", f"{OWW_BASE_URL}/melspectrogram.onnx"),
    ("embedding_model.onnx", f"{OWW_BASE_URL}/embedding_model.onnx"),
    ("hey_jarvis_v0.1.onnx", f"{OWW_BASE_URL}/hey_jarvis_v0.1.onnx"),
    ("alexa_v0.1.onnx", f"{OWW_BASE_URL}/alexa_v0.1.onnx"),
]


def download_file(url: str, dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.is_file():
        print(f"  [skip] {dest} already exists")
        return
    print(f"  [downloading] {url}")
    tmp = dest.with_suffix(dest.suffix + ".tmp")
    urllib.request.urlretrieve(url, tmp)
    tmp.replace(dest)


def extract_tar_bz2(archive: Path, target_dir: Path) -> None:
    target_dir.mkdir(parents=True, exist_ok=True)
    print(f"  [extracting] {archive.name} -> {target_dir}")
    with tarfile.open(archive, "r:bz2") as tar:
        members = tar.getmembers()
        for m in members:
            if not m.isfile():
                continue
            out_path = target_dir / Path(m.name).name
            with tar.extractfile(m) as src, open(out_path, "wb") as dst:
                assert src is not None
                shutil.copyfileobj(src, dst)


def main() -> None:
    print(f"==> Preparing xa-voice models in {MODELS_ROOT.resolve()}")
    cache = MODELS_ROOT / ".cache"
    cache.mkdir(parents=True, exist_ok=True)

    # 1. Silero VAD (~2 MB)
    download_file(VAD_URL, MODELS_ROOT / "vad" / "silero_vad.onnx")

    # 2. Zipformer WenetSpeech KWS (~5 MB)
    if not (MODELS_ROOT / "kws" / "tokens.txt").is_file():
        kws_tar = cache / "kws.tar.bz2"
        download_file(KWS_URL, kws_tar)
        extract_tar_bz2(kws_tar, MODELS_ROOT / "kws")
    else:
        print("  [skip] KWS models already present")

    # 3. SenseVoice-Small ASR
    if not (MODELS_ROOT / "asr" / "tokens.txt").is_file():
        asr_tar = cache / "asr.tar.bz2"
        download_file(ASR_URL, asr_tar)
        extract_tar_bz2(asr_tar, MODELS_ROOT / "asr")
    else:
        print("  [skip] SenseVoice ASR models already present")

    # 3b. Zipformer-zh WenetSpeech Transducer (supports dynamic Skill hotword biasing)
    if not (MODELS_ROOT / "asr_hotwords" / "tokens.txt").is_file():
        hw_tar = cache / "asr_hotwords.tar.bz2"
        download_file(ASR_HOTWORDS_URL, hw_tar)
        extract_tar_bz2(hw_tar, MODELS_ROOT / "asr_hotwords")
    else:
        print("  [skip] Zipformer-zh hotwords ASR models already present")

    # 4. openWakeWord ONNX frontend + built-in pre-trained wake words (~3 MB total)
    oww_dir = MODELS_ROOT / "oww"
    for fname, url in OWW_FILES:
        download_file(url, oww_dir / fname)

    print("==> All xa-voice models ready!")


if __name__ == "__main__":
    main()

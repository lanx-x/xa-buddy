"""Lightweight, lazy-loading model & voice-resource manager for xa-voice.

Manages:
- Read-only builtin models (`/opt/xa-voice/builtin/<kind>/<model_id>/<version>/`)
- Persistent managed volume (`/models/{manifest.json,config.json,managed,custom,.staging}`)
- Decoupled discovery sources (builtin + managed index; extensible to future local_scan)
- Shared per-model load locks, active reference counting, manual & same-category-switch unload
- Atomic staged install/update/offline-archive import, rollback, restore-builtin, OWW uploads
- Custom text wake words and ASR hotwords (user + skill-synced read-only)

ZERO heavy ML libraries (`sherpa_onnx`, `onnxruntime`, `numpy`) are imported at startup.
"""

from __future__ import annotations

import asyncio
import contextlib
import fnmatch
import hashlib
import io
import json
import logging
import os
import re
import resource
import shutil
import sys
import tarfile
import time
import urllib.request
import uuid
import zipfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, AsyncIterator, Callable, Protocol, Sequence

from .catalog import CatalogModel, ModelCatalog, RUNTIME_VERSION, is_runtime_compatible
from .runtime import (
    AsrRuntime,
    KwsRuntime,
    OwwRuntime,
    TextWakeEntry,
    TtsRuntime,
    VadRuntime,
    make_text_wake_id,
    trim_process_memory,
)

logger = logging.getLogger("xa_voice.model_manager")

MAX_OWW_UPLOAD_BYTES = 20 * 1024 * 1024  # 20 MiB
MAX_ARCHIVE_UPLOAD_BYTES = 1500 * 1024 * 1024  # 1.5 GiB
_SAFE_SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")


class ModelManagerError(Exception):
    def __init__(self, message: str, *, code: str = "model_error", status: int = 400) -> None:
        super().__init__(message)
        self.message = message
        self.code = code
        self.status = status


class ModelBusyError(ModelManagerError):
    def __init__(self, model_id: str, occupants: list[str]) -> None:
        super().__init__(
            f"模型 {model_id} 正在被使用，无法卸载或删除：{', '.join(occupants)}",
            code="model_busy",
            status=409,
        )
        self.occupants = occupants


class ModelNotInstalledError(ModelManagerError):
    def __init__(self, model_id: str) -> None:
        super().__init__(
            f"模型 {model_id} 尚未安装",
            code="model_not_installed",
            status=404,
        )


def current_rss_mb() -> float:
    """Returns actual resident set size (MB) on Linux (/proc/self/status) or macOS."""
    proc_status = Path("/proc/self/status")
    if proc_status.is_file():
        try:
            for line in proc_status.read_text(encoding="utf-8").splitlines():
                if line.startswith("VmRSS:"):
                    kb = int(line.split()[1])
                    return round(kb / 1024.0, 1)
        except Exception:
            pass
    usage = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    if sys.platform == "darwin":
        return round(usage / (1024.0 * 1024.0), 1)
    return round(usage / 1024.0, 1)


def _atomic_write_json(path: Path, data: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".{uuid.uuid4().hex}.tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, path)


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def _dir_size_bytes(path: Path) -> int:
    total = 0
    if not path.exists():
        return 0
    for p in path.rglob("*"):
        if p.is_file():
            total += p.stat().st_size
    return total


def _matches_keep_files(rel_name: str, keep_files: Sequence[str]) -> bool:
    if not keep_files:
        return True
    norm = rel_name.replace("\\", "/").lstrip("./")
    base = Path(norm).name
    for pat in keep_files:
        if fnmatch.fnmatch(norm, pat) or fnmatch.fnmatch(base, pat):
            return True
    return False


def _extract_archive_to_dir(
    archive_path: Path,
    dest_dir: Path,
    *,
    archive_type: str,
    keep_files: Sequence[str],
) -> None:
    """Safely extracts tar.bz2 / zip into `dest_dir`, stripping top-level folder and applying `keep_files`."""
    dest_dir.mkdir(parents=True, exist_ok=True)

    def _safe_rel(raw_name: str) -> Path | None:
        parts = [p for p in Path(raw_name).parts if p not in ("", ".", "/")]
        if not parts or any(p == ".." for p in parts):
            return None
        # Strip single top-level directory common in sherpa-onnx release tarballs
        if len(parts) > 1:
            parts = parts[1:]
        rel = Path(*parts)
        return rel

    if archive_type in ("tar.bz2", "tar.gz", "tar"):
        mode = "r:bz2" if archive_type == "tar.bz2" else ("r:gz" if archive_type == "tar.gz" else "r:*")
        with tarfile.open(archive_path, mode) as tar:
            for member in tar.getmembers():
                if not member.isfile():
                    continue
                rel = _safe_rel(member.name)
                if rel is None or not _matches_keep_files(rel.as_posix(), keep_files):
                    continue
                out_path = (dest_dir / rel).resolve()
                if not str(out_path).startswith(str(dest_dir.resolve())):
                    continue
                out_path.parent.mkdir(parents=True, exist_ok=True)
                src = tar.extractfile(member)
                if src is None:
                    continue
                with src, out_path.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
    elif archive_type == "zip":
        with zipfile.ZipFile(archive_path, "r") as zf:
            for info in zf.infolist():
                if info.is_dir():
                    continue
                rel = _safe_rel(info.filename)
                if rel is None or not _matches_keep_files(rel.as_posix(), keep_files):
                    continue
                out_path = (dest_dir / rel).resolve()
                if not str(out_path).startswith(str(dest_dir.resolve())):
                    continue
                out_path.parent.mkdir(parents=True, exist_ok=True)
                with zf.open(info, "r") as src, out_path.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
    else:
        raise ModelManagerError(f"不支持的压缩包格式: {archive_type}", code="invalid_archive")


def _validate_model_dir_structure(model: CatalogModel, target_dir: Path) -> None:
    """Validates that required inference files exist after extraction/install."""
    if not target_dir.is_dir():
        raise ModelManagerError(f"模型目录不存在: {target_dir}", code="invalid_model_package")
    files = {p.name for p in target_dir.rglob("*") if p.is_file()}
    if model.kind == "kws":
        if model.id == "oww-base":
            required = {"melspectrogram.onnx", "embedding_model.onnx"}
            if not required.issubset(files):
                raise ModelManagerError("openWakeWord 特征模型缺少 melspectrogram.onnx 或 embedding_model.onnx", code="invalid_model_package")
        else:
            if "tokens.txt" not in files or not any(f.startswith("encoder") and f.endswith(".onnx") for f in files):
                raise ModelManagerError("KWS 模型缺少 tokens.txt 或 encoder onnx 文件", code="invalid_model_package")
    elif model.kind == "vad":
        if "silero_vad.onnx" not in files:
            raise ModelManagerError("VAD 模型缺少 silero_vad.onnx", code="invalid_model_package")
    elif model.kind == "asr":
        if "tokens.txt" not in files or not any(f.endswith(".onnx") for f in files):
            raise ModelManagerError("ASR 模型缺少 tokens.txt 或 onnx 权重文件", code="invalid_model_package")
    elif model.kind == "tts":
        if "tokens.txt" not in files or not any(f.endswith(".onnx") for f in files):
            raise ModelManagerError("TTS 模型缺少 tokens.txt 或 onnx 权重文件", code="invalid_model_package")


def _sanitize_oww_slug(filename: str) -> str:
    stem = Path(filename).stem.strip().lower()
    for suffix in ("_v0.1", "_v0.2", "_v1.0", "_v1"):
        if stem.endswith(suffix):
            stem = stem[: -len(suffix)]
            break
    slug = re.sub(r"[^a-z0-9_-]+", "_", stem).strip("_")
    if not slug or not _SAFE_SLUG_RE.match(slug):
        raise ModelManagerError(
            "专词模型文件名不合法，仅允许字母、数字、下划线或连字符",
            code="invalid_model_name",
        )
    return slug


def _validate_onnx_bytes(data: bytes) -> None:
    """Lightweight ONNX binary sanity check without importing onnxruntime."""
    if not data:
        raise ModelManagerError("上传文件为空", code="invalid_onnx")
    if len(data) > MAX_OWW_UPLOAD_BYTES:
        raise ModelManagerError(
            f"专词模型体积超过限制（最大 {MAX_OWW_UPLOAD_BYTES // (1024 * 1024)} MiB）",
            code="file_too_large",
            status=413,
        )
    # Reject obvious text/HTML/JSON/ZIP disguised as .onnx
    head = data[:32]
    if head.startswith((b"{", b"[", b"<", b"PK\x03\x04", b"BZh", b"\x1f\x8b")):
        raise ModelManagerError("文件内容不是有效的 ONNX 模型", code="invalid_onnx")


_OWW_EXCLUDED_ASSETS = frozenset(
    {"melspectrogram.onnx", "embedding_model.onnx", "silero_vad.onnx"}
)
_OWW_RELEASE_API_URL = (
    "https://api.github.com/repos/dscripka/openWakeWord/releases/tags/v0.5.1"
)
BUILTIN_ONLINE_OWW_MODELS: tuple[dict[str, Any], ...] = (
    {
        "slug": "hey_jarvis",
        "name": "Hey Jarvis",
        "filename": "hey_jarvis_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/hey_jarvis_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
    {
        "slug": "alexa",
        "name": "Alexa",
        "filename": "alexa_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/alexa_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
    {
        "slug": "hey_mycroft",
        "name": "Hey Mycroft",
        "filename": "hey_mycroft_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/hey_mycroft_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
    {
        "slug": "hey_rhasspy",
        "name": "Hey Rhasspy",
        "filename": "hey_rhasspy_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/hey_rhasspy_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
    {
        "slug": "timer",
        "name": "Timer",
        "filename": "timer_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/timer_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
    {
        "slug": "weather",
        "name": "Weather",
        "filename": "weather_v0.1.onnx",
        "download_url": "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/weather_v0.1.onnx",
        "size_bytes": 203667,
        "license": "CC BY-NC-SA 4.0（仅非商用个人）",
    },
)


def _format_oww_display_name(slug: str) -> str:
    return " ".join(part.capitalize() for part in slug.replace("-", "_").split("_") if part) or slug


def _fetch_online_oww_catalog() -> tuple[str, list[dict[str, Any]]]:
    url = os.environ.get("XA_VOICE_OWW_CATALOG_URL", _OWW_RELEASE_API_URL).strip() or _OWW_RELEASE_API_URL
    req = urllib.request.Request(
        url,
        headers={
            "Accept": "application/vnd.github+json",
            "User-Agent": "xa-voice/0.3",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=8) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
        assets = payload.get("assets") if isinstance(payload, dict) else None
        if not isinstance(assets, list):
            raise ValueError("unexpected GitHub release payload")
        items: list[dict[str, Any]] = []
        seen: set[str] = set()
        for asset in assets:
            if not isinstance(asset, dict):
                continue
            fname = str(asset.get("name") or "").strip()
            dl_url = str(asset.get("browser_download_url") or "").strip()
            if not fname.lower().endswith(".onnx") or fname.lower() in _OWW_EXCLUDED_ASSETS or not dl_url:
                continue
            try:
                slug = _sanitize_oww_slug(fname)
            except ModelManagerError:
                continue
            if slug in seen:
                continue
            seen.add(slug)
            items.append(
                {
                    "slug": slug,
                    "name": _format_oww_display_name(slug),
                    "filename": fname,
                    "download_url": dl_url,
                    "size_bytes": int(asset.get("size") or 0),
                    "license": "CC BY-NC-SA 4.0（仅非商用个人）",
                }
            )
        if items:
            items.sort(key=lambda x: x["slug"])
            return "github", items
    except Exception as exc:
        logger.warning("failed to fetch online openWakeWord release list (%s); using builtin fallback", exc)
    return "builtin_fallback", [dict(x) for x in BUILTIN_ONLINE_OWW_MODELS]


def _download_small_bytes(url: str, max_bytes: int) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "xa-voice/0.3"})
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            chunks: list[bytes] = []
            total = 0
            while True:
                buf = resp.read(65536)
                if not buf:
                    break
                total += len(buf)
                if total > max_bytes:
                    raise ModelManagerError(
                        f"专词模型体积超过限制（最大 {max_bytes // (1024 * 1024)} MiB）",
                        code="file_too_large",
                        status=413,
                    )
                chunks.append(buf)
            return b"".join(chunks)
    except ModelManagerError:
        raise
    except Exception as exc:
        raise ModelManagerError(f"下载专词模型失败: {exc}", code="download_failed", status=502) from exc


# ---------------------------------------------------------------------------
# Decoupled discovery sources (extensible to future LocalScanDiscoverySource)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class DiscoveredVersion:
    model_id: str
    kind: str
    version: str
    path: Path
    source: str  # "builtin" | "downloaded" | "uploaded" (reserved: "local_scan")


class ModelDiscoverySource(Protocol):
    def discover(self) -> list[DiscoveredVersion]: ...


class BuiltinDiscoverySource:
    """Discovers read-only prebundled models under `/opt/xa-voice/builtin/<kind>/<id>/<ver>/`."""

    def __init__(self, builtin_root: Path) -> None:
        self.builtin_root = builtin_root

    def discover(self) -> list[DiscoveredVersion]:
        out: list[DiscoveredVersion] = []
        if not self.builtin_root.is_dir():
            return out
        for kind_dir in sorted(self.builtin_root.iterdir()):
            if not kind_dir.is_dir():
                continue
            kind = kind_dir.name
            for model_dir in sorted(kind_dir.iterdir()):
                if not model_dir.is_dir():
                    continue
                model_id = model_dir.name
                for ver_dir in sorted(model_dir.iterdir()):
                    if ver_dir.is_dir():
                        out.append(
                            DiscoveredVersion(
                                model_id=model_id,
                                kind=kind,
                                version=ver_dir.name,
                                path=ver_dir,
                                source="builtin",
                            )
                        )
        return out


class ManagedIndexDiscoverySource:
    """Discovers managed installed versions registered in `/models/manifest.json`."""

    def __init__(self, models_root: Path, manifest_getter: Callable[[], dict[str, Any]]) -> None:
        self.models_root = models_root
        self._manifest_getter = manifest_getter

    def discover(self) -> list[DiscoveredVersion]:
        out: list[DiscoveredVersion] = []
        manifest = self._manifest_getter()
        for model_id, rec in (manifest.get("models") or {}).items():
            kind = str(rec.get("kind", ""))
            for ver, vmeta in (rec.get("versions") or {}).items():
                rel = vmeta.get("rel_path")
                if not rel:
                    continue
                path = self.models_root / rel
                if path.is_dir():
                    out.append(
                        DiscoveredVersion(
                            model_id=model_id,
                            kind=kind,
                            version=str(ver),
                            path=path,
                            source=str(vmeta.get("source", "downloaded")),
                        )
                    )
        return out


# ---------------------------------------------------------------------------
# Runtime slot tracking
# ---------------------------------------------------------------------------


@dataclass
class _RuntimeSlot:
    model_id: str
    kind: str
    state: str = "unloaded"  # unloaded | loading | ready | unloading | failed
    instance: Any = None
    loaded_version: str | None = None
    error: str | None = None
    ref_count: int = 0
    occupants: list[str] = field(default_factory=list)
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    idle_event: asyncio.Event = field(default_factory=asyncio.Event)

    def __post_init__(self) -> None:
        self.idle_event.set()


RuntimeFactory = Callable[[CatalogModel, Path, int], Any]


def default_runtime_factory(model: CatalogModel, model_dir: Path, num_threads: int, *, custom_oww_dir: Path) -> Any:
    if model.kind == "kws":
        if model.id == "oww-base":
            return OwwRuntime(model_dir, custom_oww_dir, num_threads=num_threads)
        return KwsRuntime(model.id, model_dir, num_threads=num_threads)
    if model.kind == "vad":
        return VadRuntime(model.id, model_dir)
    if model.kind == "asr":
        return AsrRuntime(model.id, model_dir, num_threads=num_threads)
    if model.kind == "tts":
        return TtsRuntime(
            model.id,
            model_dir,
            output_sample_rate=model.output_sample_rate or 16000,
            num_threads=num_threads,
        )
    raise ModelManagerError(f"未知模型类别: {model.kind}", code="unknown_kind")


class ModelManager:
    """Central lifecycle, storage, and voice-resource manager for xa-voice."""

    def __init__(
        self,
        *,
        models_root: Path,
        builtin_root: Path,
        catalog: ModelCatalog | None = None,
        num_threads: int = 2,
        build_flavor: str = "oss",
        runtime_factory: Callable[[CatalogModel, Path, int], Any] | None = None,
        extra_discovery_sources: Sequence[ModelDiscoverySource] = (),
    ) -> None:
        self.models_root = Path(models_root)
        self.builtin_root = Path(builtin_root)
        self.catalog = catalog or ModelCatalog.load_file()
        self.build_flavor = build_flavor
        self._runtime_factory = runtime_factory or (
            lambda m, d, t: default_runtime_factory(m, d, t, custom_oww_dir=self.custom_oww_dir)
        )

        self.managed_dir = self.models_root / "managed"
        self.custom_oww_dir = self.models_root / "custom" / "oww"
        self.staging_dir = self.models_root / ".staging"
        self.manifest_path = self.models_root / "manifest.json"
        self.config_path = self.models_root / "config.json"

        self._ensure_layout()
        self._manifest = self._load_manifest()
        self._config = self._load_config(default_threads=num_threads)
        self._downloading: set[str] = set()
        self._download_progress: dict[str, dict[str, Any]] = {}
        self._download_errors: dict[str, str] = {}
        self._remote_updates: dict[str, CatalogModel] = {}
        self._slots: dict[str, _RuntimeSlot] = {}
        self._kind_switch_locks: dict[str, asyncio.Lock] = {
            k: asyncio.Lock() for k in ("kws", "vad", "asr", "tts")
        }

        self._discovery_sources: list[ModelDiscoverySource] = [
            BuiltinDiscoverySource(self.builtin_root),
            ManagedIndexDiscoverySource(self.models_root, lambda: self._manifest),
            *extra_discovery_sources,
        ]

    # ------------------------------------------------------------------
    # Storage initialization & persistence
    # ------------------------------------------------------------------

    def _ensure_layout(self) -> None:
        for d in (
            self.models_root,
            self.managed_dir,
            self.custom_oww_dir,
            self.staging_dir,
        ):
            d.mkdir(parents=True, exist_ok=True)
        # Clean leftover staging artifacts from crashed downloads/uploads
        for entry in self.staging_dir.iterdir():
            try:
                if entry.is_dir():
                    shutil.rmtree(entry, ignore_errors=True)
                else:
                    entry.unlink(missing_ok=True)
            except Exception:
                pass

    def _load_manifest(self) -> dict[str, Any]:
        if self.manifest_path.is_file():
            try:
                data = json.loads(self.manifest_path.read_text(encoding="utf-8"))
                if isinstance(data, dict) and data.get("schema_version") == 1:
                    data.setdefault("models", {})
                    data.setdefault("custom_oww", {})
                    return data
            except Exception as err:
                logger.warning("corrupted manifest.json, reinitializing: %s", err)
        fresh = {"schema_version": 1, "models": {}, "custom_oww": {}}
        _atomic_write_json(self.manifest_path, fresh)
        return fresh

    def _save_manifest(self) -> None:
        _atomic_write_json(self.manifest_path, self._manifest)

    def _load_config(self, *, default_threads: int) -> dict[str, Any]:
        builtin_wake_words = [
            {
                "id": make_text_wake_id(phrase),
                "phrase": phrase,
                "boosting_score": 1.5,
                "trigger_threshold": 0.25,
                "builtin": True,
            }
            for phrase in ("小爱搭子", "你好小智")
        ]
        defaults: dict[str, Any] = {
            "schema_version": 1,
            "num_threads": max(1, int(default_threads)),
            "load_policy": "on_demand",  # "on_demand" | "manual" | "resident"
            "active_models": {
                "kws": "kws-wenetspeech-3.3m",
                "vad": "vad-silero",
                "asr": "asr-sensevoice-small",
                "tts": "tts-vits-zh-aishell3",
            },
            "oww_threshold": 0.50,
            "wake_words": builtin_wake_words,  # list[{id, phrase, boosting_score, trigger_threshold, builtin?}]
            "asr_hotwords": {
                "user": [],
                "skill": [],
            },
        }
        if self.config_path.is_file():
            try:
                raw = json.loads(self.config_path.read_text(encoding="utf-8"))
                if isinstance(raw, dict) and raw.get("schema_version") == 1:
                    merged = {**defaults, **raw}
                    merged["active_models"] = {**defaults["active_models"], **(raw.get("active_models") or {})}
                    merged["asr_hotwords"] = {**defaults["asr_hotwords"], **(raw.get("asr_hotwords") or {})}
                    existing_words = list(merged.get("wake_words") or [])
                    existing_ids = {w.get("id") for w in existing_words if isinstance(w, dict)}
                    missing = [bw for bw in builtin_wake_words if bw["id"] not in existing_ids]
                    if missing:
                        merged["wake_words"] = missing + existing_words
                        _atomic_write_json(self.config_path, merged)
                    return merged
            except Exception as err:
                logger.warning("corrupted config.json, falling back to defaults: %s", err)
        _atomic_write_json(self.config_path, defaults)
        return defaults

    def _save_config(self) -> None:
        _atomic_write_json(self.config_path, self._config)

    # ------------------------------------------------------------------
    # Discovery & resolution (ZERO model loading!)
    # ------------------------------------------------------------------

    def _discover_all(self) -> dict[str, list[DiscoveredVersion]]:
        grouped: dict[str, list[DiscoveredVersion]] = {}
        for src in self._discovery_sources:
            for item in src.discover():
                grouped.setdefault(item.model_id, []).append(item)
        return grouped

    def resolve_active_version(self, model_id: str) -> DiscoveredVersion | None:
        """Resolves active version with strict priority: managed active > builtin."""
        discovered = self._discover_all().get(model_id, [])
        if not discovered:
            return None

        rec = (self._manifest.get("models") or {}).get(model_id) or {}
        active_ver = rec.get("active_version")
        if active_ver:
            for d in discovered:
                if d.source != "builtin" and d.version == active_ver:
                    return d
            for d in discovered:
                if d.source == "builtin" and d.version == active_ver:
                    return d

        # Prefer managed downloaded/uploaded over builtin
        non_builtin = [d for d in discovered if d.source != "builtin"]
        if non_builtin:
            return non_builtin[-1]
        builtins = [d for d in discovered if d.source == "builtin"]
        return builtins[-1] if builtins else None

    def is_installed(self, model_id: str) -> bool:
        return self.resolve_active_version(model_id) is not None

    def _slot(self, model_id: str, kind: str) -> _RuntimeSlot:
        if model_id not in self._slots:
            self._slots[model_id] = _RuntimeSlot(model_id=model_id, kind=kind)
        return self._slots[model_id]

    def loaded_model_ids(self) -> list[str]:
        return [mid for mid, s in self._slots.items() if s.state == "ready" and s.instance is not None]

    def get_model_info(self, model_id: str) -> dict[str, Any]:
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        discovered = self._discover_all().get(model_id, [])
        active = self.resolve_active_version(model_id)
        rec = (self._manifest.get("models") or {}).get(model_id) or {}
        has_builtin = any(d.source == "builtin" for d in discovered)
        prev_ver = rec.get("previous_version")
        remote = self._remote_updates.get(model_id)
        latest_ver = remote.version if remote else cat.version

        if model_id in self._downloading:
            disk_state = "downloading"
        elif active is None:
            disk_state = "not_installed"
        elif latest_ver != active.version:
            disk_state = "update_available"
        else:
            disk_state = "installed"

        slot = self._slots.get(model_id)
        runtime_state = slot.state if slot else "unloaded"
        runtime_error = slot.error if slot else self._download_errors.get(model_id)
        occupants = list(slot.occupants) if slot else []
        dl_progress = self._download_progress.get(model_id)

        return {
            **cat.to_summary_dict(),
            "disk_state": disk_state,
            "download_progress": dict(dl_progress) if dl_progress else None,
            "runtime_state": runtime_state,
            "error": runtime_error,
            "installed": active is not None,
            "active_version": active.version if active else None,
            "active_source": active.source if active else None,
            "previous_version": prev_ver,
            "has_builtin": has_builtin,
            "latest_version": latest_ver,
            "update_available": active is not None and latest_ver != active.version,
            "actual_disk_bytes": _dir_size_bytes(active.path) if active else 0,
            "is_active_for_kind": self._config["active_models"].get(cat.kind) == model_id,
            "ref_count": slot.ref_count if slot else 0,
            "occupants": occupants,
        }

    def list_models(self) -> list[dict[str, Any]]:
        """Metadata-only listing; guaranteed zero model loads."""
        return [self.get_model_info(mid) for mid in self.catalog.models]

    def status_snapshot(self, wyoming_ports: dict[str, int] | None = None) -> dict[str, Any]:
        """Metadata-only status snapshot for `/api/status`; zero model loads."""
        loaded = self.loaded_model_ids()
        return {
            "version": RUNTIME_VERSION,
            "build_flavor": self.build_flavor,
            "status": "ok",
            "cpu_threads": int(self._config["num_threads"]),
            "load_policy": self._config["load_policy"],
            "rss_mb": current_rss_mb(),
            "loaded_models_count": len(loaded),
            "loaded_models": loaded,
            "active_models": dict(self._config["active_models"]),
            "wyoming_ports": wyoming_ports or {},
            "models_count": len(self.catalog.models),
            "wake_words_count": len(self._config["wake_words"]),
            "custom_oww_count": len(self._manifest.get("custom_oww") or {}),
        }

    # ------------------------------------------------------------------
    # Model loading, shared lock, ref counting & same-category switching
    # ------------------------------------------------------------------

    async def load_model(self, model_id: str, *, allow_switch: bool = True) -> Any:
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        active = self.resolve_active_version(model_id)
        if active is None:
            raise ModelNotInstalledError(model_id)

        # If switching to a different model of the same kind (except oww-base which may coexist with text KWS),
        # release the previously loaded model of the same kind at a safe boundary.
        if allow_switch and model_id != "oww-base":
            async with self._kind_switch_locks[cat.kind]:
                await self._unload_other_models_in_kind(cat.kind, keep_model_id=model_id)

        slot = self._slot(model_id, cat.kind)
        async with slot.lock:
            if slot.state == "ready" and slot.instance is not None and slot.loaded_version == active.version:
                return slot.instance
            # If version changed on disk while previously loaded, unload old instance first
            if slot.instance is not None:
                await self._release_slot_locked(slot)

            slot.state = "loading"
            slot.error = None
            try:
                num_threads = int(self._config["num_threads"])
                instance = await asyncio.to_thread(self._runtime_factory, cat, active.path, num_threads)
                slot.instance = instance
                slot.loaded_version = active.version
                slot.state = "ready"
                slot.error = None
                if model_id != "oww-base":
                    self._config["active_models"][cat.kind] = model_id
                    self._save_config()
                logger.info("loaded model=%s version=%s rss=%.1fMB", model_id, active.version, current_rss_mb())
                return instance
            except Exception as err:
                slot.instance = None
                slot.loaded_version = None
                slot.state = "failed"
                slot.error = str(err)
                logger.exception("failed to load model=%s: %s", model_id, err)
                raise ModelManagerError(
                    f"模型 {model_id} 加载失败: {err}", code="model_load_failed", status=500
                ) from err

    async def _unload_other_models_in_kind(self, kind: str, *, keep_model_id: str) -> None:
        for mid, slot in list(self._slots.items()):
            if slot.kind != kind or mid == keep_model_id or mid == "oww-base":
                continue
            if slot.instance is None and slot.state == "unloaded":
                continue
            # Wait for safe boundary (active refs == 0) before unloading old model
            await self.unload_model(mid, wait_timeout=5.0)

    async def unload_model(self, model_id: str, *, wait_timeout: float = 0.0) -> bool:
        """Manually unloads a model and reclaims RSS via `malloc_trim(0)`.

        Never interrupts active sessions: waits up to `wait_timeout` for refs == 0,
        otherwise raises `ModelBusyError` listing current occupants.
        """
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        slot = self._slots.get(model_id)
        if slot is None or (slot.instance is None and slot.state == "unloaded"):
            return False

        if slot.ref_count > 0:
            if wait_timeout > 0:
                try:
                    await asyncio.wait_for(slot.idle_event.wait(), timeout=wait_timeout)
                except asyncio.TimeoutError:
                    raise ModelBusyError(model_id, list(slot.occupants))
            else:
                raise ModelBusyError(model_id, list(slot.occupants))

        async with slot.lock:
            if slot.ref_count > 0:
                raise ModelBusyError(model_id, list(slot.occupants))
            if slot.instance is None:
                slot.state = "unloaded"
                return False
            await self._release_slot_locked(slot)
            return True

    async def _release_slot_locked(self, slot: _RuntimeSlot) -> None:
        slot.state = "unloading"
        inst = slot.instance
        slot.instance = None
        slot.loaded_version = None
        if inst is not None and hasattr(inst, "close"):
            try:
                inst.close()
            except Exception:
                pass
        del inst
        trimmed = await asyncio.to_thread(trim_process_memory)
        slot.state = "unloaded"
        slot.error = None
        logger.info(
            "unloaded model=%s malloc_trim=%s rss=%.1fMB",
            slot.model_id,
            trimmed,
            current_rss_mb(),
        )

    @contextlib.asynccontextmanager
    async def acquire_runtime(self, model_id: str, *, occupant: str) -> AsyncIterator[Any]:
        """Acquires a loaded runtime with ref-counting; honors `load_policy`."""
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        slot = self._slot(model_id, cat.kind)
        if slot.state != "ready" or slot.instance is None:
            if self._config.get("load_policy") == "manual":
                raise ModelManagerError(
                    f"模型 {model_id} 当前未加载（当前为手动加载策略，请先在管理面板加载）",
                    code="model_not_loaded",
                    status=409,
                )
            await self.load_model(model_id)

        # Increment ref_count under lock to avoid race with unload
        async with slot.lock:
            if slot.state != "ready" or slot.instance is None:
                raise ModelManagerError(f"模型 {model_id} 未就绪", code="model_load_failed", status=500)
            slot.ref_count += 1
            slot.occupants.append(occupant)
            slot.idle_event.clear()
            inst = slot.instance
        try:
            yield inst
        finally:
            async with slot.lock:
                slot.ref_count = max(0, slot.ref_count - 1)
                if occupant in slot.occupants:
                    slot.occupants.remove(occupant)
                if slot.ref_count == 0:
                    slot.idle_event.set()

    # ------------------------------------------------------------------
    # Install / Update / Offline Archive / Rollback / Restore / Delete
    # ------------------------------------------------------------------

    async def check_updates(self, remote_manifest_url: str | None = None) -> list[dict[str, Any]]:
        """Checks optional remote manifest URL without triggering any model load."""
        if remote_manifest_url:
            remote_cat = await asyncio.to_thread(ModelCatalog.fetch_remote, remote_manifest_url)
            for mid, m in remote_cat.models.items():
                if mid in self.catalog.models and is_runtime_compatible(m.min_runtime_version):
                    self._remote_updates[mid] = m
        return self.list_models()

    async def install_model(
        self,
        model_id: str,
        *,
        version_override: str | None = None,
        downloader: Callable[[str, Path], None] | None = None,
    ) -> dict[str, Any]:
        cat = self._remote_updates.get(model_id) or self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        if not is_runtime_compatible(cat.min_runtime_version):
            raise ModelManagerError(
                f"模型 {model_id} 需要 xa-voice >= {cat.min_runtime_version}",
                code="incompatible_runtime",
                status=400,
            )
        if model_id in self._downloading:
            raise ModelManagerError(f"模型 {model_id} 正在下载中", code="already_downloading", status=409)

        target_ver = version_override or cat.version
        self._downloading.add(model_id)
        self._download_progress[model_id] = {
            "stage": "downloading",
            "downloaded_bytes": 0,
            "total_bytes": int(cat.download_bytes or 0),
            "percent": 0.0 if cat.download_bytes else None,
        }
        self._download_errors.pop(model_id, None)
        stage_dir = self.staging_dir / f"dl_{model_id}_{uuid.uuid4().hex}"
        try:
            await asyncio.to_thread(
                self._stage_and_verify_download, cat, stage_dir, downloader
            )
            await self._commit_staged_version(cat, target_ver, stage_dir, source="downloaded")
            return self.get_model_info(model_id)
        except Exception as err:
            self._download_errors[model_id] = str(err)
            shutil.rmtree(stage_dir, ignore_errors=True)
            if isinstance(err, ModelManagerError):
                raise
            raise ModelManagerError(f"下载安装模型 {model_id} 失败: {err}", code="install_failed", status=500) from err
        finally:
            self._downloading.discard(model_id)
            self._download_progress.pop(model_id, None)

    def _stage_and_verify_download(
        self,
        cat: CatalogModel,
        stage_dir: Path,
        downloader: Callable[[str, Path], None] | None,
    ) -> None:
        stage_dir.mkdir(parents=True, exist_ok=True)
        out_dir = stage_dir / "payload"
        out_dir.mkdir(parents=True, exist_ok=True)

        base_bytes = 0
        expected_total = int(cat.download_bytes or 0)

        def _update_progress(stage: str, downloaded: int, total: int) -> None:
            pct = round(min(100.0, (downloaded / total) * 100.0), 1) if total > 0 else None
            self._download_progress[cat.id] = {
                "stage": stage,
                "downloaded_bytes": downloaded,
                "total_bytes": total,
                "percent": pct,
            }

        def _download_one(url: str, dest: Path) -> None:
            nonlocal base_bytes
            if downloader is not None:
                downloader(url, dest)
                if dest.is_file():
                    base_bytes += dest.stat().st_size
                    _update_progress("downloading", base_bytes, max(expected_total, base_bytes))
                return

            def _on_chunk(file_done: int, file_total: int | None) -> None:
                done = base_bytes + file_done
                total = expected_total
                if file_total and file_total > 0:
                    total = max(total, base_bytes + file_total)
                _update_progress("downloading", done, total)

            written = _default_download_file(url, dest, on_progress=_on_chunk)
            base_bytes += written

        if cat.archive_type == "single_file":
            fname = cat.target_filename or Path(cat.source_url).name
            dest = out_dir / fname
            _download_one(cat.source_url, dest)
            _update_progress("verifying", base_bytes, max(expected_total, base_bytes))
            if cat.sha256 and _sha256_file(dest).lower() != cat.sha256.lower():
                raise ModelManagerError("下载文件 SHA-256 校验失败", code="checksum_mismatch")
        elif cat.archive_type == "multi_file":
            for spec in cat.files:
                dest = out_dir / spec.name
                _download_one(spec.url, dest)
                if spec.sha256 and _sha256_file(dest).lower() != spec.sha256.lower():
                    raise ModelManagerError(f"文件 {spec.name} SHA-256 校验失败", code="checksum_mismatch")
            _update_progress("verifying", base_bytes, max(expected_total, base_bytes))
        else:
            archive_path = stage_dir / f"archive.{cat.archive_type}"
            _download_one(cat.source_url, archive_path)
            if cat.sha256 and _sha256_file(archive_path).lower() != cat.sha256.lower():
                raise ModelManagerError("压缩包 SHA-256 校验失败", code="checksum_mismatch")
            _update_progress("extracting", base_bytes, max(expected_total, base_bytes))
            _extract_archive_to_dir(
                archive_path, out_dir, archive_type=cat.archive_type, keep_files=cat.keep_files
            )
            for aux in cat.aux_files:
                aux_dest = out_dir / aux.name
                _download_one(aux.url, aux_dest)
                if aux.sha256 and _sha256_file(aux_dest).lower() != aux.sha256.lower():
                    raise ModelManagerError(f"辅助文件 {aux.name} SHA-256 校验失败", code="checksum_mismatch")
            _update_progress("verifying", base_bytes, max(expected_total, base_bytes))

        _validate_model_dir_structure(cat, out_dir)

    async def install_from_archive(
        self,
        model_id: str,
        archive_bytes: bytes,
        *,
        filename: str = "upload.tar.bz2",
        version: str | None = None,
        expected_sha256: str | None = None,
    ) -> dict[str, Any]:
        """Installs or updates a catalog model from an HTTP-uploaded offline archive."""
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        if not archive_bytes or len(archive_bytes) > MAX_ARCHIVE_UPLOAD_BYTES:
            raise ModelManagerError("离线包为空或超过体积限制", code="invalid_archive", status=413)
        if expected_sha256:
            actual = hashlib.sha256(archive_bytes).hexdigest()
            if actual.lower() != expected_sha256.lower():
                raise ModelManagerError("离线包 SHA-256 校验失败", code="checksum_mismatch", status=400)

        stage_dir = self.staging_dir / f"up_{model_id}_{uuid.uuid4().hex}"
        try:
            stage_dir.mkdir(parents=True, exist_ok=True)
            out_dir = stage_dir / "payload"
            out_dir.mkdir(parents=True, exist_ok=True)
            lower = filename.lower()
            if lower.endswith(".onnx") and cat.archive_type == "single_file":
                (out_dir / (cat.target_filename or Path(filename).name)).write_bytes(archive_bytes)
            else:
                atype = "zip" if lower.endswith(".zip") else ("tar.gz" if lower.endswith(".tar.gz") or lower.endswith(".tgz") else "tar.bz2")
                arc_file = stage_dir / f"upload.{atype}"
                arc_file.write_bytes(archive_bytes)
                await asyncio.to_thread(
                    _extract_archive_to_dir, arc_file, out_dir, archive_type=atype, keep_files=cat.keep_files
                )
            _validate_model_dir_structure(cat, out_dir)
            target_ver = version or cat.version
            await self._commit_staged_version(cat, target_ver, stage_dir, source="uploaded")
            return self.get_model_info(model_id)
        except Exception as err:
            shutil.rmtree(stage_dir, ignore_errors=True)
            if isinstance(err, ModelManagerError):
                raise
            raise ModelManagerError(f"离线包导入失败: {err}", code="invalid_archive", status=400) from err

    async def _commit_staged_version(
        self,
        cat: CatalogModel,
        version: str,
        stage_dir: Path,
        *,
        source: str,
    ) -> None:
        payload_dir = stage_dir / "payload"
        rel_path = f"managed/{cat.kind}/{cat.id}/{version}"
        final_dir = self.models_root / rel_path
        final_dir.parent.mkdir(parents=True, exist_ok=True)

        # Keep existing active version as previous_version for rollback
        prev_active = self.resolve_active_version(cat.id)
        was_loaded = cat.id in self.loaded_model_ids()

        backup_dir: Path | None = None
        if final_dir.exists():
            backup_dir = stage_dir / "existing_backup"
            os.replace(final_dir, backup_dir)

        try:
            os.replace(payload_dir, final_dir)
        except Exception:
            if backup_dir and backup_dir.exists():
                os.replace(backup_dir, final_dir)
            raise
        finally:
            shutil.rmtree(stage_dir, ignore_errors=True)

        models_map = self._manifest.setdefault("models", {})
        rec = models_map.setdefault(cat.id, {"kind": cat.kind, "versions": {}})
        if prev_active and prev_active.version != version:
            rec["previous_version"] = prev_active.version
        rec["active_version"] = version
        rec.setdefault("versions", {})[version] = {
            "rel_path": rel_path,
            "source": source,
            "installed_at": int(time.time()),
            "disk_bytes": _dir_size_bytes(final_dir),
        }
        self._save_manifest()

        # Preserve unloaded state if model was not loaded; if it WAS loaded, hot-swap at safe boundary
        # and auto-rollback if loading the new version fails!
        if was_loaded:
            try:
                await self.unload_model(cat.id, wait_timeout=5.0)
                await self.load_model(cat.id, allow_switch=False)
            except Exception as err:
                logger.error("new version %s of %s failed to load, rolling back: %s", version, cat.id, err)
                if rec.get("previous_version"):
                    await self.rollback_model(cat.id)
                    await self.load_model(cat.id, allow_switch=False)
                raise

    async def rollback_model(self, model_id: str) -> dict[str, Any]:
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        rec = (self._manifest.get("models") or {}).get(model_id)
        if not rec or not rec.get("previous_version"):
            raise ModelManagerError(f"模型 {model_id} 没有可回退的上一版本", code="no_previous_version", status=400)
        prev_ver = str(rec["previous_version"])
        cur_ver = rec.get("active_version")
        was_loaded = model_id in self.loaded_model_ids()
        if was_loaded:
            await self.unload_model(model_id, wait_timeout=5.0)
        rec["active_version"] = prev_ver
        rec["previous_version"] = cur_ver
        self._save_manifest()
        if was_loaded:
            await self.load_model(model_id, allow_switch=False)
        return self.get_model_info(model_id)

    async def restore_builtin(self, model_id: str) -> dict[str, Any]:
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        builtins = [d for d in self._discover_all().get(model_id, []) if d.source == "builtin"]
        if not builtins:
            raise ModelManagerError(f"模型 {model_id} 没有镜像预置版本", code="no_builtin_version", status=400)
        builtin_ver = builtins[-1].version
        was_loaded = model_id in self.loaded_model_ids()
        if was_loaded:
            await self.unload_model(model_id, wait_timeout=5.0)
        models_map = self._manifest.setdefault("models", {})
        rec = models_map.setdefault(model_id, {"kind": cat.kind, "versions": {}})
        cur_ver = rec.get("active_version")
        if cur_ver and cur_ver != builtin_ver:
            rec["previous_version"] = cur_ver
        rec["active_version"] = builtin_ver
        self._save_manifest()
        if was_loaded:
            await self.load_model(model_id, allow_switch=False)
        return self.get_model_info(model_id)

    async def delete_model(self, model_id: str) -> dict[str, Any]:
        cat = self.catalog.get(model_id)
        if cat is None:
            raise ModelManagerError(f"未知模型 ID: {model_id}", code="unknown_model", status=404)
        slot = self._slots.get(model_id)
        if slot and slot.ref_count > 0:
            raise ModelBusyError(model_id, list(slot.occupants))
        if slot and slot.instance is not None:
            await self.unload_model(model_id, wait_timeout=0.0)

        rec = (self._manifest.get("models") or {}).pop(model_id, None)
        if rec:
            for vmeta in (rec.get("versions") or {}).values():
                rel = vmeta.get("rel_path")
                if rel:
                    shutil.rmtree(self.models_root / rel, ignore_errors=True)
            self._save_manifest()
        return self.get_model_info(model_id)

    # ------------------------------------------------------------------
    # Custom text wake words & uploaded openWakeWord `.onnx` models
    # ------------------------------------------------------------------

    def list_wake_words(self) -> list[dict[str, Any]]:
        builtin_ids = {make_text_wake_id(p) for p in ("小爱搭子", "你好小智")}
        return [
            {**dict(w), "builtin": bool(w.get("builtin") or w.get("id") in builtin_ids)}
            for w in self._config.get("wake_words", [])
        ]

    def get_text_wake_entries(self) -> list[TextWakeEntry]:
        return [
            TextWakeEntry(
                id=str(w["id"]),
                phrase=str(w["phrase"]),
                boosting_score=float(w.get("boosting_score", 1.5)),
                trigger_threshold=float(w.get("trigger_threshold", 0.25)),
            )
            for w in self._config.get("wake_words", [])
        ]

    def add_wake_word(
        self,
        phrase: str,
        *,
        boosting_score: float = 1.5,
        trigger_threshold: float | None = None,
    ) -> dict[str, Any]:
        cleaned = " ".join(phrase.strip().split())
        if not cleaned:
            raise ModelManagerError("唤醒词文本不能为空", code="invalid_wake_word")
        wid = make_text_wake_id(cleaned)
        existing = self._config.setdefault("wake_words", [])
        if any(w["id"] == wid for w in existing):
            raise ModelManagerError(f"唤醒词「{cleaned}」已存在", code="duplicate_wake_word", status=409)
        # 2-char Chinese words default to higher threshold (0.35) to curb false wakes
        default_thresh = 0.35 if len(cleaned) <= 2 else 0.25
        thresh = default_thresh if trigger_threshold is None else max(0.05, min(0.95, float(trigger_threshold)))
        boost = max(0.1, min(5.0, float(boosting_score)))
        item = {
            "id": wid,
            "phrase": cleaned,
            "boosting_score": round(boost, 2),
            "trigger_threshold": round(thresh, 2),
        }
        existing.append(item)
        self._save_config()
        return dict(item)

    def update_wake_word(
        self,
        wake_id: str,
        *,
        boosting_score: float | None = None,
        trigger_threshold: float | None = None,
    ) -> dict[str, Any]:
        for item in self._config.get("wake_words", []):
            if item["id"] == wake_id:
                if boosting_score is not None:
                    item["boosting_score"] = round(max(0.1, min(5.0, float(boosting_score))), 2)
                if trigger_threshold is not None:
                    item["trigger_threshold"] = round(max(0.05, min(0.95, float(trigger_threshold))), 2)
                self._save_config()
                return dict(item)
        raise ModelManagerError(f"未找到唤醒词: {wake_id}", code="not_found", status=404)

    def delete_wake_word(self, wake_id: str) -> None:
        builtin_ids = {make_text_wake_id(p) for p in ("小爱搭子", "你好小智")}
        if wake_id in builtin_ids:
            raise ModelManagerError("内置默认唤醒词不可删除", code="builtin_wake_word_protected", status=400)
        words = self._config.get("wake_words", [])
        new_words = [w for w in words if w["id"] != wake_id]
        if len(new_words) == len(words):
            raise ModelManagerError(f"未找到唤醒词: {wake_id}", code="not_found", status=404)
        self._config["wake_words"] = new_words
        self._save_config()

    def list_oww_models(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for oid, meta in (self._manifest.get("custom_oww") or {}).items():
            p = self.models_root / meta["rel_path"]
            out.append(
                {
                    "id": oid,
                    "name": meta.get("display_name", oid.removeprefix("oww:")),
                    "filename": p.name,
                    "size_bytes": p.stat().st_size if p.is_file() else 0,
                    "sha256": meta.get("sha256", ""),
                    "uploaded_at": meta.get("uploaded_at", 0),
                    "available": p.is_file(),
                    "source": meta.get("source", "uploaded"),
                }
            )
        return out

    def get_oww_model_paths(self) -> dict[str, Path]:
        out: dict[str, Path] = {}
        for oid, meta in (self._manifest.get("custom_oww") or {}).items():
            p = self.models_root / meta["rel_path"]
            if p.is_file():
                out[oid] = p
        return out

    async def list_online_oww_models(self, *, refresh: bool = False) -> dict[str, Any]:
        """Fetches pre-trained openWakeWord .onnx wake-word models from upstream GitHub release (with builtin fallback)."""
        now = time.time()
        cache = getattr(self, "_online_oww_cache", None)
        if not refresh and cache and (now - cache[0]) < 600:
            source, raw_items = cache[1], cache[2]
        else:
            source, raw_items = await asyncio.to_thread(_fetch_online_oww_catalog)
            self._online_oww_cache = (now, source, raw_items)

        installed_ids = set((self._manifest.get("custom_oww") or {}).keys())
        items = []
        for entry in raw_items:
            slug = entry["slug"]
            oid = f"oww:{slug}"
            items.append({**entry, "id": oid, "installed": oid in installed_ids})
        return {"source": source, "wake_models": items}

    async def install_online_oww_model(
        self,
        *,
        slug: str | None = None,
        filename: str | None = None,
        download_url: str | None = None,
        display_name: str | None = None,
    ) -> dict[str, Any]:
        """Downloads and installs an online pre-trained openWakeWord .onnx classifier."""
        target_filename = (filename or "").strip()
        target_url = (download_url or "").strip()
        target_name = (display_name or "").strip() or None

        if slug and not target_url:
            catalog_res = await self.list_online_oww_models(refresh=False)
            norm_slug = slug.removeprefix("oww:").strip().lower()
            matched = next(
                (m for m in catalog_res["wake_models"] if m["slug"] == norm_slug),
                None,
            )
            if not matched:
                raise ModelManagerError(f"未在在线列表中找到专词模型: {slug}", code="not_found", status=404)
            target_filename = target_filename or matched["filename"]
            target_url = matched["download_url"]
            target_name = target_name or matched["name"]

        if not target_url or not (target_url.startswith("https://") or target_url.startswith("http://")):
            raise ModelManagerError("缺少有效的模型下载地址", code="invalid_url", status=400)
        if not target_filename:
            target_filename = target_url.rstrip("/").split("/")[-1]
        if not target_filename.lower().endswith(".onnx"):
            raise ModelManagerError("仅支持下载 .onnx 格式的 openWakeWord 专词模型", code="invalid_extension", status=400)

        data = await asyncio.to_thread(_download_small_bytes, target_url, 20 * 1024 * 1024)
        return self.upload_oww_model(
            target_filename,
            data,
            display_name=target_name,
            source="online",
        )

    def upload_oww_model(
        self,
        filename: str,
        data: bytes,
        *,
        display_name: str | None = None,
        source: str = "uploaded",
    ) -> dict[str, Any]:
        if not filename.lower().endswith(".onnx"):
            raise ModelManagerError("仅支持上传 .onnx 格式的 openWakeWord 专词模型", code="invalid_extension")
        slug = _sanitize_oww_slug(filename)
        _validate_onnx_bytes(data)
        oid = f"oww:{slug}"
        custom_map = self._manifest.setdefault("custom_oww", {})
        if oid in custom_map:
            raise ModelManagerError(f"专词模型 {oid} 已存在，请先删除或重命名", code="duplicate_oww_model", status=409)

        rel_path = f"custom/oww/{slug}.onnx"
        dest = self.models_root / rel_path
        tmp = self.staging_dir / f"oww_{slug}_{uuid.uuid4().hex}.onnx"
        tmp.write_bytes(data)
        os.replace(tmp, dest)
        digest = hashlib.sha256(data).hexdigest()
        custom_map[oid] = {
            "display_name": (display_name or slug).strip() or slug,
            "rel_path": rel_path,
            "sha256": digest,
            "size_bytes": len(data),
            "uploaded_at": int(time.time()),
            "source": source,
        }
        self._save_manifest()
        return {
            "id": oid,
            "name": custom_map[oid]["display_name"],
            "filename": dest.name,
            "size_bytes": len(data),
            "sha256": digest,
            "uploaded_at": custom_map[oid]["uploaded_at"],
            "available": True,
            "source": source,
        }

    def delete_oww_model(self, oww_id: str) -> None:
        oid = oww_id if oww_id.startswith("oww:") else f"oww:{oww_id}"
        custom_map = self._manifest.get("custom_oww") or {}
        meta = custom_map.pop(oid, None)
        if meta is None:
            raise ModelManagerError(f"未找到专词模型: {oid}", code="not_found", status=404)
        p = self.models_root / meta["rel_path"]
        p.unlink(missing_ok=True)
        # Drop cached ONNX session if oww-base is currently loaded
        slot = self._slots.get("oww-base")
        if slot and slot.instance is not None and hasattr(slot.instance, "remove_classifier"):
            slot.instance.remove_classifier(oid)
        self._save_manifest()

    # ------------------------------------------------------------------
    # ASR hotwords & engine settings
    # ------------------------------------------------------------------

    def get_asr_hotwords(self) -> dict[str, Any]:
        hw = self._config.get("asr_hotwords") or {}
        user_hw = list(hw.get("user") or [])
        skill_hw = list(hw.get("skill") or [])
        merged = list(dict.fromkeys(user_hw + skill_hw))
        active_asr = self._config["active_models"].get("asr", "")
        return {
            "user_hotwords": user_hw,
            "skill_hotwords": skill_hw,
            "effective_hotwords": merged,
            "active_asr_model": active_asr,
            "supported_by_active_asr": active_asr == "asr-zipformer-zh",
        }

    def set_asr_hotwords(
        self,
        *,
        user_hotwords: Sequence[str] | None = None,
        skill_hotwords: Sequence[str] | None = None,
    ) -> dict[str, Any]:
        hw = self._config.setdefault("asr_hotwords", {"user": [], "skill": []})
        if user_hotwords is not None:
            hw["user"] = list(dict.fromkeys(w.strip() for w in user_hotwords if w.strip()))
        if skill_hotwords is not None:
            hw["skill"] = list(dict.fromkeys(w.strip() for w in skill_hotwords if w.strip()))
        self._save_config()
        return self.get_asr_hotwords()

    def get_settings(self) -> dict[str, Any]:
        return {
            "num_threads": int(self._config["num_threads"]),
            "load_policy": self._config["load_policy"],
            "active_models": dict(self._config["active_models"]),
            "oww_threshold": float(self._config.get("oww_threshold", 0.50)),
        }

    def update_settings(self, patch: dict[str, Any]) -> dict[str, Any]:
        if "num_threads" in patch and patch["num_threads"] is not None:
            self._config["num_threads"] = max(1, min(16, int(patch["num_threads"])))
        if "load_policy" in patch and patch["load_policy"] in ("on_demand", "manual", "resident"):
            self._config["load_policy"] = patch["load_policy"]
        if "oww_threshold" in patch and patch["oww_threshold"] is not None:
            self._config["oww_threshold"] = round(max(0.05, min(0.95, float(patch["oww_threshold"]))), 2)
        if "active_models" in patch and isinstance(patch["active_models"], dict):
            for kind, mid in patch["active_models"].items():
                if kind in ("kws", "vad", "asr", "tts") and mid in self.catalog.models:
                    self._config["active_models"][kind] = mid
        self._save_config()
        return self.get_settings()

    def active_model_id(self, kind: str) -> str:
        return str(self._config["active_models"].get(kind, ""))


def _default_download_file(
    url: str,
    dest: Path,
    *,
    on_progress: Callable[[int, int | None], None] | None = None,
) -> int:
    dest.parent.mkdir(parents=True, exist_ok=True)
    req = urllib.request.Request(url, headers={"User-Agent": f"xa-voice/{RUNTIME_VERSION}"})
    written = 0
    with urllib.request.urlopen(req, timeout=300) as resp, dest.open("wb") as out:
        raw_len = resp.headers.get("Content-Length")
        total = int(raw_len) if raw_len and raw_len.isdigit() else None
        if on_progress is not None:
            on_progress(0, total)
        while True:
            chunk = resp.read(65536)
            if not chunk:
                break
            out.write(chunk)
            written += len(chunk)
            if on_progress is not None:
                on_progress(written, total)
    return written

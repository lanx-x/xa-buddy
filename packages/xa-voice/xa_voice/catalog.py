"""Model catalog metadata and optional remote update manifest parser.

Pure stdlib module: never imports sherpa_onnx, onnxruntime, or numpy so xa-voice
starts with minimal memory footprint.
"""

from __future__ import annotations

import json
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

RUNTIME_VERSION = "0.3.0"
DEFAULT_CATALOG_PATH = Path(__file__).resolve().parent.parent / "catalog.json"


def parse_semver(ver: str) -> tuple[int, ...]:
    parts: list[int] = []
    for tok in ver.strip().lstrip("v").split("."):
        num = ""
        for ch in tok:
            if ch.isdigit():
                num += ch
            else:
                break
        parts.append(int(num) if num else 0)
    return tuple(parts) or (0,)


def is_runtime_compatible(min_runtime_version: str | None, current: str = RUNTIME_VERSION) -> bool:
    if not min_runtime_version:
        return True
    return parse_semver(current) >= parse_semver(min_runtime_version)


@dataclass(frozen=True)
class CatalogFileSpec:
    name: str
    url: str
    sha256: str | None = None


@dataclass(frozen=True)
class CatalogModel:
    id: str
    kind: str  # "kws" | "vad" | "asr" | "tts"
    name: str
    description: str
    version: str
    languages: tuple[str, ...]
    delivery: str  # "builtin_oss_only" | "on_demand" | "on_demand_non_commercial"
    download_bytes: int
    disk_bytes: int
    source_url: str
    archive_type: str  # "tar.bz2" | "single_file" | "multi_file" | "zip"
    sha256: str | None = None
    keep_files: tuple[str, ...] = ()
    target_filename: str | None = None
    files: tuple[CatalogFileSpec, ...] = ()
    aux_files: tuple[CatalogFileSpec, ...] = ()
    output_sample_rate: int | None = None
    native_sample_rate: int | None = None
    num_speakers: int = 1
    license: str = ""
    commercial_use: str = "gated"
    redistribution: str = ""
    notice: str = ""
    min_runtime_version: str | None = None
    recommended: bool = False

    @classmethod
    def from_dict(cls, raw: dict[str, Any]) -> CatalogModel:
        files = tuple(
            CatalogFileSpec(name=str(f["name"]), url=str(f["url"]), sha256=f.get("sha256"))
            for f in raw.get("files", [])
        )
        aux_files = tuple(
            CatalogFileSpec(name=str(f["name"]), url=str(f["url"]), sha256=f.get("sha256"))
            for f in raw.get("aux_files", [])
        )
        return cls(
            id=str(raw["id"]),
            kind=str(raw["kind"]),
            name=str(raw.get("name", raw["id"])),
            description=str(raw.get("description", "")),
            version=str(raw["version"]),
            languages=tuple(str(lang) for lang in raw.get("languages", [])),
            delivery=str(raw.get("delivery", "on_demand")),
            download_bytes=int(raw.get("download_bytes", 0)),
            disk_bytes=int(raw.get("disk_bytes", 0)),
            source_url=str(raw.get("source_url", "")),
            archive_type=str(raw.get("archive_type", "tar.bz2")),
            sha256=raw.get("sha256"),
            keep_files=tuple(str(p) for p in raw.get("keep_files", [])),
            target_filename=raw.get("target_filename"),
            files=files,
            aux_files=aux_files,
            output_sample_rate=(
                int(raw["output_sample_rate"]) if raw.get("output_sample_rate") is not None else None
            ),
            native_sample_rate=(
                int(raw["native_sample_rate"]) if raw.get("native_sample_rate") is not None else None
            ),
            num_speakers=int(raw.get("num_speakers", 1)),
            license=str(raw.get("license", "")),
            commercial_use=str(raw.get("commercial_use", "gated")),
            redistribution=str(raw.get("redistribution", "")),
            notice=str(raw.get("notice", "")),
            min_runtime_version=raw.get("min_runtime_version"),
            recommended=bool(raw.get("recommended", False)),
        )

    def to_summary_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "kind": self.kind,
            "name": self.name,
            "description": self.description,
            "catalog_version": self.version,
            "languages": list(self.languages),
            "delivery": self.delivery,
            "download_bytes": self.download_bytes,
            "disk_bytes": self.disk_bytes,
            "output_sample_rate": self.output_sample_rate,
            "num_speakers": self.num_speakers,
            "license": self.license,
            "commercial_use": self.commercial_use,
            "redistribution": self.redistribution,
            "notice": self.notice,
            "compatible": is_runtime_compatible(self.min_runtime_version),
            "recommended": self.recommended,
        }


@dataclass
class ModelCatalog:
    schema_version: int = 1
    updated_at: str = ""
    models: dict[str, CatalogModel] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> ModelCatalog:
        models: dict[str, CatalogModel] = {}
        for item in data.get("models", []):
            m = CatalogModel.from_dict(item)
            models[m.id] = m
        return cls(
            schema_version=int(data.get("schema_version", 1)),
            updated_at=str(data.get("updated_at", "")),
            models=models,
        )

    @classmethod
    def load_file(cls, path: Path | None = None) -> ModelCatalog:
        target = path or DEFAULT_CATALOG_PATH
        raw = json.loads(target.read_text(encoding="utf-8"))
        return cls.from_dict(raw)

    @classmethod
    def fetch_remote(cls, url: str, timeout_sec: float = 15.0) -> ModelCatalog:
        req = urllib.request.Request(url, headers={"Accept": "application/json"})
        with urllib.request.urlopen(req, timeout=timeout_sec) as resp:
            raw = json.loads(resp.read().decode("utf-8"))
        return cls.from_dict(raw)

    def get(self, model_id: str) -> CatalogModel | None:
        return self.models.get(model_id)

    def by_kind(self, kind: str) -> list[CatalogModel]:
        return [m for m in self.models.values() if m.kind == kind]

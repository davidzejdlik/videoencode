"""On-demand neural model registry, cache layout, SHA-256 verification, and downloader.

Pure Python stdlib parity with ``rust/videoencode-core/src/models.rs``.
No DVMark or DINVMark entries (no official public code or weights upstream).
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.request
from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

MANAGED_VENV_INSTALL_HINT = (
    'python3 -m venv "{venv}" && "{pip}" install torch torchvision numpy'
)


@dataclass(frozen=True)
class ModelSpec:
    id: str
    display_name: str
    preset: str
    filename: str
    url: str
    size_bytes: int
    sha256: str
    license: str
    payload_bits: int
    format: str
    min_ram_gb: int
    requires_videoseal_pkg: bool


MODEL_REGISTRY: tuple[ModelSpec, ...] = (
    ModelSpec(
        id="videoseal-1.0",
        display_name="Meta Video Seal v1.0",
        preset="stego-videoseal",
        filename="y_256b_img.jit",
        url="https://dl.fbaipublicfiles.com/videoseal/y_256b_img.jit",
        size_bytes=228_524_815,
        sha256="5c7a4581c36fc6090aafdcfb3999123bae5172a4847f22e2da4e7fd1a39d1e1b",
        license="MIT",
        payload_bits=256,
        format="TorchScript (.jit)",
        min_ram_gb=8,
        requires_videoseal_pkg=False,
    ),
    ModelSpec(
        id="pixelseal",
        display_name="Meta Pixel Seal",
        preset="stego-pixelseal",
        filename="checkpoint.pth",
        url="https://dl.fbaipublicfiles.com/videoseal/pixelseal/checkpoint.pth",
        size_bytes=1_237_429_197,
        sha256="0c5665cff20eb6ce1b5aaa7d91c19dafb418bfee32d02dd3344e4ed60d9d75bd",
        license="MIT",
        payload_bits=256,
        format="PyTorch checkpoint (.pth)",
        min_ram_gb=8,
        requires_videoseal_pkg=True,
    ),
)


def get_spec(model_id: str) -> ModelSpec:
    for spec in MODEL_REGISTRY:
        if spec.id == model_id:
            return spec
    known = ", ".join(s.id for s in MODEL_REGISTRY)
    raise ValueError(f"Unknown model {model_id!r}. Available: {known}")


def app_data_dir() -> Path:
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Application Support" / "videoencode"
    if os.name == "nt":
        base = os.environ.get("LOCALAPPDATA") or str(Path.home() / "AppData" / "Local")
        return Path(base) / "videoencode"
    xdg = os.environ.get("XDG_DATA_HOME")
    base = Path(xdg) if xdg else Path.home() / ".local" / "share"
    return base / "videoencode"


def models_dir() -> Path:
    override = os.environ.get("VIDEOENCODE_MODEL_DIR", "").strip()
    if override:
        return Path(override)
    return app_data_dir() / "models"


def managed_venv_dir() -> Path:
    return app_data_dir() / "venv"


def model_file_path(spec: ModelSpec) -> Path:
    return models_dir() / spec.id / spec.filename


def _manifest_path(spec: ModelSpec) -> Path:
    return models_dir() / spec.id / "manifest.json"


def _compute_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def discover_python_candidates() -> list[Path]:
    out: list[Path] = []
    override = os.environ.get("VIDEOENCODE_PYTHON", "").strip()
    if override:
        out.append(Path(override))
    venv = managed_venv_dir()
    out.append(venv / ("Scripts/python.exe" if os.name == "nt" else "bin/python3"))
    active_venv = os.environ.get("VIRTUAL_ENV", "").strip()
    if active_venv:
        vp = Path(active_venv)
        out.append(vp / ("Scripts/python.exe" if os.name == "nt" else "bin/python"))
    for name in ("python3", "python"):
        found = shutil.which(name)
        if found:
            out.append(Path(found))
    for extra in (
        "/opt/homebrew/bin/python3",
        "/usr/local/bin/python3",
        "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
    ):
        out.append(Path(extra))
    deduped: list[Path] = []
    seen: set[str] = set()
    for p in out:
        key = str(p)
        if key not in seen and p.is_file():
            seen.add(key)
            deduped.append(p)
    return deduped


def probe_runtime() -> dict[str, Any]:
    venv = managed_venv_dir()
    pip_path = venv / ("Scripts/pip.exe" if os.name == "nt" else "bin/pip")
    setup_cmd = MANAGED_VENV_INSTALL_HINT.format(venv=venv, pip=pip_path)
    probe_code = (
        "import json, torch, numpy; "
        "import importlib.util as u; "
        "print(json.dumps({'torch': torch.__version__, "
        "'mps': bool(getattr(torch.backends, 'mps', None) and torch.backends.mps.is_available()), "
        "'cuda': bool(torch.cuda.is_available()), "
        "'videoseal': u.find_spec('videoseal') is not None}))"
    )
    for cand in discover_python_candidates():
        try:
            proc = subprocess.run(
                [str(cand), "-c", probe_code],
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                info = json.loads(proc.stdout.strip().splitlines()[-1])
                device = "mps" if info.get("mps") else ("cuda" if info.get("cuda") else "cpu")
                return {
                    "ready": True,
                    "python_path": str(cand),
                    "torch_version": info.get("torch"),
                    "mps": bool(info.get("mps")),
                    "cuda": bool(info.get("cuda")),
                    "device": device,
                    "has_videoseal": bool(info.get("videoseal")),
                    "setup_command": setup_cmd,
                }
        except (OSError, subprocess.SubprocessError, json.JSONDecodeError):
            continue
    return {
        "ready": False,
        "python_path": None,
        "torch_version": None,
        "mps": False,
        "cuda": False,
        "device": None,
        "has_videoseal": False,
        "setup_command": setup_cmd,
    }


def _weight_status(spec: ModelSpec, *, verify_hash: bool = False) -> tuple[str, str | None]:
    path = model_file_path(spec)
    if not path.is_file():
        return "not_downloaded", None
    try:
        size = path.stat().st_size
    except OSError:
        return "not_downloaded", None
    if size != spec.size_bytes:
        return "corrupt_mismatch", str(path)
    if verify_hash:
        digest = _compute_sha256(path)
        if digest != spec.sha256:
            return "corrupt_mismatch", str(path)
    else:
        mp = _manifest_path(spec)
        if mp.is_file():
            try:
                man = json.loads(mp.read_text(encoding="utf-8"))
                if man.get("sha256") != spec.sha256:
                    return "corrupt_mismatch", str(path)
            except (OSError, json.JSONDecodeError):
                pass
    return "cached_verified", str(path)


def list_models(*, verify_hash: bool = False) -> dict[str, Any]:
    rt = probe_runtime()
    items = []
    for spec in MODEL_REGISTRY:
        status, path = _weight_status(spec, verify_hash=verify_hash)
        items.append(
            {
                **asdict(spec),
                "weight_status": status,
                "local_path": path,
            }
        )
    return {
        "cache_dir": str(models_dir()),
        "runtime": rt,
        "models": items,
    }


def verify_models(model_id: str | None = None) -> dict[str, Any]:
    specs = [get_spec(model_id)] if model_id else list(MODEL_REGISTRY)
    results = []
    ok = True
    for spec in specs:
        status, path = _weight_status(spec, verify_hash=True)
        if status != "cached_verified":
            ok = False
        results.append({"id": spec.id, "weight_status": status, "local_path": path, "expected_sha256": spec.sha256})
    return {"ok": ok, "cache_dir": str(models_dir()), "results": results}


def check_models(model_id: str | None = None) -> dict[str, Any]:
    rt = probe_runtime()
    specs = [get_spec(model_id)] if model_id else list(MODEL_REGISTRY)
    items = []
    usable = bool(rt["ready"])
    for spec in specs:
        status, path = _weight_status(spec, verify_hash=True)
        item_ok = status == "cached_verified" and rt["ready"] and (
            not spec.requires_videoseal_pkg or rt["has_videoseal"]
        )
        if not item_ok:
            usable = False
        items.append({**asdict(spec), "weight_status": status, "local_path": path, "usable": item_ok})
    return {"ok": usable, "cache_dir": str(models_dir()), "runtime": rt, "models": items}


def remove_model(model_id: str) -> dict[str, Any]:
    spec = get_spec(model_id)
    target_dir = models_dir() / spec.id
    removed = False
    if target_dir.exists():
        shutil.rmtree(target_dir)
        removed = True
    return {"id": spec.id, "removed": removed, "path": str(target_dir)}


def download_model(
    model_id: str,
    *,
    force: bool = False,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    spec = get_spec(model_id)
    dest_dir = models_dir() / spec.id
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest = dest_dir / spec.filename
    part = dest_dir / f"{spec.filename}.part"

    if not force and dest.is_file() and dest.stat().st_size == spec.size_bytes:
        if _compute_sha256(dest) == spec.sha256:
            return {"id": spec.id, "local_path": str(dest), "size_bytes": spec.size_bytes, "sha256": spec.sha256, "already_cached": True}

    free_bytes = shutil.disk_usage(dest_dir).free
    required = int(spec.size_bytes * 2.2)
    if free_bytes < required:
        raise OSError(
            f"Insufficient disk space in {dest_dir}: need {required:,} B free, have {free_bytes:,} B"
        )

    t0 = time.perf_counter()
    h = hashlib.sha256()
    bytes_done = 0
    last_emit = 0.0
    req = urllib.request.Request(spec.url, headers={"User-Agent": "videoencode/0.1"})
    try:
        with urllib.request.urlopen(req, timeout=60) as resp, part.open("wb") as out:
            while chunk := resp.read(1024 * 1024):
                out.write(chunk)
                h.update(chunk)
                bytes_done += len(chunk)
                now = time.perf_counter()
                if progress_cb and (now - last_emit >= 0.2 or bytes_done >= spec.size_bytes):
                    pct = round(min(100.0, (bytes_done * 100.0) / max(1, spec.size_bytes)), 1)
                    elapsed = max(1e-6, now - t0)
                    progress_cb(
                        {
                            "phase": "downloading",
                            "message": f"Downloading {spec.id}",
                            "percent": pct,
                            "bytes_done": bytes_done,
                            "total_bytes": spec.size_bytes,
                            "elapsed_sec": round(elapsed, 3),
                            "throughput_bytes_per_sec": round(bytes_done / elapsed, 1),
                        }
                    )
                    last_emit = now
    except BaseException:
        part.unlink(missing_ok=True)
        raise

    digest = h.hexdigest()
    if bytes_done != spec.size_bytes or digest != spec.sha256:
        part.unlink(missing_ok=True)
        raise ValueError(
            f"Checksum/size mismatch for {spec.id}: expected {spec.sha256} ({spec.size_bytes} B), "
            f"got {digest} ({bytes_done} B)"
        )

    os.replace(part, dest)
    manifest = {
        "id": spec.id,
        "filename": spec.filename,
        "sha256": digest,
        "size_bytes": bytes_done,
        "license": spec.license,
        "downloaded_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    _manifest_path(spec).write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    return {
        "id": spec.id,
        "local_path": str(dest),
        "size_bytes": bytes_done,
        "sha256": digest,
        "already_cached": False,
    }

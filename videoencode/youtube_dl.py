"""yt-dlp integration for downloading and inspecting YouTube URLs directly."""

from __future__ import annotations

import re
import shutil
import subprocess
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

_URL_RE = re.compile(r"^https?://", re.IGNORECASE)
_PROGRESS_RE = re.compile(
    r"\[download\]\s+(?P<pct>\d+(?:\.\d+)?)%"
    r"(?:\s+of\s+~?(?P<size>\S+))?"
    r"(?:\s+at\s+(?P<speed>\S+))?"
    r"(?:\s+ETA\s+(?P<eta>\S+))?"
)


def is_url(value: str) -> bool:
    """Return True if value looks like an HTTP(S) URL."""
    return bool(_URL_RE.match(value.strip()))


def _require_yt_dlp() -> str:
    path = shutil.which("yt-dlp")
    if not path:
        raise RuntimeError(
            "Required tool 'yt-dlp' was not found on PATH. "
            "Install it with: brew install yt-dlp"
        )
    return path


def _emit(progress_cb: Callable[[dict[str, Any]], None] | None, event: dict[str, Any]) -> None:
    if progress_cb is not None:
        progress_cb(event)


def download_youtube_video(
    url: str,
    dest_dir: str | Path,
    *,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> tuple[Path, dict[str, Any]]:
    """Download the highest-quality video stream from a URL using yt-dlp.

    Returns (downloaded_file_path, info_dict).
    """
    yt_dlp = _require_yt_dlp()
    out_dir = Path(dest_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    output_template = str(out_dir / "%(id)s.%(ext)s")
    cmd = [
        yt_dlp,
        "--no-playlist",
        "--newline",
        "--progress",
        "-f",
        "bv*[height>=1080]/bv*/b",
        "-o",
        output_template,
        "--print",
        "after_move:filepath",
        url.strip(),
    ]

    t0 = time.perf_counter()
    _emit(
        progress_cb,
        {
            "phase": "downloading",
            "percent": 0.0,
            "elapsed_sec": 0.0,
            "message": "Fetching video from YouTube...",
        },
    )

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    assert proc.stdout is not None

    reported_paths: list[str] = []
    error_lines: list[str] = []
    last_emit = 0.0

    try:
        for raw_line in proc.stdout:
            line = raw_line.strip()
            if not line:
                continue

            match = _PROGRESS_RE.search(line)
            if match:
                now = time.monotonic()
                pct = float(match.group("pct"))
                if now - last_emit >= 0.15 or pct >= 100.0:
                    last_emit = now
                    msg = f"Downloading video... {pct:.1f}%"
                    speed = match.group("speed")
                    if speed and speed != "Unknown":
                        msg += f" ({speed})"
                    _emit(
                        progress_cb,
                        {
                            "phase": "downloading",
                            "percent": round(pct, 1),
                            "elapsed_sec": round(time.perf_counter() - t0, 3),
                            "message": msg,
                        },
                    )
                continue

            if line.startswith("ERROR:") or line.startswith("WARNING:"):
                error_lines.append(line)
                continue

            candidate = Path(line)
            if candidate.is_absolute():
                reported_paths.append(line)
    finally:
        proc.stdout.close()
        rc = proc.wait()

    if rc != 0:
        detail = "\n".join(error_lines[-5:]) if error_lines else f"exit code {rc}"
        raise RuntimeError(f"yt-dlp download failed ({rc}): {detail}")

    downloaded_path: Path | None = None
    for path_str in reversed(reported_paths):
        p = Path(path_str)
        if p.is_file():
            downloaded_path = p
            break

    if downloaded_path is None:
        files = [
            p for p in out_dir.iterdir()
            if p.is_file() and not p.name.endswith(".part") and not p.name.endswith(".ytdl")
        ]
        if files:
            downloaded_path = max(files, key=lambda p: p.stat().st_size)

    if downloaded_path is None:
        raise RuntimeError(f"yt-dlp finished but no downloaded file was found in {out_dir}")

    elapsed = time.perf_counter() - t0
    _emit(
        progress_cb,
        {
            "phase": "downloading",
            "percent": 100.0,
            "elapsed_sec": round(elapsed, 3),
            "message": f"Downloaded {downloaded_path.name}",
        },
    )

    return downloaded_path, {
        "url": url.strip(),
        "path": str(downloaded_path),
        "size_bytes": downloaded_path.stat().st_size,
        "elapsed_sec": elapsed,
    }

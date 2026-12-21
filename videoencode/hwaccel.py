"""macOS VideoToolbox hardware-accelerated FFmpeg encoding/decoding helpers."""

from __future__ import annotations

import os
import subprocess
import sys
from functools import lru_cache


def hwaccel_disabled() -> bool:
    """Return True when VIDEOENCODE_NO_HWACCEL disables hardware acceleration."""
    val = os.environ.get("VIDEOENCODE_NO_HWACCEL", "").strip().lower()
    return val not in ("", "0", "false")


@lru_cache(maxsize=4)
def detect_videotoolbox_encoders(ffmpeg: str) -> tuple[bool, bool]:
    """Return (has_h264_videotoolbox, has_hevc_videotoolbox) on macOS."""
    if sys.platform != "darwin":
        return (False, False)
    try:
        proc = subprocess.run(
            [ffmpeg, "-hide_banner", "-encoders"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return (False, False)
    if proc.returncode != 0:
        return (False, False)

    has_h264 = False
    has_hevc = False
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 2:
            if parts[1] == "h264_videotoolbox":
                has_h264 = True
            elif parts[1] == "hevc_videotoolbox":
                has_hevc = True
    return (has_h264, has_hevc)


@lru_cache(maxsize=4)
def detect_videotoolbox_hwaccel(ffmpeg: str) -> bool:
    """Return True if FFmpeg supports VideoToolbox hardware decoding on macOS."""
    if sys.platform != "darwin":
        return False
    try:
        proc = subprocess.run(
            [ffmpeg, "-hide_banner", "-hwaccels"],
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError:
        return False
    if proc.returncode != 0:
        return False
    return any(line.strip() == "videotoolbox" for line in proc.stdout.splitlines())


def crf_to_vt_quality(crf: int) -> int:
    """Map x264 CRF (0..51) to VideoToolbox -q:v (1..100, higher is better)."""
    return max(1, min(100, round(100.0 - crf * 1.4)))


def build_video_encode_args(ffmpeg: str, requested_vcodec: str, crf: int) -> list[str]:
    """Build FFmpeg video encoder flags, preferring macOS VideoToolbox when available."""
    disabled = hwaccel_disabled()
    has_h264_vt, has_hevc_vt = (False, False) if disabled else detect_videotoolbox_encoders(ffmpeg)

    if requested_vcodec in ("libx264", "h264_videotoolbox") and has_h264_vt and not disabled:
        return [
            "-c:v",
            "h264_videotoolbox",
            "-q:v",
            str(crf_to_vt_quality(crf)),
            "-allow_sw",
            "1",
        ]

    if requested_vcodec in ("hevc", "hevc_videotoolbox") and has_hevc_vt and not disabled:
        return [
            "-c:v",
            "hevc_videotoolbox",
            "-q:v",
            str(crf_to_vt_quality(crf)),
            "-tag:v",
            "hvc1",
            "-allow_sw",
            "1",
        ]

    if requested_vcodec in ("hevc", "hevc_videotoolbox"):
        return [
            "-c:v",
            "libx265",
            "-crf",
            str(crf),
            "-preset",
            "veryfast",
            "-tag:v",
            "hvc1",
        ]

    codec = "libx264" if requested_vcodec == "h264_videotoolbox" else requested_vcodec
    return [
        "-c:v",
        codec,
        "-crf",
        str(crf),
        "-preset",
        "veryfast",
    ]


def build_hwaccel_decode_args(ffmpeg: str) -> list[str]:
    """Build FFmpeg hardware decode flags when VideoToolbox is available and enabled."""
    if not hwaccel_disabled() and detect_videotoolbox_hwaccel(ffmpeg):
        return ["-hwaccel", "videotoolbox"]
    return []

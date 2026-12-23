"""Tier 2 neural steganography host wrapper and VS256 multi-segment framing.

Pure Python stdlib parity for offline VS256 framing, dark-flat luma safety gate,
and subprocess orchestration of the standalone PyTorch worker.
"""

from __future__ import annotations

import json
import math
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

from .hwaccel import (
    bt709_color_args,
    bt709_decode_color_args,
    build_hwaccel_decode_args,
    build_video_encode_args,
)
from .models import get_spec, model_file_path, probe_runtime
from .presets import EncodeConfig
from .rs_codec import rs_32_20_decode, rs_32_20_encode
from .stego_envelope import (
    atomic_write_bytes,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from .stego_sei import _probe_cover

VS256_MAGIC = b"VN"
VS256_VER_FLAGS = 1
VS256_PAYLOAD_PER_SEG = 12
VS256_DATA_BYTES = 20
VS256_SEG_BYTES = 32
VS256_MAX_PAYLOAD_BYTES = 255 * VS256_PAYLOAD_PER_SEG
VS256_DEFAULT_SEG_FRAMES = 12
VS256_DEFAULT_STEP_SIZE = 2
VS256_DEFAULT_SCALING_W = 0.20

_WORKER_SRC = Path(__file__).resolve().parent.parent / "rust" / "videoencode-core" / "src" / "stego_neural_worker.py"


def crc16_ccitt(data: bytes | bytearray) -> int:
    crc = 0xFFFF
    for b in data:
        crc ^= b << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if (crc & 0x8000) else (crc << 1) & 0xFFFF
    return crc


def vs256_encode_segment(payload: bytes, pkt_idx: int, total_pkts: int) -> bytes:
    if len(payload) > VS256_PAYLOAD_PER_SEG:
        raise ValueError(f"VS256 segment payload too large: {len(payload)} > {VS256_PAYLOAD_PER_SEG}")
    data = bytearray(VS256_DATA_BYTES)
    data[0:2] = VS256_MAGIC
    data[2] = VS256_VER_FLAGS
    data[3] = pkt_idx
    data[4] = total_pkts
    data[5] = len(payload)
    data[6 : 6 + len(payload)] = payload
    crc = crc16_ccitt(data[0:18])
    data[18] = crc & 0xFF
    data[19] = (crc >> 8) & 0xFF
    return rs_32_20_encode(bytes(data))


def vs256_decode_segment(raw32: bytes) -> tuple[int, int, bytes, int] | None:
    if len(raw32) != 32:
        return None
    try:
        data, fixed = rs_32_20_decode(raw32)
    except ValueError:
        return None
    if data[0:2] != VS256_MAGIC or data[2] != VS256_VER_FLAGS:
        return None
    pkt_idx, total_pkts, plen = data[3], data[4], data[5]
    if total_pkts == 0 or pkt_idx >= total_pkts or plen > VS256_PAYLOAD_PER_SEG:
        return None
    expected_crc = data[18] | (data[19] << 8)
    if crc16_ccitt(data[0:18]) != expected_crc:
        return None
    return pkt_idx, total_pkts, bytes(data[6 : 6 + plen]), fixed


def vs256_packetize(blob: bytes) -> list[bytes]:
    if not blob:
        raise ValueError("Cannot packetize empty VS256 payload")
    if len(blob) > VS256_MAX_PAYLOAD_BYTES:
        raise ValueError(
            f"Payload ({len(blob)} B) exceeds VS256 maximum ({VS256_MAX_PAYLOAD_BYTES} B)."
        )
    total = math.ceil(len(blob) / VS256_PAYLOAD_PER_SEG)
    return [
        vs256_encode_segment(
            blob[i * VS256_PAYLOAD_PER_SEG : (i + 1) * VS256_PAYLOAD_PER_SEG],
            i,
            total,
        )
        for i in range(total)
    ]


def apply_dark_flat_luma_gate(y_orig: bytes | bytearray, y_nn: bytearray, width: int, height: int) -> None:
    cols, rows = width // 8, height // 8
    for br in range(rows):
        for bc in range(cols):
            base = br * 8 * width + bc * 8
            mn, sy, grad = 255, 0, 0
            for r in range(8):
                ro = base + r * width
                for c in range(8):
                    px = y_orig[ro + c]
                    if px < mn:
                        mn = px
                    sy += px
                    if c > 0:
                        grad += abs(px - y_orig[ro + c - 1])
                    if r > 0:
                        grad += abs(px - y_orig[ro - width + c])
            mean_y = sy / 64.0
            e_intra = grad / 56.0
            if mean_y <= 24.0 or mn < 32 or (mean_y <= 34.0 and e_intra < 4.0):
                for r in range(8):
                    ro = base + r * width
                    y_nn[ro : ro + 8] = y_orig[ro : ro + 8]
            elif mean_y < 48.0:
                gain = (mean_y - 32.0) / 16.0
                for r in range(8):
                    ro = base + r * width
                    for c in range(8):
                        o = y_orig[ro + c]
                        v = round(o + (y_nn[ro + c] - o) * gain)
                        y_nn[ro + c] = max(16, min(235, v))


def _model_id_for_mode(mode: str) -> str:
    return "pixelseal" if mode == "stego-pixelseal" else "videoseal-1.0"


def _require_model_and_runtime(mode: str) -> tuple[str, str, str]:
    mid = _model_id_for_mode(mode)
    spec = get_spec(mid)
    mp = model_file_path(spec)
    if not mp.is_file():
        raise ValueError(f"Model {mid!r} is not downloaded. Run `videoencode models download {mid}` first.")
    rt = probe_runtime()
    if not rt["ready"]:
        raise ValueError(f"PyTorch runtime not found for {mode}. Setup command:\n{rt['setup_command']}")
    if spec.requires_videoseal_pkg and not rt["has_videoseal"]:
        raise ValueError("PixelSeal requires the `videoseal` Python package in your PyTorch environment.")
    return mid, str(mp), str(rt["python_path"])


def _stream_info(info: dict[str, Any], mode: str) -> dict[str, Any]:
    v_fb = VS256_PAYLOAD_PER_SEG // VS256_DEFAULT_SEG_FRAMES
    return {
        **info,
        "v_frame_bytes": v_fb,
        "a_frame_bytes": 0, "pcm_fmt": "s16le",
        "frame_capacity_bytes": v_fb,
        "mode": mode,
    }


def encode_neural_file(
    input_path: str | Path | None,
    cover_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    *,
    text_data: str | None = None,
    text_filename: str | None = None,
    password: str | None = None,
    keyfile: str | Path | None = None,
    crf: int | None = None,
    progress_cb=None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    cover_p, out_p = Path(cover_path), Path(output_path)
    info = _probe_cover(cover_p)
    width, height, fps = int(info["width"]), int(info["height"]), max(1, int(info["fps"]))
    resolved_crf = config.crf if crf is None else crf

    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        in_p = Path(input_path)  # type: ignore[arg-type]
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)

    env_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    segs = vs256_packetize(env_blob)
    est_frames = int((info.get("duration_sec") or 0.0) * fps)
    needed = len(segs) * VS256_DEFAULT_SEG_FRAMES
    if est_frames < needed:
        raise ValueError(
            f"Cover video too short for VS256 neural embedding: need >= {needed} frames ({needed / fps:.1f}s @ {fps} fps)."
        )

    mid, mpath, py_exe = _require_model_and_runtime(config.mode)
    y_sz = width * height
    uv_sz = (width // 2) * (height // 2)
    frame_sz = y_sz + uv_sz * 2

    with tempfile.TemporaryDirectory(prefix="videoencode_neural_") as td:
        in_yuv = Path(td) / "in.yuv"
        out_yuv = Path(td) / "out.yuv"
        subprocess.run(
            [ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
             "-i", str(cover_p), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
             *bt709_decode_color_args(), str(in_yuv)],
            check=True,
        )
        total_frames = in_yuv.stat().st_size // frame_sz
        if total_frames < needed:
            raise ValueError(f"Cover video too short: {total_frames}/{needed} frames.")
        subprocess.run(
            [py_exe, str(_WORKER_SRC), "--mode", "embed", "--model-id", mid, "--model-path", mpath,
             "--input-yuv", str(in_yuv), "--output-yuv", str(out_yuv),
             "--width", str(width), "--height", str(height), "--frames", str(total_frames),
             "--seg-frames", str(VS256_DEFAULT_SEG_FRAMES), "--step-size", str(VS256_DEFAULT_STEP_SIZE),
             "--scaling-w", str(VS256_DEFAULT_SCALING_W),
             "--segments-hex", ",".join(s.hex() for s in segs)],
            check=True,
        )
        out_p.parent.mkdir(parents=True, exist_ok=True)
        w_proc = subprocess.Popen(
            [ffmpeg, "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "yuv420p",
             "-s", f"{width}x{height}", "-r", str(fps), "-color_range", "tv", "-colorspace", "bt709",
             "-i", "pipe:0", "-i", str(cover_p), "-map", "0:v:0", "-map", "1:a?",
             *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf), *bt709_color_args(),
             "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p)],
            stdin=subprocess.PIPE,
        )
        assert w_proc.stdin is not None
        with in_yuv.open("rb") as f_orig, out_yuv.open("rb") as f_nn:
            for _ in range(total_frames):
                ob = f_orig.read(frame_sz)
                nb = bytearray(f_nn.read(frame_sz))
                if len(ob) < frame_sz or len(nb) < frame_sz:
                    break
                apply_dark_flat_luma_gate(ob[:y_sz], nb, width, height)
                w_proc.stdin.write(nb)
        w_proc.stdin.close()
        w_proc.wait()
        if w_proc.returncode != 0:
            raise RuntimeError("FFmpeg encode failed during neural stego encode")

    dur = total_frames / fps
    nbps = (env_meta["envelope_size"] * 8.0) / max(1e-6, dur)
    return {
        "input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
        "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": total_frames, "duration_sec": dur, "video_payload_bytes": env_meta["envelope_size"],
        "audio_payload_bytes": 0, "video_bps": nbps, "audio_bps": 0.0, "total_bps": nbps,
        "elapsed_sec": time.perf_counter() - t0, "stego_mode": config.mode,
        "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"], "unique_payload_frames": len(segs),
        "embedded_frames": len(segs) * VS256_DEFAULT_SEG_FRAMES, "repeats": 1, "crf": resolved_crf,
    }


def _collect_neural_blob(video_path: Path, mode: str, stream_info=None):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    mid, mpath, py_exe = _require_model_and_runtime(mode)
    w, h = int(info["width"]), int(info["height"])
    frame_sz = w * h + (w // 2) * (h // 2) * 2
    with tempfile.TemporaryDirectory(prefix="videoencode_neural_dec_") as td:
        in_yuv = Path(td) / "in.yuv"
        subprocess.run(
            [ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
             "-i", str(video_path), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
             *bt709_decode_color_args(), str(in_yuv)],
            check=True,
        )
        total_frames = in_yuv.stat().st_size // frame_sz
        proc = subprocess.run(
            [py_exe, str(_WORKER_SRC), "--mode", "detect", "--model-id", mid, "--model-path", mpath,
             "--input-yuv", str(in_yuv), "--width", str(w), "--height", str(h),
             "--frames", str(total_frames), "--seg-frames", str(VS256_DEFAULT_SEG_FRAMES)],
            capture_output=True, text=True, check=True,
        )
    data = json.loads(proc.stdout.strip().splitlines()[-1])
    found: dict[int, bytes] = {}
    expected: int | None = None
    rs_fixed = 0
    for hs in data.get("candidates_hex", []):
        seg = vs256_decode_segment(bytes.fromhex(hs))
        if seg is not None:
            pi, tp, pay, fx = seg
            expected = tp
            if pi not in found:
                found[pi] = pay
                rs_fixed += fx
    if expected is None or len(found) < expected:
        raise ValueError(f"No valid {mode} VS256 payload found in video")
    return b"".join(found[i] for i in range(expected)), info, total_frames, rs_fixed


def inspect_neural_video(video_path: str | Path, mode: str, *, password=None, keyfile=None, stream_info=None) -> dict[str, Any]:
    blob, info, _, _ = _collect_neural_blob(Path(video_path), mode, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, mode), "envelope": env, "stego_mode": mode}


def decode_neural_video(video_path: str | Path, mode: str, output_path: str | Path | None = None, *, force: bool = False, password=None, keyfile=None, stream_info=None, progress_cb=None) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, info, frames_read, rs_fixed = _collect_neural_blob(vp, mode, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe if output_path is None else (Path(output_path) / safe if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex, "frames_read": frames_read,
        "elapsed_sec": time.perf_counter() - t0, "filename": safe, "stream": _stream_info(info, mode),
        "rs_corrected_bytes": rs_fixed, "duplicate_frames_skipped": 0, "corrupt_frames_skipped": 0,
        "stego_mode": mode, "encrypted": env.is_encrypted, "compression": env.compression,
        "stored_size": env.stored_size, "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

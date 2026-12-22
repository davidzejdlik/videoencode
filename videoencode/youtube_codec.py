"""YouTube-resilient luma macroblock video encoder, inspector, and decoder.

Accounts for YouTube's lossy H.264/VP9/AV1 re-encoding, 4:2:0 chroma subsampling,
macroblock deblocking/ringing, metadata stripping, minimum duration enforcement,
and dropped/duplicated frames using:
  - Luma-only (Y channel) B×B block modulation (Y=16/235, U=V=128)
  - Inner 4-pixel center sampling on decode
  - Byte-interleaved Reed-Solomon RS(255, k) forward error correction
  - Self-describing per-frame headers with CRC32 and deduplication
"""

from __future__ import annotations

import hashlib
import json
import math
import shutil
import struct
import subprocess
import threading
import time
import zlib
from collections.abc import Callable
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from typing import Any, BinaryIO

from .hwaccel import build_hwaccel_decode_args, build_video_encode_args
from .presets import EncodeConfig
from .protocol import PayloadHeader, compute_file_sha256, pack_header, unpack_header
from .rs_codec import RSUncorrectableError, rs_decode_block, rs_encode_block

YT_FRAME_MAGIC = b"VYTB"
YT_FRAME_VERSION = 1
YT_FRAME_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
YT_FRAME_HDR_SIZE = YT_FRAME_HDR_STRUCT.size  # 22 bytes

_LUMA_LOW = 16
_LUMA_HIGH = 235
_CENTER_SUM_THRESHOLD = 502  # 4 * 125.5

# (width, height, block_size, rs_nsym)
YT_KNOWN_PROFILES: tuple[tuple[int, int, int, int], ...] = (
    (1920, 1080, 8, 32),   # youtube
    (3840, 2160, 8, 32),   # youtube-4k
    (1920, 1080, 16, 64),  # youtube-safe
)

_ROW_LUT_CACHE: dict[int, tuple[bytes, ...]] = {}
_UV_PLANE_CACHE: dict[tuple[int, int], bytes] = {}


@dataclass(frozen=True)
class YTProfile:
    width: int
    height: int
    block_size: int
    rs_nsym: int

    @property
    def cols(self) -> int:
        return self.width // self.block_size

    @property
    def rows(self) -> int:
        return self.height // self.block_size

    @property
    def total_bytes(self) -> int:
        return (self.cols * self.rows) // 8

    @property
    def num_codewords(self) -> int:
        return self.total_bytes // 255

    @property
    def data_per_cw(self) -> int:
        return 255 - self.rs_nsym

    @property
    def rs_data_bytes(self) -> int:
        return self.num_codewords * self.data_per_cw

    @property
    def payload_cap(self) -> int:
        return self.rs_data_bytes - YT_FRAME_HDR_SIZE

    @property
    def rs_total_bytes(self) -> int:
        return self.num_codewords * 255


@dataclass(frozen=True)
class YTFramePacket:
    block_size: int
    rs_nsym: int
    flags: int
    frame_idx: int
    total_frames: int
    payload: bytes
    rs_corrected_bytes: int


def _require_tool(name: str) -> str:
    path = shutil.which(name)
    if not path:
        raise RuntimeError(f"Required tool {name!r} was not found on PATH")
    return path


def _emit_progress(
    progress_cb: Callable[[dict[str, Any]], None] | None,
    event: dict[str, Any],
) -> None:
    if progress_cb is not None:
        progress_cb(event)


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    if n <= 0:
        return b""
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = stream.read(remaining)
        if not chunk:
            break
        chunks.append(chunk)
        remaining -= len(chunk)
    if len(chunks) == 1:
        return chunks[0]
    return b"".join(chunks)


def _get_row_lut(block_size: int) -> tuple[bytes, ...]:
    lut = _ROW_LUT_CACHE.get(block_size)
    if lut is None:
        low_block = bytes([_LUMA_LOW]) * block_size
        high_block = bytes([_LUMA_HIGH]) * block_size
        lut = tuple(
            b"".join(high_block if (val & (1 << bit)) else low_block for bit in range(7, -1, -1))
            for val in range(256)
        )
        _ROW_LUT_CACHE[block_size] = lut
    return lut


def _get_uv_plane(width: int, height: int) -> bytes:
    key = (width, height)
    uv = _UV_PLANE_CACHE.get(key)
    if uv is None:
        uv_size = (width // 2) * (height // 2) * 2
        uv = bytes([128]) * uv_size
        _UV_PLANE_CACHE[key] = uv
    return uv


def _bytes_to_yuv420_frame(data: bytes, profile: YTProfile) -> bytes:
    """Render raw interleaved codeword bytes as a luma-only YUV420p frame."""
    width = profile.width
    height = profile.height
    bs = profile.block_size
    cols = profile.cols
    rows = profile.rows

    expected_bits = cols * rows
    padded = data
    needed_bytes = (expected_bits + 7) // 8
    if len(padded) < needed_bytes:
        padded = padded + bytes(needed_bytes - len(padded))

    lut = _get_row_lut(bs)
    row_pad = bytes([_LUMA_LOW]) * (width - cols * bs)
    bottom_pad = bytes([_LUMA_LOW]) * ((height - rows * bs) * width)
    y_parts: list[bytes] = []

    if cols % 8 == 0:
        row_bytes = cols // 8
        for r in range(rows):
            start = r * row_bytes
            chunk = padded[start : start + row_bytes]
            line = b"".join(lut[b] for b in chunk)
            if row_pad:
                line += row_pad
            y_parts.append(line * bs)
    else:
        low_block = bytes([_LUMA_LOW]) * bs
        high_block = bytes([_LUMA_HIGH]) * bs
        bit_idx = 0
        for _r in range(rows):
            row_chunks = []
            for _c in range(cols):
                byte_val = padded[bit_idx >> 3]
                bit = (byte_val >> (7 - (bit_idx & 7))) & 1
                row_chunks.append(high_block if bit else low_block)
                bit_idx += 1
            line = b"".join(row_chunks)
            if row_pad:
                line += row_pad
            y_parts.append(line * bs)

    if bottom_pad:
        y_parts.append(bottom_pad)

    return b"".join(y_parts) + _get_uv_plane(width, height)


def _y_plane_to_bytes(y_plane: bytes, profile: YTProfile) -> bytes:
    """Sample inner 4 center pixels of each B×B block and pack MSB-first bytes."""
    width = profile.width
    bs = profile.block_size
    cols = profile.cols
    rows = profile.rows
    total_bytes = profile.total_bytes
    max_bits = total_bytes * 8

    half = bs // 2
    x_off = half - 1
    y_off0 = half - 1
    grid_w = cols * bs
    thresh = _CENTER_SUM_THRESHOLD

    if cols % 8 == 0:
        row_bytes = cols // 8
        out = bytearray(total_bytes)
        out_idx = 0
        for r in range(rows):
            base0 = (r * bs + y_off0) * width
            base1 = base0 + width
            row0 = y_plane[base0 : base0 + grid_w]
            row1 = y_plane[base1 : base1 + grid_w]
            p00 = row0[x_off::bs]
            p01 = row0[x_off + 1 :: bs]
            p10 = row1[x_off::bs]
            p11 = row1[x_off + 1 :: bs]
            for rb in range(row_bytes):
                if out_idx >= total_bytes:
                    return bytes(out)
                c = rb * 8
                b = 0
                if p00[c] + p01[c] + p10[c] + p11[c] >= thresh:
                    b |= 0x80
                if p00[c + 1] + p01[c + 1] + p10[c + 1] + p11[c + 1] >= thresh:
                    b |= 0x40
                if p00[c + 2] + p01[c + 2] + p10[c + 2] + p11[c + 2] >= thresh:
                    b |= 0x20
                if p00[c + 3] + p01[c + 3] + p10[c + 3] + p11[c + 3] >= thresh:
                    b |= 0x10
                if p00[c + 4] + p01[c + 4] + p10[c + 4] + p11[c + 4] >= thresh:
                    b |= 0x08
                if p00[c + 5] + p01[c + 5] + p10[c + 5] + p11[c + 5] >= thresh:
                    b |= 0x04
                if p00[c + 6] + p01[c + 6] + p10[c + 6] + p11[c + 6] >= thresh:
                    b |= 0x02
                if p00[c + 7] + p01[c + 7] + p10[c + 7] + p11[c + 7] >= thresh:
                    b |= 0x01
                out[out_idx] = b
                out_idx += 1
        return bytes(out)

    bits = bytearray(rows * cols)
    pos = 0
    for r in range(rows):
        base0 = (r * bs + y_off0) * width
        base1 = base0 + width
        row0 = y_plane[base0 : base0 + grid_w]
        row1 = y_plane[base1 : base1 + grid_w]
        p00 = row0[x_off::bs]
        p01 = row0[x_off + 1 :: bs]
        p10 = row1[x_off::bs]
        p11 = row1[x_off + 1 :: bs]
        for c in range(cols):
            if p00[c] + p01[c] + p10[c] + p11[c] >= thresh:
                bits[pos] = 1
            pos += 1
            if pos >= max_bits:
                break
        if pos >= max_bits:
            break

    out = bytearray(total_bytes)
    for i in range(total_bytes):
        off = i * 8
        out[i] = (
            (bits[off] << 7)
            | (bits[off + 1] << 6)
            | (bits[off + 2] << 5)
            | (bits[off + 3] << 4)
            | (bits[off + 4] << 3)
            | (bits[off + 5] << 2)
            | (bits[off + 6] << 1)
            | bits[off + 7]
        )
    return bytes(out)


def _encode_frame_packet(
    payload: bytes,
    frame_idx: int,
    total_frames: int,
    profile: YTProfile,
) -> bytes:
    if len(payload) > profile.payload_cap:
        raise ValueError(
            f"Frame payload ({len(payload)} B) exceeds capacity ({profile.payload_cap} B)"
        )
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = YT_FRAME_HDR_STRUCT.pack(
        YT_FRAME_MAGIC,
        YT_FRAME_VERSION,
        profile.block_size,
        profile.rs_nsym,
        0,  # flags
        frame_idx,
        total_frames,
        len(payload),
        crc,
    )
    rs_data = hdr + payload
    if len(rs_data) < profile.rs_data_bytes:
        rs_data += bytes(profile.rs_data_bytes - len(rs_data))

    num_cw = profile.num_codewords
    k = profile.data_per_cw
    nsym = profile.rs_nsym
    codewords = [
        rs_encode_block(rs_data[i * k : (i + 1) * k], nsym)
        for i in range(num_cw)
    ]

    # Byte-interleave codewords across the frame to spread burst/2D errors
    interleaved = bytearray(num_cw * 255)
    for j, cw in enumerate(codewords):
        interleaved[j::num_cw] = cw
    return bytes(interleaved)


def _decode_frame_packet(raw_bytes: bytes, profile: YTProfile) -> YTFramePacket:
    num_cw = profile.num_codewords
    nsym = profile.rs_nsym
    rs_total = num_cw * 255
    if len(raw_bytes) < rs_total:
        raise RSUncorrectableError(
            f"Frame bytes too short: got {len(raw_bytes)}, need {rs_total}"
        )

    data_chunks: list[bytes] = []
    total_corrected = 0
    for j in range(num_cw):
        cw = raw_bytes[j:rs_total:num_cw]
        decoded, corrected = rs_decode_block(cw, nsym)
        data_chunks.append(decoded)
        total_corrected += corrected

    rs_data = b"".join(data_chunks)
    magic, version, block_size, hdr_nsym, flags, frame_idx, total_frames, payload_len, expected_crc = (
        YT_FRAME_HDR_STRUCT.unpack_from(rs_data, 0)
    )
    if magic != YT_FRAME_MAGIC:
        raise ValueError(f"Bad YouTube frame magic: {magic!r}")
    if version != YT_FRAME_VERSION:
        raise ValueError(f"Unsupported YouTube frame version: {version}")
    if block_size != profile.block_size or hdr_nsym != profile.rs_nsym:
        raise ValueError(
            f"Frame profile mismatch: block={block_size}, nsym={hdr_nsym}"
        )
    if total_frames == 0 or frame_idx >= total_frames:
        raise ValueError(f"Invalid frame index {frame_idx}/{total_frames}")
    if payload_len > profile.payload_cap:
        raise ValueError(
            f"Frame payload_len ({payload_len}) exceeds capacity ({profile.payload_cap})"
        )

    payload = rs_data[YT_FRAME_HDR_SIZE : YT_FRAME_HDR_SIZE + payload_len]
    actual_crc = zlib.crc32(payload) & 0xFFFFFFFF
    if actual_crc != expected_crc:
        raise ValueError(
            f"Frame {frame_idx} CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )

    return YTFramePacket(
        block_size=block_size,
        rs_nsym=hdr_nsym,
        flags=flags,
        frame_idx=frame_idx,
        total_frames=total_frames,
        payload=payload,
        rs_corrected_bytes=total_corrected,
    )


def _format_rate_fps(rate_str: str | None) -> int:
    if not rate_str:
        return 30
    try:
        frac = Fraction(rate_str)
        if frac.denominator == 1:
            return frac.numerator
        return max(1, round(float(frac)))
    except (ValueError, ZeroDivisionError):
        return 30


def _probe_basic_video(video_path: Path) -> dict[str, Any]:
    ffprobe = _require_tool("ffprobe")
    if not video_path.is_file():
        raise FileNotFoundError(f"Video file not found: {video_path}")
    cmd = [
        ffprobe,
        "-v",
        "error",
        "-show_format",
        "-show_streams",
        "-of",
        "json",
        str(video_path),
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(f"ffprobe failed (exit {res.returncode}): {res.stderr.strip()}")
    data = json.loads(res.stdout)
    streams = data.get("streams", [])
    fmt = data.get("format", {})
    v_stream = next((s for s in streams if s.get("codec_type") == "video"), None)
    if v_stream is None:
        raise ValueError(f"No video stream found in {video_path}")
    a_stream = next((s for s in streams if s.get("codec_type") == "audio"), None)
    return {
        "video_path": str(video_path),
        "container": fmt.get("format_name"),
        "file_size_bytes": int(fmt.get("size", video_path.stat().st_size)),
        "duration_sec": float(fmt["duration"]) if fmt.get("duration") is not None else None,
        "width": int(v_stream["width"]),
        "height": int(v_stream["height"]),
        "fps": _format_rate_fps(v_stream.get("r_frame_rate") or v_stream.get("avg_frame_rate")),
        "pix_fmt": str(v_stream.get("pix_fmt", "yuv420p")),
        "vcodec": v_stream.get("codec_name"),
        "sample_rate": int(a_stream["sample_rate"]) if a_stream and a_stream.get("sample_rate") else 0,
        "channels": int(a_stream["channels"]) if a_stream and a_stream.get("channels") else 0,
        "acodec": str(a_stream.get("codec_name", "")) if a_stream else "",
        "tags": fmt.get("tags") or {},
        "v_tags": v_stream.get("tags") or {},
    }


def _open_y_reader(
    ffmpeg: str,
    video_path: Path,
    src_w: int,
    src_h: int,
    target_w: int,
    target_h: int,
) -> subprocess.Popen[bytes]:
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        *build_hwaccel_decode_args(ffmpeg),
        "-i",
        str(video_path),
        "-map",
        "0:v:0",
    ]
    if src_w != target_w or src_h != target_h:
        cmd.extend(["-vf", f"extractplanes=y,scale={target_w}:{target_h}:flags=bilinear"])
    else:
        cmd.extend(["-vf", "extractplanes=y"])
    cmd.extend(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=1024 * 1024)


def _terminate_proc(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None:
        return
    for pipe in (proc.stdout, proc.stderr):
        if pipe is not None and not pipe.closed:
            try:
                pipe.close()
            except OSError:
                pass
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)


def _write_all(stream: BinaryIO, data: bytes) -> None:
    mv = memoryview(data)
    written = 0
    total = len(mv)
    while written < total:
        n = stream.write(mv[written:])
        if n is None or n == 0:
            raise BrokenPipeError("FFmpeg stdin closed unexpectedly")
        written += n


def encode_youtube_file(
    input_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Encode a file into a YouTube-resilient H.264 MP4 with RS FEC + luma blocks."""
    config.validate()
    if config.mode != "youtube":
        raise ValueError(f"Expected youtube mode config, got {config.mode!r}")

    ffmpeg = _require_tool("ffmpeg")
    in_path = Path(input_path)
    out_path = Path(output_path)
    if not in_path.is_file():
        raise FileNotFoundError(f"Input file not found: {in_path}")
    out_path.parent.mkdir(parents=True, exist_ok=True)

    profile = YTProfile(
        width=config.width,
        height=config.height,
        block_size=config.block_size,
        rs_nsym=config.rs_nsym,
    )

    t0 = time.perf_counter()

    def _on_hash(done: int, total: int) -> None:
        pct = 10.0 * (done / total) if total > 0 else 10.0
        _emit_progress(
            progress_cb,
            {
                "phase": "hashing",
                "bytes_done": done,
                "total_bytes": total,
                "percent": round(pct, 1),
                "elapsed_sec": round(time.perf_counter() - t0, 3),
                "message": "Hashing input (SHA-256)...",
            },
        )

    file_size, sha256_digest = compute_file_sha256(
        in_path, progress_cb=_on_hash if progress_cb else None
    )
    payload_cap = profile.payload_cap
    header = pack_header(
        file_size=file_size,
        v_frame_bytes=payload_cap,
        a_frame_bytes=0,
        sha256=sha256_digest,
        filename=in_path.name,
    )

    total_stream_bytes = len(header) + file_size
    unique_frames = max(1, math.ceil(total_stream_bytes / payload_cap))
    total_output_frames = max(unique_frames, config.min_frames)

    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
        f"{config.width}x{config.height}",
        "-r",
        str(config.fps),
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
        f"anullsrc=channel_layout=stereo:sample_rate={config.sample_rate}",
        "-shortest",
        *build_video_encode_args(ffmpeg, config.vcodec, config.crf or 18),
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-c:a",
        config.acodec,
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-y",
        str(out_path),
    ]

    stderr_chunks: list[bytes] = []
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
    )
    assert proc.stdin is not None

    def _drain_stderr(stream: BinaryIO | None) -> None:
        if stream is None:
            return
        while True:
            data = stream.read(65536)
            if not data:
                break
            stderr_chunks.append(data)

    t_err = threading.Thread(target=_drain_stderr, args=(proc.stderr,), daemon=True)
    t_err.start()

    frames_written = 0
    bytes_read = 0
    t_enc_start = time.perf_counter()
    last_emit = 0.0
    stream_error: BaseException | None = None
    # Cache rendered frames only when we need cyclic repeats for min_frames
    cached_yuv_frames: list[bytes] | None = [] if unique_frames < config.min_frames else None

    def _emit_encode(force: bool = False) -> None:
        nonlocal last_emit
        if progress_cb is None:
            return
        now = time.monotonic()
        if not force and (now - last_emit < 0.1):
            return
        last_emit = now
        elapsed = time.perf_counter() - t0
        enc_elapsed = max(1e-6, time.perf_counter() - t_enc_start)
        frac = frames_written / total_output_frames
        pct = 10.0 + 85.0 * min(1.0, frac)
        _emit_progress(
            progress_cb,
            {
                "phase": "encoding",
                "frame": frames_written,
                "total_frames": total_output_frames,
                "bytes_done": bytes_read,
                "total_bytes": file_size,
                "percent": round(pct, 1),
                "elapsed_sec": round(elapsed, 3),
                "throughput_bytes_per_sec": round(bytes_read / enc_elapsed, 1),
                "message": f"Encoding YouTube frame {frames_written}/{total_output_frames}",
            },
        )

    try:
        with open(in_path, "rb") as src:
            for idx in range(unique_frames):
                if idx == 0:
                    take = max(0, payload_cap - len(header))
                    chunk = _read_exact(src, take)
                    bytes_read += len(chunk)
                    payload = header + chunk
                else:
                    chunk = _read_exact(src, payload_cap)
                    bytes_read += len(chunk)
                    payload = chunk

                interleaved = _encode_frame_packet(payload, idx, unique_frames, profile)
                yuv_frame = _bytes_to_yuv420_frame(interleaved, profile)
                if cached_yuv_frames is not None:
                    cached_yuv_frames.append(yuv_frame)
                _write_all(proc.stdin, yuv_frame)
                frames_written += 1
                _emit_encode(force=(idx == 0 or frames_written >= total_output_frames))

        if cached_yuv_frames:
            while frames_written < total_output_frames:
                repeat_frame = cached_yuv_frames[frames_written % len(cached_yuv_frames)]
                _write_all(proc.stdin, repeat_frame)
                frames_written += 1
                _emit_encode(force=(frames_written >= total_output_frames))
    except BaseException as exc:
        stream_error = exc
    finally:
        if stream_error is None:
            _emit_progress(
                progress_cb,
                {
                    "phase": "finalizing",
                    "frame": frames_written,
                    "total_frames": total_output_frames,
                    "bytes_done": bytes_read,
                    "total_bytes": file_size,
                    "percent": 98.0,
                    "elapsed_sec": round(time.perf_counter() - t0, 3),
                    "message": "Finalizing MP4 container...",
                },
            )
        try:
            proc.stdin.close()
        except OSError:
            pass
        rc = proc.wait()
        t_err.join()
        if proc.stderr is not None and not proc.stderr.closed:
            proc.stderr.close()

    stderr_text = b"".join(stderr_chunks).decode("utf-8", errors="replace").strip()
    if stream_error is not None:
        raise RuntimeError(f"YouTube encode failed while piping frames: {stream_error}\n{stderr_text}")
    if rc != 0:
        raise RuntimeError(f"ffmpeg YouTube encode exited with code {rc}: {stderr_text}")

    elapsed = time.perf_counter() - t0
    output_size = out_path.stat().st_size
    duration_sec = frames_written / config.fps
    total_bps = config.total_bytes_per_sec * 8

    return {
        "input_path": str(in_path),
        "output_path": str(out_path),
        "input_size": file_size,
        "output_size": output_size,
        "sha256_hex": sha256_digest.hex(),
        "header_bytes": len(header),
        "frames": frames_written,
        "duration_sec": duration_sec,
        "video_payload_bytes": file_size,
        "audio_payload_bytes": 0,
        "video_bps": total_bps,
        "audio_bps": 0,
        "total_bps": total_bps,
        "elapsed_sec": elapsed,
        "config": config,
    }


def _candidate_groups(src_w: int, src_h: int) -> list[tuple[tuple[int, int], list[YTProfile]]]:
    profiles = [YTProfile(w, h, bs, nsym) for (w, h, bs, nsym) in YT_KNOWN_PROFILES]
    groups: dict[tuple[int, int], list[YTProfile]] = {}
    for p in profiles:
        groups.setdefault((p.width, p.height), []).append(p)

    # Prefer exact-resolution match first (zero scaling), then 1080p, then 4K.
    ordered_dims: list[tuple[int, int]] = []
    if (src_w, src_h) in groups:
        ordered_dims.append((src_w, src_h))
    for dim in sorted(groups.keys(), key=lambda d: d[0] * d[1]):
        if dim not in ordered_dims:
            ordered_dims.append(dim)
    return [(dim, groups[dim]) for dim in ordered_dims]


def _detect_and_open_youtube(
    video_path: Path,
    *,
    max_probe_frames: int = 10,
    stream_info: dict[str, Any] | None = None,
) -> tuple[YTProfile, YTFramePacket, dict[str, Any], subprocess.Popen[bytes], int]:
    """Detect the YouTube profile from a Y-only pipe and return (profile, packet, info, proc, skipped_frames)."""
    ffmpeg = _require_tool("ffmpeg")
    info = stream_info if stream_info is not None else _probe_basic_video(video_path)
    src_w = info["width"]
    src_h = info["height"]

    for (target_w, target_h), candidates in _candidate_groups(src_w, src_h):
        y_size = target_w * target_h
        proc = _open_y_reader(ffmpeg, video_path, src_w, src_h, target_w, target_h)
        assert proc.stdout is not None
        found = False
        try:
            for frame_idx in range(max_probe_frames):
                y_plane = _read_exact(proc.stdout, y_size)
                if len(y_plane) < y_size:
                    break
                for profile in candidates:
                    try:
                        frame_data = _y_plane_to_bytes(y_plane, profile)
                        packet = _decode_frame_packet(frame_data, profile)
                        found = True
                        return profile, packet, info, proc, frame_idx
                    except (RSUncorrectableError, ValueError):
                        continue
        finally:
            if not found:
                _terminate_proc(proc)

    raise ValueError(
        f"No valid VideoEncode YouTube frame detected in {video_path} "
        f"(probed {src_w}x{src_h}, checked {max_probe_frames} frames per profile)"
    )


def detect_youtube_profile(
    video_path: str | Path,
    *,
    max_probe_frames: int = 10,
    stream_info: dict[str, Any] | None = None,
) -> tuple[YTProfile, YTFramePacket, dict[str, Any]]:
    """Auto-detect the YouTube encoding profile from the first valid video frame."""
    profile, packet, info, proc, _skipped = _detect_and_open_youtube(
        Path(video_path),
        max_probe_frames=max_probe_frames,
        stream_info=stream_info,
    )
    _terminate_proc(proc)
    return profile, packet, info


def _stream_info_for_response(info: dict[str, Any], profile: YTProfile) -> dict[str, Any]:
    return {
        "video_path": info["video_path"],
        "container": info.get("container"),
        "file_size_bytes": info["file_size_bytes"],
        "duration_sec": info.get("duration_sec"),
        "width": info["width"],
        "height": info["height"],
        "fps": info["fps"],
        "pix_fmt": info.get("pix_fmt", "yuv420p"),
        "vcodec": info.get("vcodec"),
        "sample_rate": info.get("sample_rate", 0),
        "channels": info.get("channels", 0),
        "pcm_fmt": f"block{profile.block_size}/rs{profile.rs_nsym}",
        "acodec": info.get("acodec", ""),
        "v_frame_bytes": profile.payload_cap,
        "a_frame_bytes": 0,
        "tags": info.get("tags") or {},
    }


def inspect_youtube_video(
    video_path: str | Path,
    *,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Read embedded PayloadHeader from a YouTube-encoded video using a single FFmpeg pipe."""
    v_path = Path(video_path)
    profile, first_packet, info, proc, _skipped = _detect_and_open_youtube(v_path, stream_info=stream_info)

    try:
        if first_packet.frame_idx == 0:
            header = unpack_header(first_packet.payload)
        else:
            y_size = profile.width * profile.height
            assert proc.stdout is not None
            header = None
            while True:
                y_plane = _read_exact(proc.stdout, y_size)
                if len(y_plane) < y_size:
                    break
                try:
                    pkt = _decode_frame_packet(_y_plane_to_bytes(y_plane, profile), profile)
                except (RSUncorrectableError, ValueError):
                    continue
                if pkt.frame_idx == 0:
                    header = unpack_header(pkt.payload)
                    break
            if header is None:
                raise ValueError(f"Could not locate Frame 0 payload header in {v_path}")
    finally:
        _terminate_proc(proc)

    return {
        "stream": _stream_info_for_response(info, profile),
        "header": header,
    }


def decode_youtube_file(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Decode and SHA-256 verify a file from a YouTube-encoded video using a single FFmpeg pipe."""
    v_path = Path(video_path)
    t0 = time.perf_counter()

    _emit_progress(
        progress_cb,
        {
            "phase": "probing",
            "percent": 2.0,
            "elapsed_sec": 0.0,
            "message": "Detecting YouTube encoding profile...",
        },
    )
    info = stream_info if stream_info is not None else _probe_basic_video(v_path)
    profile, first_pkt, info, proc, probe_corrupt = _detect_and_open_youtube(v_path, stream_info=info)
    y_size = profile.width * profile.height
    assert proc.stdout is not None

    recovered: dict[int, bytes] = {first_pkt.frame_idx: first_pkt.payload}
    total_frames: int | None = first_pkt.total_frames
    rs_corrected_bytes = first_pkt.rs_corrected_bytes
    duplicate_frames_skipped = 0
    corrupt_frames_skipped = probe_corrupt
    frames_scanned = probe_corrupt + 1
    header: PayloadHeader | None = None
    t_dec_start = time.perf_counter()
    last_emit = 0.0

    def _emit_decode(force_emit: bool = False) -> None:
        nonlocal last_emit
        if progress_cb is None:
            return
        now = time.monotonic()
        if not force_emit and (now - last_emit < 0.1):
            return
        last_emit = now
        unique_got = len(recovered)
        if total_frames and total_frames > 0:
            pct = 5.0 + 85.0 * min(1.0, unique_got / total_frames)
            bytes_done = min(
                header.file_size if header else unique_got * profile.payload_cap,
                max(0, unique_got * profile.payload_cap - (header.header_len if header else 0)),
            )
            total_bytes = header.file_size if header else total_frames * profile.payload_cap
            dec_elapsed = max(1e-6, time.perf_counter() - t_dec_start)
            msg = f"Decoding YouTube frame {unique_got}/{total_frames}"
            if rs_corrected_bytes > 0:
                msg += f" (FEC fixed {rs_corrected_bytes} B)"
            _emit_progress(
                progress_cb,
                {
                    "phase": "decoding",
                    "frame": unique_got,
                    "total_frames": total_frames,
                    "bytes_done": bytes_done,
                    "total_bytes": total_bytes,
                    "percent": round(pct, 1),
                    "elapsed_sec": round(time.perf_counter() - t0, 3),
                    "throughput_bytes_per_sec": round(bytes_done / dec_elapsed, 1),
                    "message": msg,
                },
            )

    try:
        if first_pkt.frame_idx == 0:
            header = unpack_header(first_pkt.payload)
            if header.v_frame_bytes != profile.payload_cap or header.a_frame_bytes != 0:
                raise ValueError(
                    f"Payload header frame size mismatch: header=({header.v_frame_bytes}, "
                    f"{header.a_frame_bytes}), profile=({profile.payload_cap}, 0)"
                )
        _emit_decode(force_emit=True)

        while len(recovered) < total_frames:
            y_plane = _read_exact(proc.stdout, y_size)
            if len(y_plane) < y_size:
                break
            frames_scanned += 1
            try:
                pkt = _decode_frame_packet(_y_plane_to_bytes(y_plane, profile), profile)
            except (RSUncorrectableError, ValueError):
                corrupt_frames_skipped += 1
                continue

            if pkt.total_frames != total_frames:
                corrupt_frames_skipped += 1
                continue

            if pkt.frame_idx in recovered:
                duplicate_frames_skipped += 1
                continue

            rs_corrected_bytes += pkt.rs_corrected_bytes
            recovered[pkt.frame_idx] = pkt.payload

            if pkt.frame_idx == 0 and header is None:
                header = unpack_header(pkt.payload)
                if header.v_frame_bytes != profile.payload_cap or header.a_frame_bytes != 0:
                    raise ValueError(
                        f"Payload header frame size mismatch: header=({header.v_frame_bytes}, "
                        f"{header.a_frame_bytes}), profile=({profile.payload_cap}, 0)"
                    )

            _emit_decode(force_emit=(len(recovered) == total_frames))
    finally:
        _terminate_proc(proc)

    if total_frames is None or len(recovered) < total_frames:
        got = len(recovered)
        need = total_frames if total_frames is not None else "?"
        raise ValueError(
            f"Incomplete YouTube recovery: got {got}/{need} unique frames "
            f"(corrupt={corrupt_frames_skipped}, dupes={duplicate_frames_skipped})"
        )
    if header is None:
        raise ValueError("Missing Frame 0 payload header")

    if output_path is None:
        resolved_out = Path(header.filename)
    else:
        candidate = Path(output_path)
        if candidate.exists() and candidate.is_dir():
            resolved_out = candidate / header.filename
        else:
            resolved_out = candidate

    if resolved_out.exists() and not force:
        raise FileExistsError(
            f"Output file already exists: {resolved_out} (pass --force to overwrite)"
        )
    resolved_out.parent.mkdir(parents=True, exist_ok=True)

    _emit_progress(
        progress_cb,
        {
            "phase": "verifying",
            "frame": total_frames,
            "total_frames": total_frames,
            "bytes_done": header.file_size,
            "total_bytes": header.file_size,
            "percent": 96.0,
            "elapsed_sec": round(time.perf_counter() - t0, 3),
            "message": "Writing & verifying SHA-256...",
        },
    )

    hasher = hashlib.sha256()
    remaining = header.file_size
    try:
        with open(resolved_out, "wb") as dst:
            for idx in range(total_frames):
                if remaining <= 0:
                    break
                chunk = recovered[idx]
                if idx == 0:
                    chunk = chunk[header.header_len :]
                take = min(remaining, len(chunk))
                if take > 0:
                    part = chunk[:take]
                    dst.write(part)
                    hasher.update(part)
                    remaining -= take

        if remaining != 0:
            raise ValueError(f"Truncated payload: missing {remaining} bytes")

        digest = hasher.digest()
        if digest != header.sha256:
            raise ValueError(
                f"SHA-256 mismatch! expected {header.sha256_hex}, got {digest.hex()}"
            )
    except BaseException:
        if resolved_out.exists():
            resolved_out.unlink()
        raise

    elapsed = time.perf_counter() - t0
    return {
        "video_path": str(v_path),
        "output_path": str(resolved_out),
        "file_size": header.file_size,
        "sha256_hex": header.sha256_hex,
        "frames_read": total_frames,
        "elapsed_sec": elapsed,
        "rs_corrected_bytes": rs_corrected_bytes,
        "duplicate_frames_skipped": duplicate_frames_skipped,
        "corrupt_frames_skipped": corrupt_frames_skipped,
        "header": header,
        "stream": _stream_info_for_response(info, profile),
    }

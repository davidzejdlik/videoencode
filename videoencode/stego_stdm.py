"""Clean-room Spread-Transform Dither Modulation (STDM) steganography (VSS1).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_stdm.rs`` (magic ``VSS1``).
"""

from __future__ import annotations

import hashlib
import math
import shutil
import struct
import subprocess
import time
import zlib
from collections.abc import Callable
from pathlib import Path
from typing import Any, BinaryIO

from .hwaccel import (
    bt709_color_args,
    bt709_decode_color_args,
    build_hwaccel_decode_args,
    build_video_encode_args,
)
from .presets import EncodeConfig
from .rs_codec import decode_soft_erasure_rs, rs_encode_block
from .stego_envelope import (
    atomic_write_bytes,
    derive_channel_seed,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from .stego_sei import _probe_cover

STDM_MAGIC = b"VSS1"
STDM_VERSION = 1
STDM_PROFILE_ID = 0x10
STDM_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
STDM_HDR_SIZE = STDM_HDR_STRUCT.size
STDM_BLOCK_SIZE = 16
STDM_QIM_DELTA = 128
STDM_RS_NSYM = 96
_CODEWORD_BITS = 255 * 8
_MIN_PIXEL_Y = 32
_MIN_PIXEL_Y_DEC = 30
_MIN_MEAN_HARD = 24.0
_E_COARSE_HI = 4.0
_E_COARSE_MID = 3.4
_TV_MIN = 32
_TV_MAX = 235
_MASK64 = 0xFFFFFFFFFFFFFFFF

_W_BASES = (
    [1 if ((r < 8) == (c < 8)) else -1 for r in range(16) for c in range(16)],
    [1 if c < 8 else -1 for _r in range(16) for c in range(16)],
    [1 if r < 8 else -1 for r in range(16) for _c in range(16)],
)


class _SplitMix64:
    __slots__ = ("state",)

    def __init__(self, channel_seed: bytes, domain: bytes, index: int) -> None:
        digest = hashlib.sha256(channel_seed + domain + struct.pack("<I", index)).digest()
        self.state = struct.unpack_from("<Q", digest, 0)[0]

    def next_u64(self) -> int:
        self.state = (self.state + 0x9E3779B97F4A7C15) & _MASK64
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
        return (z ^ (z >> 31)) & _MASK64

    def shuffle(self, items: list[int]) -> None:
        for i in range(len(items) - 1, 0, -1):
            j = self.next_u64() % (i + 1)
            items[i], items[j] = items[j], items[i]


def _splitmix_hash2(seed_key: int, a: int, b: int) -> int:
    z = (seed_key + ((a * 0x9E3779B97F4A7C15) & _MASK64) + ((b * 0xBF58476D1CE4E5B9) & _MASK64)) & _MASK64
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
    return (z ^ (z >> 31)) & _MASK64


def _splitmix_f64(seed_key: int, a: int) -> float:
    return (_splitmix_hash2(seed_key, a, 0x517CC1B727220A95) >> 11) * (1.0 / (1 << 53))


def stdm_frames_per_packet(width: int, height: int) -> int:
    return 48 if (width // STDM_BLOCK_SIZE) * (height // STDM_BLOCK_SIZE) >= 6_000 else 60


class StdmGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = STDM_RS_NSYM) -> None:
        self.width, self.height = width, height
        self.cols, self.rows = width // STDM_BLOCK_SIZE, height // STDM_BLOCK_SIZE
        self.num_blocks = self.cols * self.rows
        self.frames_per_packet = stdm_frames_per_packet(width, height)
        self.rs_data_bytes = 255 - rs_nsym
        self.payload_cap = self.rs_data_bytes - STDM_HDR_SIZE


def _build_plan(geom: StdmGeometry, seed: bytes) -> tuple[int, list[int], list[int]]:
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"stdm_v1_key").digest(), 0)[0]
    perm = list(range(geom.num_blocks))
    _SplitMix64(seed, b"stdm_v1_perm", 0).shuffle(perm)
    fr_rng = _SplitMix64(seed, b"stdm_v1_frame", 0)
    frame_offsets = [fr_rng.next_u64() % _CODEWORD_BITS for _ in range(geom.frames_per_packet)]
    return seed_key, perm, frame_offsets


def _block_coarse_16(y: bytes | bytearray, base: int, w: int) -> tuple[int, float, float]:
    mn, sy, cells = 255, 0, [0] * 16
    ro = base
    for r in range(16):
        cr = (r // 4) * 4
        row = y[ro : ro + 16]
        for c in range(16):
            px = row[c]
            if px < mn:
                mn = px
            sy += px
            cells[cr + c // 4] += px
        ro += w
    grid = [v / 16.0 for v in cells]
    grad = 0.0
    for r in range(4):
        for c in range(4):
            v = grid[r * 4 + c]
            if c > 0:
                grad += abs(v - grid[r * 4 + c - 1])
            if r > 0:
                grad += abs(v - grid[(r - 1) * 4 + c])
    return mn, sy / 256.0, grad / 12.0


def _proj(y: bytes | bytearray, base: int, w: int, mode: int) -> float:
    wb = _W_BASES[mode]
    acc = idx = 0
    ro = base
    for _ in range(16):
        row = y[ro : ro + 16]
        for c in range(16):
            acc += row[c] * wb[idx]
            idx += 1
        ro += w
    return acc / 16.0


def _apply_balanced(y: bytearray, base: int, w: int, mode: int, delta_proj: float) -> None:
    pairs = round(delta_proj * 8.0)
    if pairs == 0:
        return
    direction = 1 if pairs > 0 else -1
    q, rem = divmod(abs(pairs), 128)
    for k in range(128):
        steps = q + (1 if k < rem else 0)
        if steps == 0:
            continue
        idx = (k * 73) % 128
        if mode == 0:
            r0, c0 = divmod(idx, 16)
            rp, cp, rn, cn = (r0, c0, r0, c0 + 8) if c0 < 8 else (r0 + 8, c0, r0 + 8, c0 - 8)
        elif mode == 1:
            rr, cc = divmod(idx, 8)
            rp, cp, rn, cn = rr, cc, rr, cc + 8
        else:
            r0, c0 = divmod(idx, 16)
            rp, cp, rn, cn = r0, c0, r0 + 8, c0
        po, no = base + rp * w + cp, base + rn * w + cn
        dp = direction * steps
        vp, vn = y[po] + dp, y[no] - dp
        y[po] = _TV_MIN if vp < _TV_MIN else (_TV_MAX if vp > _TV_MAX else vp)
        y[no] = _TV_MIN if vn < _TV_MIN else (_TV_MAX if vn > _TV_MAX else vn)


def _quantize(x: float, dither: float, delta: float, bit: int) -> float:
    shift = dither + (delta * 0.5 if bit else 0.0)
    return round((x - shift) / delta) * delta + shift


def _count_eligible(y: bytes | bytearray, geom: StdmGeometry, min_y: int, e_thr: float) -> int:
    w, cnt = geom.width, 0
    for br in range(geom.rows):
        rb = br * 16 * w
        for bc in range(geom.cols):
            mn, me, ec = _block_coarse_16(y, rb + bc * 16, w)
            if mn >= min_y and me > _MIN_MEAN_HARD and ec >= e_thr:
                cnt += 1
    return cnt


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        ch = stream.read(n - len(buf))
        if not ch:
            break
        buf.extend(ch)
    return bytes(buf)


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: StdmGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = STDM_HDR_STRUCT.pack(STDM_MAGIC, STDM_VERSION, STDM_PROFILE_ID, STDM_RS_NSYM, 0, pkt_idx, total_pkts, len(payload), crc)
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), STDM_RS_NSYM)


def _try_decode(bit_scores: list[float], bit_weights: list[float], geom: StdmGeometry):
    def _val(rs_data: bytes, fixed: int):
        if len(rs_data) < STDM_HDR_SIZE:
            return None
        mg, ver, prof, nsym, _fl, pi, tp, pl, scrc = STDM_HDR_STRUCT.unpack_from(rs_data, 0)
        if mg != STDM_MAGIC or ver != STDM_VERSION or prof != STDM_PROFILE_ID or nsym != STDM_RS_NSYM:
            return None
        if tp == 0 or pi >= tp or pl > geom.payload_cap:
            return None
        pay = rs_data[STDM_HDR_SIZE : STDM_HDR_SIZE + pl]
        return (pi, tp, pay, fixed) if (zlib.crc32(pay) & 0xFFFFFFFF) == scrc else None

    return decode_soft_erasure_rs(bit_scores, bit_weights, STDM_RS_NSYM, _val)


def _stream_info(info: dict[str, Any], geom: StdmGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {**info, "v_frame_bytes": v_fb, "a_frame_bytes": 0, "pcm_fmt": "s16le", "frame_capacity_bytes": v_fb,
            "mode": "stego-stdm", "block_size": STDM_BLOCK_SIZE, "rs_nsym": STDM_RS_NSYM,
            "bits_per_block": 1, "qim_delta": STDM_QIM_DELTA, "smooth": True}


def encode_stdm_file(
    input_path: str | Path | None, cover_path: str | Path, output_path: str | Path, config: EncodeConfig,
    *, text_data: str | None = None, text_filename: str | None = None, password: str | None = None,
    keyfile: str | Path | None = None, repeats: int = 2, crf: int | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    cover_p, out_p = Path(cover_path), Path(output_path)
    info = _probe_cover(cover_p)
    width, height, fps = int(info["width"]), int(info["height"]), int(info["fps"])
    geom = StdmGeometry(width, height, STDM_RS_NSYM)
    repeats, resolved_crf, delta = max(1, repeats), (config.crf if crf is None else crf), float(STDM_QIM_DELTA)
    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        in_p = Path(input_path)  # type: ignore[arg-type]
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)
    env_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(env_blob) / geom.payload_cap))
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, frame_offsets = _build_plan(geom, seed)
    packets = [_encode_packet(env_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap], i, unique_pkts, geom) for i in range(unique_pkts)]
    y_size = width * height
    frame_size = y_size + (width // 2) * (height // 2) * 2
    min_d = max(8, geom.num_blocks // 400)
    target_pkts = unique_pkts * repeats
    out_p.parent.mkdir(parents=True, exist_ok=True)
    r_proc = subprocess.Popen(
        [ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
         "-i", str(cover_p), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
         *bt709_decode_color_args(), "pipe:1"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    w_proc = subprocess.Popen(
        [ffmpeg, "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "yuv420p",
         "-s", f"{width}x{height}", "-r", str(fps), "-color_range", "tv", "-colorspace", "bt709",
         "-i", "pipe:0", "-i", str(cover_p), "-map", "0:v:0", "-map", "1:a?",
         *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf), *bt709_color_args(),
         "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p)],
        stdin=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert r_proc.stdout is not None and w_proc.stdin is not None
    frames_processed = embedded_frames = 0
    target_frames = target_pkts * geom.frames_per_packet
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            if embedded_frames < target_frames and _count_eligible(raw[:y_size], geom, _MIN_PIXEL_Y, _E_COARSE_HI) >= min_d:
                pkt = packets[(embedded_frames // geom.frames_per_packet) % unique_pkts]
                fi = embedded_frames % geom.frames_per_packet
                fo = frame_offsets[fi]
                fr = bytearray(raw)
                for bi, ps in enumerate(perm):
                    base = (bi // geom.cols) * 16 * width + (bi % geom.cols) * 16
                    mn, me, ec = _block_coarse_16(fr, base, width)
                    if mn < _MIN_PIXEL_Y or me <= _MIN_MEAN_HARD or ec < _E_COARSE_HI:
                        continue
                    mode = _splitmix_hash2(seed_key, fi, bi) % 3
                    bit_i = (ps + fo) % _CODEWORD_BITS
                    bit = (pkt[bit_i >> 3] >> (7 - (bit_i & 7))) & 1
                    d = _splitmix_f64(seed_key, bit_i) * delta
                    x = _proj(fr, base, width, mode)
                    dp = _quantize(x, d, delta, bit) - x
                    if abs(dp) >= 1e-9:
                        _apply_balanced(fr, base, width, mode, dp)
                w_proc.stdin.write(fr)
                embedded_frames += 1
            else:
                w_proc.stdin.write(raw)
            frames_processed += 1
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()
    embedded_pkts = embedded_frames // geom.frames_per_packet
    if embedded_pkts < unique_pkts:
        out_p.unlink(missing_ok=True)
        raise ValueError("Cover video has insufficient textured/non-dark frames for stego-stdm.")
    dur = frames_processed / max(1, fps)
    nbps = (env_meta["envelope_size"] * 8.0) / max(1e-6, dur)
    return {"input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
            "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
            "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
            "frames": frames_processed, "duration_sec": dur, "video_payload_bytes": env_meta["envelope_size"],
            "audio_payload_bytes": 0, "video_bps": nbps, "audio_bps": 0.0, "total_bps": nbps,
            "elapsed_sec": time.perf_counter() - t0, "stego_mode": "stego-stdm",
            "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
            "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
            "is_text": env_meta["is_text"], "unique_payload_frames": unique_pkts,
            "embedded_frames": embedded_pkts * geom.frames_per_packet,
            "repeats": max(1, embedded_pkts // unique_pkts), "crf": resolved_crf}


def _collect_stdm_blob(video_path: Path, *, password=None, keyfile=None, stream_info=None):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = StdmGeometry(int(info["width"]), int(info["height"]), STDM_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, frame_offsets = _build_plan(geom, seed)
    delta = float(STDM_QIM_DELTA)
    y_size = geom.width * geom.height
    frame_size = y_size + (geom.width // 2) * (geom.height // 2) * 2
    min_d = max(8, geom.num_blocks // 400)
    proc = subprocess.Popen(
        [ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
         "-i", str(video_path), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
         *bt709_decode_color_args(), "pipe:1"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None
    fi = rs_fixed = dupes = corrupt = 0
    ps, pc = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS
    found: dict[int, Any] = {}
    expected_total: int | None = None
    try:
        while True:
            raw = _read_exact(proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            y = raw[:y_size]
            if _count_eligible(y, geom, _MIN_PIXEL_Y_DEC, _E_COARSE_MID) < min_d:
                continue
            fo = frame_offsets[fi]
            for bi, pslot in enumerate(perm):
                base = (bi // geom.cols) * 16 * geom.width + (bi % geom.cols) * 16
                mn, me, ec = _block_coarse_16(y, base, geom.width)
                if mn < _MIN_PIXEL_Y_DEC or me < 30.0 or ec < _E_COARSE_MID:
                    continue
                mode = _splitmix_hash2(seed_key, fi, bi) % 3
                bit_i = (pslot + fo) % _CODEWORD_BITS
                x = _proj(y, base, geom.width, mode)
                d = _splitmix_f64(seed_key, bit_i) * delta
                d0 = abs(x - _quantize(x, d, delta, 0))
                d1 = abs(x - _quantize(x, d, delta, 1))
                ps[bit_i] += max(-1.0, min(1.0, (d0 - d1) / (delta * 0.5)))
                pc[bit_i] += 1.0
            fi += 1
            if fi >= geom.frames_per_packet:
                pkt = _try_decode(ps, pc, geom)
                if pkt is not None:
                    expected_total = pkt[1]
                    if pkt[0] not in found:
                        found[pkt[0]] = pkt
                        rs_fixed += pkt[3]
                    else:
                        dupes += 1
                else:
                    corrupt += 1
                ps, pc, fi = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS, 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()
    if expected_total is None or len(found) < expected_total:
        raise ValueError("No valid stego-stdm payload found in video")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_stdm_video(video_path: str | Path, *, password=None, keyfile=None, stream_info=None) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_stdm_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-stdm"}


def decode_stdm_video(video_path: str | Path, output_path: str | Path | None = None, *, force: bool = False, password=None, keyfile=None, stream_info=None, progress_cb=None) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, geom, info, fx, dp, cp = _collect_stdm_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe if output_path is None else (Path(output_path) / safe if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {"video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
            "sha256_hex": env.sha256_hex, "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
            "elapsed_sec": time.perf_counter() - t0, "filename": safe, "stream": _stream_info(info, geom),
            "rs_corrected_bytes": fx, "duplicate_frames_skipped": dp, "corrupt_frames_skipped": cp,
            "stego_mode": "stego-stdm", "encrypted": env.is_encrypted, "compression": env.compression,
            "stored_size": env.stored_size, "is_text": env.is_text,
            "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None}

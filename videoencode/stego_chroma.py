"""Chrominance (Cb/Cr) 8x8 quadrant-Walsh 1-bit QIM steganography (v2, Y untouched).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_chroma.rs`` (magic ``VSC1``).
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

CHROMA_MAGIC = b"VSC1"
CHROMA_VERSION = 2
CHROMA_PROFILE_ID = 1
CHROMA_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
CHROMA_HDR_SIZE = CHROMA_HDR_STRUCT.size
CHROMA_BLOCK_SIZE = 8
CHROMA_BITS_PER_BLOCK = 1
CHROMA_QIM_DELTA = 80
CHROMA_RS_NSYM = 96
_CODEWORD_BITS = 255 * 8
_E_COARSE_HI = 4.0
_E_COARSE_MID = 3.4
_Y_MIN_GUARD = 32
_Y_MIN_DEC = 30
_Y_MEAN_GUARD = 36.0
_Y_MEAN_DEC = 32.0
_UV_MIN = 16
_UV_MAX = 240
_MASK64 = 0xFFFFFFFFFFFFFFFF

_W_QUAD_8 = [1 if ((r < 4) == (c < 4)) else -1 for r in range(8) for c in range(8)]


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


def _splitmix_f64(seed_key: int, a: int, b: int) -> float:
    z = (
        seed_key
        + ((a * 0x9E3779B97F4A7C15) & _MASK64)
        + ((b * 0xBF58476D1CE4E5B9) & _MASK64)
    ) & _MASK64
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
    z = (z ^ (z >> 31)) & _MASK64
    return (z >> 11) * (1.0 / (1 << 53))


def chroma_frames_per_packet(width: int, height: int) -> int:
    cw, ch = width // 2, height // 2
    blocks = (cw // CHROMA_BLOCK_SIZE) * (ch // CHROMA_BLOCK_SIZE) * 2
    return 32 if blocks >= 12_000 else 60


class ChromaGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = CHROMA_RS_NSYM) -> None:
        self.width = width
        self.height = height
        self.chroma_w = width // 2
        self.chroma_h = height // 2
        self.cols = self.chroma_w // CHROMA_BLOCK_SIZE
        self.rows = self.chroma_h // CHROMA_BLOCK_SIZE
        self.blocks_per_plane = self.cols * self.rows
        self.num_blocks = self.blocks_per_plane * 2
        if self.num_blocks < 400:
            raise ValueError(f"Frame resolution {width}x{height} too small for stego-chroma")
        self.frames_per_packet = chroma_frames_per_packet(width, height)
        self.num_codewords = 1
        self.rs_data_bytes = 255 - rs_nsym
        self.rs_total_bytes = 255
        self.payload_cap = self.rs_data_bytes - CHROMA_HDR_SIZE


def _build_plan(geom: ChromaGeometry, seed: bytes) -> tuple[int, list[int], list[int]]:
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"chroma_v2_key").digest(), 0)[0]
    perm_rng = _SplitMix64(seed, b"chroma_v2_perm", 0)
    block_perm = list(range(geom.num_blocks))
    perm_rng.shuffle(block_perm)
    frame_rng = _SplitMix64(seed, b"chroma_v2_frame", 0)
    frame_offsets = [frame_rng.next_u64() % _CODEWORD_BITS for _ in range(geom.frames_per_packet)]
    return seed_key, block_perm, frame_offsets


def _colocated_luma_stats(y_plane: bytes | bytearray, br: int, bc: int, yw: int) -> tuple[int, float, float]:
    base = br * 16 * yw + bc * 16
    min_y = 255
    sum_y = 0
    cells = [0] * 16
    ro = base
    for r in range(16):
        cr = (r // 4) * 4
        row = y_plane[ro : ro + 16]
        for c in range(16):
            px = row[c]
            if px < min_y:
                min_y = px
            sum_y += px
            cells[cr + c // 4] += px
        ro += yw
    grid = [v / 16.0 for v in cells]
    grad = 0.0
    for r in range(4):
        for c in range(4):
            v = grid[r * 4 + c]
            if c > 0:
                grad += abs(v - grid[r * 4 + c - 1])
            if r > 0:
                grad += abs(v - grid[(r - 1) * 4 + c])
    return min_y, sum_y / 256.0, grad / 12.0


def _uv_margin_ok(plane: bytes | bytearray, base: int, cw: int, lo: int, hi: int) -> bool:
    ro = base
    for _ in range(8):
        for px in plane[ro : ro + 8]:
            if px < lo or px > hi:
                return False
        ro += cw
    return True


def _proj_chroma(plane: bytes | bytearray, base: int, cw: int) -> float:
    acc = 0
    ro = base
    idx = 0
    wq = _W_QUAD_8
    for _ in range(8):
        for c in range(8):
            acc += plane[ro + c] * wq[idx]
            idx += 1
        ro += cw
    return acc / 8.0


def _apply_balanced_chroma(plane: bytearray, base: int, cw: int, delta_proj: float) -> None:
    pairs_signed = round(delta_proj * 4.0)
    if pairs_signed == 0:
        return
    direction = 1 if pairs_signed > 0 else -1
    q, rem = divmod(abs(pairs_signed), 32)
    for k in range(32):
        steps = q + (1 if k < rem else 0)
        if steps == 0:
            continue
        idx = (k * 19) % 32
        r0, c0 = divmod(idx, 4)
        rp, cp, rn, cn = (r0, c0, r0, c0 + 4) if r0 < 4 else (r0, c0 + 4, r0, c0)
        p_off = base + rp * cw + cp
        n_off = base + rn * cw + cn
        dp = direction * steps
        vp = plane[p_off] + dp
        vn = plane[n_off] - dp
        plane[p_off] = _UV_MIN if vp < _UV_MIN else (_UV_MAX if vp > _UV_MAX else vp)
        plane[n_off] = _UV_MIN if vn < _UV_MIN else (_UV_MAX if vn > _UV_MAX else vn)


def _quantize_dithered(x: float, dither: float, delta: float, bit: int) -> float:
    shift = dither + (delta * 0.5 if bit else 0.0)
    return round((x - shift) / delta) * delta + shift


def _qim_soft_score(x: float, dither: float, delta: float) -> float:
    q0 = _quantize_dithered(x, dither, delta, 0)
    q1 = _quantize_dithered(x, dither, delta, 1)
    s = (abs(x - q0) - abs(x - q1)) / (delta * 0.5)
    return 1.0 if s > 1.0 else (-1.0 if s < -1.0 else s)


def _count_eligible(y_plane: bytes | bytearray, geom: ChromaGeometry, ym_min: int, ymean_min: float, e_thr: float) -> int:
    yw = geom.width
    count = 0
    for br in range(geom.rows):
        for bc in range(geom.cols):
            mn, me, ec = _colocated_luma_stats(y_plane, br, bc, yw)
            if mn >= ym_min and me >= ymean_min and ec >= e_thr:
                count += 1
    return count * 2


def _min_dry(geom: ChromaGeometry) -> int:
    return max(16, geom.num_blocks // 400)


def _embed_frame(
    y_plane: bytes | bytearray,
    cb_plane: bytearray,
    cr_plane: bytearray,
    packet: bytes,
    frame_idx: int,
    geom: ChromaGeometry,
    plan: tuple[int, list[int], list[int]],
    delta: float,
) -> None:
    seed_key, block_perm, frame_offsets = plan
    yw, cw = geom.width, geom.chroma_w
    f_off = frame_offsets[frame_idx]
    for blk_idx, perm_slot in enumerate(block_perm):
        is_cr = blk_idx >= geom.blocks_per_plane
        local = blk_idx - geom.blocks_per_plane if is_cr else blk_idx
        br, bc = divmod(local, geom.cols)
        mn, me, ec = _colocated_luma_stats(y_plane, br, bc, yw)
        if mn < _Y_MIN_GUARD or me < _Y_MEAN_GUARD or ec < _E_COARSE_HI:
            continue
        base = br * 8 * cw + bc * 8
        plane = cr_plane if is_cr else cb_plane
        if not _uv_margin_ok(plane, base, cw, 24, 232):
            continue
        bit_i = (perm_slot + f_off) % _CODEWORD_BITS
        bit = (packet[bit_i >> 3] >> (7 - (bit_i & 7))) & 1
        dither = _splitmix_f64(seed_key, frame_idx, blk_idx) * delta
        x = _proj_chroma(plane, base, cw)
        _apply_balanced_chroma(plane, base, cw, _quantize_dithered(x, dither, delta, bit) - x)


def _score_frame(
    y_plane: bytes | bytearray,
    cb_plane: bytes | bytearray,
    cr_plane: bytes | bytearray,
    frame_idx: int,
    geom: ChromaGeometry,
    plan: tuple[int, list[int], list[int]],
    delta: float,
    bit_scores: list[float],
    bit_weights: list[float],
) -> None:
    seed_key, block_perm, frame_offsets = plan
    yw, cw = geom.width, geom.chroma_w
    f_off = frame_offsets[frame_idx]
    for blk_idx, perm_slot in enumerate(block_perm):
        is_cr = blk_idx >= geom.blocks_per_plane
        local = blk_idx - geom.blocks_per_plane if is_cr else blk_idx
        br, bc = divmod(local, geom.cols)
        mn, me, ec = _colocated_luma_stats(y_plane, br, bc, yw)
        if mn < _Y_MIN_DEC or me < _Y_MEAN_DEC or ec < _E_COARSE_MID:
            continue
        base = br * 8 * cw + bc * 8
        plane = cr_plane if is_cr else cb_plane
        if not _uv_margin_ok(plane, base, cw, 18, 238):
            continue
        bit_i = (perm_slot + f_off) % _CODEWORD_BITS
        dither = _splitmix_f64(seed_key, frame_idx, blk_idx) * delta
        x = _proj_chroma(plane, base, cw)
        bit_scores[bit_i] += _qim_soft_score(x, dither, delta)
        bit_weights[bit_i] += 1.0


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: ChromaGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = CHROMA_HDR_STRUCT.pack(
        CHROMA_MAGIC, CHROMA_VERSION, CHROMA_PROFILE_ID, CHROMA_RS_NSYM, 0,
        pkt_idx, total_pkts, len(payload), crc,
    )
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), CHROMA_RS_NSYM)


def _try_decode_packet(
    bit_scores: list[float],
    bit_weights: list[float],
    geom: ChromaGeometry,
) -> tuple[int, int, bytes, int] | None:
    def _validate(rs_data: bytes, fixed: int):
        if len(rs_data) < CHROMA_HDR_SIZE:
            return None
        magic, ver, prof, nsym, _flags, pkt_idx, total_pkts, plen, stored_crc = CHROMA_HDR_STRUCT.unpack_from(rs_data, 0)
        if magic != CHROMA_MAGIC or ver != CHROMA_VERSION or prof != CHROMA_PROFILE_ID or nsym != CHROMA_RS_NSYM:
            return None
        if total_pkts == 0 or pkt_idx >= total_pkts or plen > geom.payload_cap:
            return None
        payload = rs_data[CHROMA_HDR_SIZE : CHROMA_HDR_SIZE + plen]
        if (zlib.crc32(payload) & 0xFFFFFFFF) != stored_crc:
            return None
        return (pkt_idx, total_pkts, payload, fixed)

    return decode_soft_erasure_rs(bit_scores, bit_weights, CHROMA_RS_NSYM, _validate)


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def _stream_info(info: dict[str, Any], geom: ChromaGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {
        **info, "v_frame_bytes": v_fb, "a_frame_bytes": 0, "pcm_fmt": "s16le", "frame_capacity_bytes": v_fb,
        "mode": "stego-chroma", "block_size": CHROMA_BLOCK_SIZE, "rs_nsym": CHROMA_RS_NSYM,
        "bits_per_block": CHROMA_BITS_PER_BLOCK, "qim_delta": CHROMA_QIM_DELTA, "smooth": True,
    }


def encode_chroma_file(
    input_path: str | Path | None,
    cover_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    *,
    text_data: str | None = None,
    text_filename: str | None = None,
    password: str | None = None,
    keyfile: str | Path | None = None,
    repeats: int = 2,
    crf: int | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    cover_p, out_p = Path(cover_path), Path(output_path)
    info = _probe_cover(cover_p)
    width, height, fps = int(info["width"]), int(info["height"]), int(info["fps"])
    geom = ChromaGeometry(width, height, CHROMA_RS_NSYM)
    repeats = max(1, repeats)
    resolved_crf = config.crf if crf is None else crf
    delta = float(CHROMA_QIM_DELTA)

    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        if input_path is None:
            raise ValueError("Provide either an input file path or --text <message>")
        in_p = Path(input_path)
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)

    envelope_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(envelope_blob) / geom.payload_cap))
    min_frames_needed = unique_pkts * geom.frames_per_packet
    seed = derive_channel_seed(password, keyfile)
    plan = _build_plan(geom, seed)
    packets = [
        _encode_packet(envelope_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap], i, unique_pkts, geom)
        for i in range(unique_pkts)
    ]

    y_size = width * height
    uv_plane_size = geom.chroma_w * geom.chroma_h
    frame_size = y_size + uv_plane_size * 2
    min_dry = _min_dry(geom)
    target_frames = min_frames_needed * repeats
    out_p.parent.mkdir(parents=True, exist_ok=True)
    r_cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg), "-i", str(cover_p),
        "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
        *bt709_decode_color_args(), "pipe:1",
    ]
    w_cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", f"{width}x{height}",
        "-r", str(fps), "-color_range", "tv", "-colorspace", "bt709",
        "-i", "pipe:0", "-i", str(cover_p),
        "-map", "0:v:0", "-map", "1:a?",
        *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf),
        *bt709_color_args(), "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p),
    ]
    r_proc = subprocess.Popen(r_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    w_proc = subprocess.Popen(w_cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE)
    assert r_proc.stdout is not None and w_proc.stdin is not None
    frames_processed = embedded_frames = 0
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            if embedded_frames < target_frames and _count_eligible(raw[:y_size], geom, _Y_MIN_GUARD, _Y_MEAN_GUARD, _E_COARSE_HI) >= min_dry:
                buf = bytearray(raw)
                cb = bytearray(buf[y_size : y_size + uv_plane_size])
                cr = bytearray(buf[y_size + uv_plane_size :])
                pkt_i = (embedded_frames // geom.frames_per_packet) % unique_pkts
                f_in = embedded_frames % geom.frames_per_packet
                _embed_frame(buf[:y_size], cb, cr, packets[pkt_i], f_in, geom, plan, delta)
                buf[y_size : y_size + uv_plane_size] = cb
                buf[y_size + uv_plane_size :] = cr
                w_proc.stdin.write(buf)
                embedded_frames += 1
            else:
                w_proc.stdin.write(raw)
            frames_processed += 1
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()

    if embedded_frames < min_frames_needed:
        out_p.unlink(missing_ok=True)
        raise ValueError(f"Cover video has insufficient textured/non-dark frames ({embedded_frames}/{min_frames_needed}) for stego-chroma.")

    duration_sec = frames_processed / max(1, fps)
    net_bps = (env_meta["envelope_size"] * 8.0) / max(1e-6, duration_sec)
    return {
        "input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
        "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": frames_processed, "duration_sec": duration_sec,
        "video_payload_bytes": env_meta["envelope_size"], "audio_payload_bytes": 0,
        "video_bps": net_bps, "audio_bps": 0.0, "total_bps": net_bps,
        "elapsed_sec": time.perf_counter() - t0, "stego_mode": "stego-chroma",
        "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"], "unique_payload_frames": unique_pkts,
        "embedded_frames": embedded_frames, "repeats": max(1, embedded_frames // min_frames_needed),
        "crf": resolved_crf,
    }


def _collect_chroma_blob(
    video_path: Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> tuple[bytes, ChromaGeometry, dict[str, Any], int, int, int]:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = ChromaGeometry(int(info["width"]), int(info["height"]), CHROMA_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    plan = _build_plan(geom, seed)
    delta = float(CHROMA_QIM_DELTA)
    y_size = geom.width * geom.height
    uv_plane_size = geom.chroma_w * geom.chroma_h
    frame_size = y_size + uv_plane_size * 2
    min_dry = _min_dry(geom)

    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg), "-i", str(video_path),
        "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
        *bt709_decode_color_args(), "pipe:1",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    frame_in_pkt = 0
    bit_scores = [0.0] * _CODEWORD_BITS
    bit_weights = [0.0] * _CODEWORD_BITS
    found: dict[int, tuple[int, int, bytes, int]] = {}
    expected_total: int | None = None
    rs_fixed = dupes = corrupt = 0
    try:
        while True:
            raw = _read_exact(proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            y = raw[:y_size]
            if _count_eligible(y, geom, _Y_MIN_DEC, _Y_MEAN_DEC, _E_COARSE_MID) < min_dry:
                continue
            _score_frame(
                y, raw[y_size : y_size + uv_plane_size], raw[y_size + uv_plane_size :],
                frame_in_pkt, geom, plan, delta, bit_scores, bit_weights,
            )
            frame_in_pkt += 1
            if frame_in_pkt >= geom.frames_per_packet:
                pkt = _try_decode_packet(bit_scores, bit_weights, geom)
                if pkt is not None:
                    expected_total = pkt[1]
                    if pkt[0] not in found:
                        found[pkt[0]] = pkt
                        rs_fixed += pkt[3]
                    else:
                        dupes += 1
                else:
                    corrupt += 1
                bit_scores = [0.0] * _CODEWORD_BITS
                bit_weights = [0.0] * _CODEWORD_BITS
                frame_in_pkt = 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()

    if expected_total is None:
        raise ValueError("No valid stego-chroma payload found in video")
    if len(found) < expected_total:
        raise ValueError(f"Incomplete stego-chroma stream: recovered {len(found)}/{expected_total} packets")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_chroma_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_chroma_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-chroma"}


def decode_chroma_video(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, geom, info, rs_fixed, dupes, corrupt = _collect_chroma_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe_name = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe_name if output_path is None else (Path(output_path) / safe_name if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex, "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
        "elapsed_sec": time.perf_counter() - t0, "filename": safe_name, "stream": _stream_info(info, geom),
        "rs_corrected_bytes": rs_fixed, "duplicate_frames_skipped": dupes, "corrupt_frames_skipped": corrupt,
        "stego_mode": "stego-chroma", "encrypted": env.is_encrypted, "compression": env.compression,
        "stored_size": env.stored_size, "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

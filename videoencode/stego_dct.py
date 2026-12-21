"""Perceptual Walsh-Hadamard QIM cover-video steganography codec.

Modulates 3 mutually orthogonal, zero-mean AC projections across the four
(B/2)×(B/2) quadrants of each B×B luma (Y) block using key-dithered
Quantization Index Modulation (QIM):

    h = (m00 - m01 + m10 - m11) / 2
    v = (m00 + m01 - m10 - m11) / 2
    d = (m00 - m01 - m10 + m11) / 2

Because the projections align natively with H.264/HEVC 4×4 and 8×8 transforms
and preserve average block brightness, the hidden signal survives lossy H.264
re-encoding (CRF 22–28) while staying visually clean.

Pure Python 3.13 + stdlib (no NumPy required), using C-speed ``bytes.translate``
clamp LUTs for quadrant pixel updates and byte-interleaved Reed-Solomon FEC
from ``rs_codec.py``.
"""

from __future__ import annotations

from concurrent.futures import ProcessPoolExecutor
import hashlib
import math
import os
import random
import shutil
import struct
import subprocess
import threading
import time
import zlib
from collections import deque
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Any, BinaryIO

from .hwaccel import build_hwaccel_decode_args, build_video_encode_args
from .presets import EncodeConfig
from .rs_codec import RSUncorrectableError, rs_decode_block, rs_encode_block
from .stego_envelope import (
    EnvelopeData,
    atomic_write_bytes,
    derive_channel_seed,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from .stego_sei import _probe_cover

STG_FRAME_MAGIC = b"VSTG"
STG_FRAME_VERSION = 1
STG_FRAME_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
STG_FRAME_HDR_SIZE = STG_FRAME_HDR_STRUCT.size  # 22 bytes

_TV_MIN = 16
_TV_MAX = 235

# Precompute 256-byte clamp LUTs for delta in [-128, 128]
_SHIFT_LUTS: dict[int, bytes] = {
    d: bytes(min(_TV_MAX, max(_TV_MIN, x + d)) for x in range(256))
    for d in range(-128, 129)
}


@dataclass(frozen=True)
class StegoProfile:
    name: str
    profile_id: int
    block_size: int
    bits_per_block: int
    qim_delta: int
    rs_nsym: int
    default_crf: int
    smooth: bool = False

    def for_dims(self, width: int, height: int) -> StegoFrameGeometry:
        return StegoFrameGeometry(self, width, height)


STEGO_PROFILES: dict[str, StegoProfile] = {
    "stego-high": StegoProfile(
        name="stego-high",
        profile_id=1,
        block_size=8,
        bits_per_block=3,
        qim_delta=22,
        rs_nsym=48,
        default_crf=17,
    ),
    "stego-balanced": StegoProfile(
        name="stego-balanced",
        profile_id=2,
        block_size=16,
        bits_per_block=3,
        qim_delta=24,
        rs_nsym=64,
        default_crf=18,
    ),
    "stego-robust": StegoProfile(
        name="stego-robust",
        profile_id=3,
        block_size=16,
        bits_per_block=2,
        qim_delta=30,
        rs_nsym=92,
        default_crf=18,
    ),
    "stego-stealth": StegoProfile(
        name="stego-stealth",
        profile_id=4,
        block_size=16,
        bits_per_block=2,
        qim_delta=12,
        rs_nsym=96,
        default_crf=16,
        smooth=True,
    ),
}

_PROFILE_ORDER: tuple[StegoProfile, ...] = (
    STEGO_PROFILES["stego-balanced"],
    STEGO_PROFILES["stego-stealth"],
    STEGO_PROFILES["stego-high"],
    STEGO_PROFILES["stego-robust"],
)


class StegoFrameGeometry:
    def __init__(self, profile: StegoProfile, width: int, height: int) -> None:
        self.profile = profile
        self.width = width
        self.height = height
        self.bs = profile.block_size
        self.half = self.bs // 2
        self.q_pixels = self.half * self.half
        self.cols = width // self.bs
        self.rows = height // self.bs
        self.num_blocks = self.cols * self.rows
        self.total_bits = self.num_blocks * profile.bits_per_block
        self.total_bytes = self.total_bits // 8
        self.num_codewords = self.total_bytes // 255
        self.data_per_cw = 255 - profile.rs_nsym
        self.rs_data_bytes = self.num_codewords * self.data_per_cw
        self.rs_total_bytes = self.num_codewords * 255
        self.payload_cap = max(0, self.rs_data_bytes - STG_FRAME_HDR_SIZE)


@dataclass(frozen=True)
class StegoFramePacket:
    profile: StegoProfile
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


def _write_all(stream: BinaryIO, data: bytes) -> None:
    mv = memoryview(data)
    written = 0
    total = len(mv)
    while written < total:
        n = stream.write(mv[written:])
        if n is None or n == 0:
            raise BrokenPipeError("FFmpeg stdin closed unexpectedly")
        written += n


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


# ---------------------------------------------------------------------------
# Key-seeded permutation & dither cache
# ---------------------------------------------------------------------------

# Precomputed byte -> tuple of 8 MSB-first bit ints (0/1)
_BYTE_TO_BITS: tuple[tuple[int, ...], ...] = tuple(
    tuple((v >> shift) & 1 for shift in range(7, -1, -1))
    for v in range(256)
)

_PLAN_CACHE: dict[
    tuple[int, int, int, int, int, int, bytes],
    tuple[tuple[int, ...], tuple[float, ...], tuple[float, ...]],
] = {}


def _get_block_plan(
    geom: StegoFrameGeometry,
    channel_seed: bytes,
) -> tuple[tuple[int, ...], tuple[float, ...], tuple[float, ...]]:
    """Return (block_offsets, dithers, norm_dithers) for the needed RS codeword bytes."""
    key = (
        geom.width,
        geom.height,
        geom.profile.profile_id,
        geom.profile.block_size,
        geom.profile.bits_per_block,
        geom.profile.qim_delta,
        channel_seed,
    )
    cached = _PLAN_CACHE.get(key)
    if cached is not None:
        return cached

    seed_int = int.from_bytes(
        hashlib.sha256(channel_seed + bytes([geom.profile.profile_id]) + struct.pack("<HH", geom.width, geom.height)).digest(),
        "big",
    )
    rng = random.Random(seed_int)

    # Permute all block indices so errors spread evenly across RS codewords
    all_blocks = list(range(geom.num_blocks))
    rng.shuffle(all_blocks)

    bpb = geom.profile.bits_per_block
    needed_bits = geom.rs_total_bytes * 8
    needed_blocks = (needed_bits + bpb - 1) // bpb
    cols = geom.cols
    bs = geom.bs
    width = geom.width
    bs_stride = bs * width
    block_offsets = tuple(
        (blk // cols) * bs_stride + (blk % cols) * bs
        for blk in all_blocks[:needed_blocks]
    )

    delta = float(geom.profile.qim_delta)
    inv_delta = 1.0 / delta
    dithers = tuple(rng.random() * delta for _ in range(needed_blocks * bpb))
    norm_dithers = tuple(d * inv_delta for d in dithers)

    # Bound cache size
    if len(_PLAN_CACHE) > 8:
        _PLAN_CACHE.clear()
    plan = (block_offsets, dithers, norm_dithers)
    _PLAN_CACHE[key] = plan
    return plan


# ---------------------------------------------------------------------------
# QIM embedding & extraction on Y plane
# ---------------------------------------------------------------------------


def _quadrant_sums(plane: bytes | bytearray, base: int, width: int, half: int) -> tuple[int, int, int, int]:
    """Sum the four (half x half) quadrants starting at top-left byte offset base."""
    if half == 4:
        r0 = base
        r1 = r0 + width
        r2 = r1 + width
        r3 = r2 + width
        r4 = r3 + width
        r5 = r4 + width
        r6 = r5 + width
        r7 = r6 + width
        s00 = (
            sum(plane[r0 : r0 + 4])
            + sum(plane[r1 : r1 + 4])
            + sum(plane[r2 : r2 + 4])
            + sum(plane[r3 : r3 + 4])
        )
        s01 = (
            sum(plane[r0 + 4 : r0 + 8])
            + sum(plane[r1 + 4 : r1 + 8])
            + sum(plane[r2 + 4 : r2 + 8])
            + sum(plane[r3 + 4 : r3 + 8])
        )
        s10 = (
            sum(plane[r4 : r4 + 4])
            + sum(plane[r5 : r5 + 4])
            + sum(plane[r6 : r6 + 4])
            + sum(plane[r7 : r7 + 4])
        )
        s11 = (
            sum(plane[r4 + 4 : r4 + 8])
            + sum(plane[r5 + 4 : r5 + 8])
            + sum(plane[r6 + 4 : r6 + 8])
            + sum(plane[r7 + 4 : r7 + 8])
        )
        return s00, s01, s10, s11

    if half == 8:
        r0 = base
        r1 = r0 + width
        r2 = r1 + width
        r3 = r2 + width
        r4 = r3 + width
        r5 = r4 + width
        r6 = r5 + width
        r7 = r6 + width
        s00 = (
            sum(plane[r0 : r0 + 8])
            + sum(plane[r1 : r1 + 8])
            + sum(plane[r2 : r2 + 8])
            + sum(plane[r3 : r3 + 8])
            + sum(plane[r4 : r4 + 8])
            + sum(plane[r5 : r5 + 8])
            + sum(plane[r6 : r6 + 8])
            + sum(plane[r7 : r7 + 8])
        )
        s01 = (
            sum(plane[r0 + 8 : r0 + 16])
            + sum(plane[r1 + 8 : r1 + 16])
            + sum(plane[r2 + 8 : r2 + 16])
            + sum(plane[r3 + 8 : r3 + 16])
            + sum(plane[r4 + 8 : r4 + 16])
            + sum(plane[r5 + 8 : r5 + 16])
            + sum(plane[r6 + 8 : r6 + 16])
            + sum(plane[r7 + 8 : r7 + 16])
        )
        r8 = r7 + width
        r9 = r8 + width
        r10 = r9 + width
        r11 = r10 + width
        r12 = r11 + width
        r13 = r12 + width
        r14 = r13 + width
        r15 = r14 + width
        s10 = (
            sum(plane[r8 : r8 + 8])
            + sum(plane[r9 : r9 + 8])
            + sum(plane[r10 : r10 + 8])
            + sum(plane[r11 : r11 + 8])
            + sum(plane[r12 : r12 + 8])
            + sum(plane[r13 : r13 + 8])
            + sum(plane[r14 : r14 + 8])
            + sum(plane[r15 : r15 + 8])
        )
        s11 = (
            sum(plane[r8 + 8 : r8 + 16])
            + sum(plane[r9 + 8 : r9 + 16])
            + sum(plane[r10 + 8 : r10 + 16])
            + sum(plane[r11 + 8 : r11 + 16])
            + sum(plane[r12 + 8 : r12 + 16])
            + sum(plane[r13 + 8 : r13 + 16])
            + sum(plane[r14 + 8 : r14 + 16])
            + sum(plane[r15 + 8 : r15 + 16])
        )
        return s00, s01, s10, s11

    bs = half * 2
    s00 = 0
    s01 = 0
    row_off = base
    for _ in range(half):
        s00 += sum(plane[row_off : row_off + half])
        s01 += sum(plane[row_off + half : row_off + bs])
        row_off += width
    s10 = 0
    s11 = 0
    for _ in range(half):
        s10 += sum(plane[row_off : row_off + half])
        s11 += sum(plane[row_off + half : row_off + bs])
        row_off += width
    return s00, s01, s10, s11


_SMOOTH_BASIS_CACHE: dict[int, tuple[tuple[float, ...], tuple[float, ...], float]] = {}


def _get_smooth_basis(bs: int) -> tuple[tuple[float, ...], tuple[float, ...], float]:
    """Return cached separable 2D sine basis (w1, w2, inv_norm) for zero-seam blocks."""
    cached = _SMOOTH_BASIS_CACHE.get(bs)
    if cached is not None:
        return cached
    w1 = tuple(math.sin(math.pi * (i + 0.5) / bs) for i in range(bs))
    w2 = tuple(math.sin(2.0 * math.pi * (i + 0.5) / bs) for i in range(bs))
    norm = sum(v * v for v in w1) * sum(v * v for v in w2)
    basis = (w1, w2, 1.0 / norm)
    _SMOOTH_BASIS_CACHE[bs] = basis
    return basis


def _embed_bytes_smooth_in_y_plane(
    y_plane: bytes,
    packet_bytes: bytes,
    geom: StegoFrameGeometry,
    channel_seed: bytes,
) -> bytes:
    """Embed RS codeword bytes using zero-seam separable 2D sine-windowed QIM."""
    block_offsets, dithers, _norm_dithers = _get_block_plan(geom, channel_seed)
    width = geom.width
    bs = geom.bs
    w1, w2, inv_norm = _get_smooth_basis(bs)
    delta = float(geom.profile.qim_delta)
    inv_delta = 1.0 / delta
    half_delta = delta * 0.5

    b2b = _BYTE_TO_BITS
    bits: list[int] = []
    extend = bits.extend
    for byte_val in packet_bytes:
        extend(b2b[byte_val])
    total_bits = len(bits)

    out = bytearray(y_plane)
    n_active = len(block_offsets)
    bit_pos = 0
    tv_min = _TV_MIN
    tv_max = _TV_MAX
    tv_min_f = float(tv_min)
    tv_max_f = float(tv_max)
    sumprod = math.sumprod
    ceil = math.ceil

    for bi in range(n_active):
        if bit_pos >= total_bits:
            break
        base = block_offsets[bi]

        # Separable projection: inner dot products per row using C-speed math.sumprod
        ph_sum = 0.0
        pv_sum = 0.0
        ro = base
        for r in range(bs):
            row = out[ro : ro + bs]
            ph_sum += w1[r] * sumprod(row, w2)
            pv_sum += w2[r] * sumprod(row, w1)
            ro += width
        ph = ph_sum * inv_norm
        pv = pv_sum * inv_norm

        # Channel 0: H
        off0 = dithers[bit_pos] + (half_delta if bits[bit_pos] else 0.0)
        dh = round((ph - off0) * inv_delta) * delta + off0 - ph
        bit_pos += 1

        # Channel 1: V
        if bit_pos < total_bits:
            off1 = dithers[bit_pos] + (half_delta if bits[bit_pos] else 0.0)
            dv = round((pv - off1) * inv_delta) * delta + off1 - pv
            bit_pos += 1
        else:
            dv = 0.0

        if abs(dh) < 1e-6 and abs(dv) < 1e-6:
            continue

        # Compute modified block with exact anti-clipping DC offset tracking
        after_buf = [0.0] * (bs * bs)
        min_after = 1e9
        max_after = -1e9
        ro = base
        idx = 0
        for r in range(bs):
            a_h = dh * w1[r]
            a_v = dv * w2[r]
            for c in range(bs):
                after = out[ro + c] + (a_h * w2[c] + a_v * w1[c])
                after_buf[idx] = after
                if after < min_after:
                    min_after = after
                if after > max_after:
                    max_after = after
                idx += 1
            ro += width

        dc = 0.0
        if min_after < tv_min_f:
            dc = float(ceil(tv_min_f - min_after))
        elif max_after > tv_max_f:
            dc = -float(ceil(max_after - tv_max_f))

        ro = base
        idx = 0
        if dc:
            for r in range(bs):
                row_bytes = bytearray(bs)
                for c in range(bs):
                    v = round(after_buf[idx] + dc)
                    row_bytes[c] = tv_min if v < tv_min else (tv_max if v > tv_max else v)
                    idx += 1
                out[ro : ro + bs] = row_bytes
                ro += width
        else:
            for r in range(bs):
                row_bytes = bytearray(bs)
                for c in range(bs):
                    v = round(after_buf[idx])
                    row_bytes[c] = tv_min if v < tv_min else (tv_max if v > tv_max else v)
                    idx += 1
                out[ro : ro + bs] = row_bytes
                ro += width

    return bytes(out)


def _extract_phases_smooth_from_y_plane(
    y_plane: bytes,
    geom: StegoFrameGeometry,
    channel_seed: bytes,
) -> list[float]:
    """Extract normalized QIM phases in [0.0, 1.0) for each bit of a smooth block frame."""
    block_offsets, _dithers, norm_dithers = _get_block_plan(geom, channel_seed)
    width = geom.width
    bs = geom.bs
    w1, w2, inv_norm = _get_smooth_basis(bs)
    inv_delta = 1.0 / float(geom.profile.qim_delta)
    scale = inv_norm * inv_delta
    total_bits = geom.rs_total_bytes * 8

    phases = [0.0] * total_bits
    n_active = len(block_offsets)
    bit_pos = 0
    sumprod = math.sumprod

    for bi in range(n_active):
        if bit_pos >= total_bits:
            break
        base = block_offsets[bi]
        ph_sum = 0.0
        pv_sum = 0.0
        ro = base
        for r in range(bs):
            row = y_plane[ro : ro + bs]
            ph_sum += w1[r] * sumprod(row, w2)
            pv_sum += w2[r] * sumprod(row, w1)
            ro += width

        phases[bit_pos] = (ph_sum * scale - norm_dithers[bit_pos]) % 1.0
        bit_pos += 1
        if bit_pos < total_bits:
            phases[bit_pos] = (pv_sum * scale - norm_dithers[bit_pos]) % 1.0
            bit_pos += 1

    return phases


def _phases_to_bytes(phases: list[float], total_bytes: int) -> bytes:
    out = bytearray(total_bytes)
    total_bits = total_bytes * 8
    for bit_pos in range(total_bits):
        if 0.25 <= phases[bit_pos] < 0.75:
            out[bit_pos >> 3] |= 1 << (7 - (bit_pos & 7))
    return bytes(out)


def _soft_combine_phases_to_bytes(phase_frames: list[list[float]], total_bytes: int) -> bytes:
    """Combine multiple repeated frames' QIM phases via circular mean projection."""
    out = bytearray(total_bytes)
    total_bits = total_bytes * 8
    two_pi = 2.0 * math.pi
    cos = math.cos
    for bit_pos in range(total_bits):
        score = 0.0
        for pf in phase_frames:
            score += cos(two_pi * pf[bit_pos])
        if score < 0.0:
            out[bit_pos >> 3] |= 1 << (7 - (bit_pos & 7))
    return bytes(out)


def _embed_bytes_in_y_plane(
    y_plane: bytes,
    packet_bytes: bytes,
    geom: StegoFrameGeometry,
    channel_seed: bytes,
) -> bytes:
    """Embed byte-interleaved RS codeword bytes into a Y plane via dithered QIM."""
    if geom.profile.smooth:
        return _embed_bytes_smooth_in_y_plane(y_plane, packet_bytes, geom, channel_seed)
    block_offsets, dithers, _norm_dithers = _get_block_plan(geom, channel_seed)
    width = geom.width
    half = geom.half
    q_inv = 1.0 / geom.q_pixels
    half_q_inv = 0.5 * q_inv
    delta = float(geom.profile.qim_delta)
    inv_delta = 1.0 / delta
    half_delta = delta * 0.5
    bpb = geom.profile.bits_per_block

    b2b = _BYTE_TO_BITS
    bits: list[int] = []
    extend = bits.extend
    for byte_val in packet_bytes:
        extend(b2b[byte_val])
    total_bits = len(bits)

    out = bytearray(y_plane)
    shift_luts = _SHIFT_LUTS
    n_active = len(block_offsets)
    bit_pos = 0
    tv_min = _TV_MIN
    tv_max = _TV_MAX

    for bi in range(n_active):
        if bit_pos >= total_bits:
            break
        base = block_offsets[bi]

        if half == 4:
            r0 = base
            r1 = r0 + width
            r2 = r1 + width
            r3 = r2 + width
            r4 = r3 + width
            r5 = r4 + width
            r6 = r5 + width
            r7 = r6 + width
            s00 = sum(out[r0 : r0 + 4]) + sum(out[r1 : r1 + 4]) + sum(out[r2 : r2 + 4]) + sum(out[r3 : r3 + 4])
            s01 = sum(out[r0 + 4 : r0 + 8]) + sum(out[r1 + 4 : r1 + 8]) + sum(out[r2 + 4 : r2 + 8]) + sum(out[r3 + 4 : r3 + 8])
            s10 = sum(out[r4 : r4 + 4]) + sum(out[r5 : r5 + 4]) + sum(out[r6 : r6 + 4]) + sum(out[r7 : r7 + 4])
            s11 = sum(out[r4 + 4 : r4 + 8]) + sum(out[r5 + 4 : r5 + 8]) + sum(out[r6 + 4 : r6 + 8]) + sum(out[r7 + 4 : r7 + 8])
        elif half == 8:
            r0 = base
            r1 = r0 + width
            r2 = r1 + width
            r3 = r2 + width
            r4 = r3 + width
            r5 = r4 + width
            r6 = r5 + width
            r7 = r6 + width
            s00 = (
                sum(out[r0 : r0 + 8]) + sum(out[r1 : r1 + 8]) + sum(out[r2 : r2 + 8]) + sum(out[r3 : r3 + 8])
                + sum(out[r4 : r4 + 8]) + sum(out[r5 : r5 + 8]) + sum(out[r6 : r6 + 8]) + sum(out[r7 : r7 + 8])
            )
            s01 = (
                sum(out[r0 + 8 : r0 + 16]) + sum(out[r1 + 8 : r1 + 16]) + sum(out[r2 + 8 : r2 + 16]) + sum(out[r3 + 8 : r3 + 16])
                + sum(out[r4 + 8 : r4 + 16]) + sum(out[r5 + 8 : r5 + 16]) + sum(out[r6 + 8 : r6 + 16]) + sum(out[r7 + 8 : r7 + 16])
            )
            r8 = r7 + width
            r9 = r8 + width
            r10 = r9 + width
            r11 = r10 + width
            r12 = r11 + width
            r13 = r12 + width
            r14 = r13 + width
            r15 = r14 + width
            s10 = (
                sum(out[r8 : r8 + 8]) + sum(out[r9 : r9 + 8]) + sum(out[r10 : r10 + 8]) + sum(out[r11 : r11 + 8])
                + sum(out[r12 : r12 + 8]) + sum(out[r13 : r13 + 8]) + sum(out[r14 : r14 + 8]) + sum(out[r15 : r15 + 8])
            )
            s11 = (
                sum(out[r8 + 8 : r8 + 16]) + sum(out[r9 + 8 : r9 + 16]) + sum(out[r10 + 8 : r10 + 16]) + sum(out[r11 + 8 : r11 + 16])
                + sum(out[r12 + 8 : r12 + 16]) + sum(out[r13 + 8 : r13 + 16]) + sum(out[r14 + 8 : r14 + 16]) + sum(out[r15 + 8 : r15 + 16])
            )
        else:
            s00, s01, s10, s11 = _quadrant_sums(out, base, width, half)

        # Orthogonal zero-mean AC projections directly from quadrant sums
        h = (s00 - s01 + s10 - s11) * half_q_inv
        v = (s00 + s01 - s10 - s11) * half_q_inv

        # Channel 0: H
        off0 = dithers[bit_pos] + (half_delta if bits[bit_pos] else 0.0)
        dh = round((h - off0) * inv_delta) * delta + off0 - h
        bit_pos += 1

        # Channel 1: V
        if bit_pos < total_bits:
            off1 = dithers[bit_pos] + (half_delta if bits[bit_pos] else 0.0)
            dv = round((v - off1) * inv_delta) * delta + off1 - v
            bit_pos += 1
        else:
            dv = 0.0

        # Channel 2 (optional): D
        if bpb == 3 and bit_pos < total_bits:
            d_proj = (s00 - s01 - s10 + s11) * half_q_inv
            off2 = dithers[bit_pos] + (half_delta if bits[bit_pos] else 0.0)
            dd = round((d_proj - off2) * inv_delta) * delta + off2 - d_proj
            bit_pos += 1
        else:
            dd = 0.0

        # Inverse transform back to the 4 quadrant deltas
        dm00 = int(round((dh + dv + dd) * 0.5))
        dm01 = int(round((-dh + dv - dd) * 0.5))
        dm10 = int(round((dh - dv - dd) * 0.5))
        dm11 = int(round((-dh - dv + dd) * 0.5))

        if not (dm00 or dm01 or dm10 or dm11):
            continue

        # Anti-clipping DC offset (leaves zero-mean AC projections unchanged)
        a00 = s00 * q_inv + dm00
        a01 = s01 * q_inv + dm01
        a10 = s10 * q_inv + dm10
        a11 = s11 * q_inv + dm11
        min_after = min(a00, a01, a10, a11)
        max_after = max(a00, a01, a10, a11)
        dc = 0
        if min_after < tv_min:
            dc = int(math.ceil(tv_min - min_after))
        elif max_after > tv_max:
            dc = -int(math.ceil(max_after - tv_max))
        if dc:
            dm00 += dc
            dm01 += dc
            dm10 += dc
            dm11 += dc

        if dm00 < -128:
            dm00 = -128
        elif dm00 > 128:
            dm00 = 128
        if dm01 < -128:
            dm01 = -128
        elif dm01 > 128:
            dm01 = 128
        if dm10 < -128:
            dm10 = -128
        elif dm10 > 128:
            dm10 = 128
        if dm11 < -128:
            dm11 = -128
        elif dm11 > 128:
            dm11 = 128

        if not (dm00 or dm01 or dm10 or dm11):
            continue

        # Apply updates using C-speed bytes.translate clamp LUTs
        lut00 = shift_luts[dm00] if dm00 else None
        lut01 = shift_luts[dm01] if dm01 else None
        lut10 = shift_luts[dm10] if dm10 else None
        lut11 = shift_luts[dm11] if dm11 else None

        if half == 4:
            if lut00:
                out[r0 : r0 + 4] = out[r0 : r0 + 4].translate(lut00)
                out[r1 : r1 + 4] = out[r1 : r1 + 4].translate(lut00)
                out[r2 : r2 + 4] = out[r2 : r2 + 4].translate(lut00)
                out[r3 : r3 + 4] = out[r3 : r3 + 4].translate(lut00)
            if lut01:
                out[r0 + 4 : r0 + 8] = out[r0 + 4 : r0 + 8].translate(lut01)
                out[r1 + 4 : r1 + 8] = out[r1 + 4 : r1 + 8].translate(lut01)
                out[r2 + 4 : r2 + 8] = out[r2 + 4 : r2 + 8].translate(lut01)
                out[r3 + 4 : r3 + 8] = out[r3 + 4 : r3 + 8].translate(lut01)
            if lut10:
                out[r4 : r4 + 4] = out[r4 : r4 + 4].translate(lut10)
                out[r5 : r5 + 4] = out[r5 : r5 + 4].translate(lut10)
                out[r6 : r6 + 4] = out[r6 : r6 + 4].translate(lut10)
                out[r7 : r7 + 4] = out[r7 : r7 + 4].translate(lut10)
            if lut11:
                out[r4 + 4 : r4 + 8] = out[r4 + 4 : r4 + 8].translate(lut11)
                out[r5 + 4 : r5 + 8] = out[r5 + 4 : r5 + 8].translate(lut11)
                out[r6 + 4 : r6 + 8] = out[r6 + 4 : r6 + 8].translate(lut11)
                out[r7 + 4 : r7 + 8] = out[r7 + 4 : r7 + 8].translate(lut11)
        elif half == 8:
            if lut00:
                out[r0 : r0 + 8] = out[r0 : r0 + 8].translate(lut00)
                out[r1 : r1 + 8] = out[r1 : r1 + 8].translate(lut00)
                out[r2 : r2 + 8] = out[r2 : r2 + 8].translate(lut00)
                out[r3 : r3 + 8] = out[r3 : r3 + 8].translate(lut00)
                out[r4 : r4 + 8] = out[r4 : r4 + 8].translate(lut00)
                out[r5 : r5 + 8] = out[r5 : r5 + 8].translate(lut00)
                out[r6 : r6 + 8] = out[r6 : r6 + 8].translate(lut00)
                out[r7 : r7 + 8] = out[r7 : r7 + 8].translate(lut00)
            if lut01:
                out[r0 + 8 : r0 + 16] = out[r0 + 8 : r0 + 16].translate(lut01)
                out[r1 + 8 : r1 + 16] = out[r1 + 8 : r1 + 16].translate(lut01)
                out[r2 + 8 : r2 + 16] = out[r2 + 8 : r2 + 16].translate(lut01)
                out[r3 + 8 : r3 + 16] = out[r3 + 8 : r3 + 16].translate(lut01)
                out[r4 + 8 : r4 + 16] = out[r4 + 8 : r4 + 16].translate(lut01)
                out[r5 + 8 : r5 + 16] = out[r5 + 8 : r5 + 16].translate(lut01)
                out[r6 + 8 : r6 + 16] = out[r6 + 8 : r6 + 16].translate(lut01)
                out[r7 + 8 : r7 + 16] = out[r7 + 8 : r7 + 16].translate(lut01)
            if lut10:
                out[r8 : r8 + 8] = out[r8 : r8 + 8].translate(lut10)
                out[r9 : r9 + 8] = out[r9 : r9 + 8].translate(lut10)
                out[r10 : r10 + 8] = out[r10 : r10 + 8].translate(lut10)
                out[r11 : r11 + 8] = out[r11 : r11 + 8].translate(lut10)
                out[r12 : r12 + 8] = out[r12 : r12 + 8].translate(lut10)
                out[r13 : r13 + 8] = out[r13 : r13 + 8].translate(lut10)
                out[r14 : r14 + 8] = out[r14 : r14 + 8].translate(lut10)
                out[r15 : r15 + 8] = out[r15 : r15 + 8].translate(lut10)
            if lut11:
                out[r8 + 8 : r8 + 16] = out[r8 + 8 : r8 + 16].translate(lut11)
                out[r9 + 8 : r9 + 16] = out[r9 + 8 : r9 + 16].translate(lut11)
                out[r10 + 8 : r10 + 16] = out[r10 + 8 : r10 + 16].translate(lut11)
                out[r11 + 8 : r11 + 16] = out[r11 + 8 : r11 + 16].translate(lut11)
                out[r12 + 8 : r12 + 16] = out[r12 + 8 : r12 + 16].translate(lut11)
                out[r13 + 8 : r13 + 16] = out[r13 + 8 : r13 + 16].translate(lut11)
                out[r14 + 8 : r14 + 16] = out[r14 + 8 : r14 + 16].translate(lut11)
                out[r15 + 8 : r15 + 16] = out[r15 + 8 : r15 + 16].translate(lut11)
        else:
            if lut00 or lut01:
                row_off = base
                for _ in range(half):
                    if lut00:
                        out[row_off : row_off + half] = out[row_off : row_off + half].translate(lut00)
                    if lut01:
                        s = row_off + half
                        out[s : s + half] = out[s : s + half].translate(lut01)
                    row_off += width
            if lut10 or lut11:
                row_off = base + half * width
                for _ in range(half):
                    if lut10:
                        out[row_off : row_off + half] = out[row_off : row_off + half].translate(lut10)
                    if lut11:
                        s = row_off + half
                        out[s : s + half] = out[s : s + half].translate(lut11)
                    row_off += width

    return bytes(out)


def _extract_bytes_from_y_plane(
    y_plane: bytes,
    geom: StegoFrameGeometry,
    channel_seed: bytes,
) -> bytes:
    """Extract raw byte-interleaved RS codeword bytes from a Y plane via dithered QIM."""
    if geom.profile.smooth:
        phases = _extract_phases_smooth_from_y_plane(y_plane, geom, channel_seed)
        return _phases_to_bytes(phases, geom.rs_total_bytes)
    block_offsets, _dithers, norm_dithers = _get_block_plan(geom, channel_seed)
    width = geom.width
    half = geom.half
    scale = 0.5 / (geom.q_pixels * float(geom.profile.qim_delta))
    bpb = geom.profile.bits_per_block
    total_bytes = geom.rs_total_bytes
    total_bits = total_bytes * 8

    out = bytearray(total_bytes)
    n_active = len(block_offsets)
    bit_pos = 0

    for bi in range(n_active):
        if bit_pos >= total_bits:
            break
        base = block_offsets[bi]
        if half == 4:
            r0 = base
            r1 = r0 + width
            r2 = r1 + width
            r3 = r2 + width
            r4 = r3 + width
            r5 = r4 + width
            r6 = r5 + width
            r7 = r6 + width
            s00 = sum(y_plane[r0 : r0 + 4]) + sum(y_plane[r1 : r1 + 4]) + sum(y_plane[r2 : r2 + 4]) + sum(y_plane[r3 : r3 + 4])
            s01 = sum(y_plane[r0 + 4 : r0 + 8]) + sum(y_plane[r1 + 4 : r1 + 8]) + sum(y_plane[r2 + 4 : r2 + 8]) + sum(y_plane[r3 + 4 : r3 + 8])
            s10 = sum(y_plane[r4 : r4 + 4]) + sum(y_plane[r5 : r5 + 4]) + sum(y_plane[r6 : r6 + 4]) + sum(y_plane[r7 : r7 + 4])
            s11 = sum(y_plane[r4 + 4 : r4 + 8]) + sum(y_plane[r5 + 4 : r5 + 8]) + sum(y_plane[r6 + 4 : r6 + 8]) + sum(y_plane[r7 + 4 : r7 + 8])
        elif half == 8:
            r0 = base
            r1 = r0 + width
            r2 = r1 + width
            r3 = r2 + width
            r4 = r3 + width
            r5 = r4 + width
            r6 = r5 + width
            r7 = r6 + width
            s00 = (
                sum(y_plane[r0 : r0 + 8]) + sum(y_plane[r1 : r1 + 8]) + sum(y_plane[r2 : r2 + 8]) + sum(y_plane[r3 : r3 + 8])
                + sum(y_plane[r4 : r4 + 8]) + sum(y_plane[r5 : r5 + 8]) + sum(y_plane[r6 : r6 + 8]) + sum(y_plane[r7 : r7 + 8])
            )
            s01 = (
                sum(y_plane[r0 + 8 : r0 + 16]) + sum(y_plane[r1 + 8 : r1 + 16]) + sum(y_plane[r2 + 8 : r2 + 16]) + sum(y_plane[r3 + 8 : r3 + 16])
                + sum(y_plane[r4 + 8 : r4 + 16]) + sum(y_plane[r5 + 8 : r5 + 16]) + sum(y_plane[r6 + 8 : r6 + 16]) + sum(y_plane[r7 + 8 : r7 + 16])
            )
            r8 = r7 + width
            r9 = r8 + width
            r10 = r9 + width
            r11 = r10 + width
            r12 = r11 + width
            r13 = r12 + width
            r14 = r13 + width
            r15 = r14 + width
            s10 = (
                sum(y_plane[r8 : r8 + 8]) + sum(y_plane[r9 : r9 + 8]) + sum(y_plane[r10 : r10 + 8]) + sum(y_plane[r11 : r11 + 8])
                + sum(y_plane[r12 : r12 + 8]) + sum(y_plane[r13 : r13 + 8]) + sum(y_plane[r14 : r14 + 8]) + sum(y_plane[r15 : r15 + 8])
            )
            s11 = (
                sum(y_plane[r8 + 8 : r8 + 16]) + sum(y_plane[r9 + 8 : r9 + 16]) + sum(y_plane[r10 + 8 : r10 + 16]) + sum(y_plane[r11 + 8 : r11 + 16])
                + sum(y_plane[r12 + 8 : r12 + 16]) + sum(y_plane[r13 + 8 : r13 + 16]) + sum(y_plane[r14 + 8 : r14 + 16]) + sum(y_plane[r15 + 8 : r15 + 16])
            )
        else:
            s00, s01, s10, s11 = _quadrant_sums(y_plane, base, width, half)

        # Channel 0: H
        ph0 = ((s00 - s01 + s10 - s11) * scale - norm_dithers[bit_pos]) % 1.0
        if 0.25 <= ph0 < 0.75:
            out[bit_pos >> 3] |= 1 << (7 - (bit_pos & 7))
        bit_pos += 1

        # Channel 1: V
        if bit_pos < total_bits:
            ph1 = ((s00 + s01 - s10 - s11) * scale - norm_dithers[bit_pos]) % 1.0
            if 0.25 <= ph1 < 0.75:
                out[bit_pos >> 3] |= 1 << (7 - (bit_pos & 7))
            bit_pos += 1

        # Channel 2 (optional): D
        if bpb == 3 and bit_pos < total_bits:
            ph2 = ((s00 - s01 - s10 + s11) * scale - norm_dithers[bit_pos]) % 1.0
            if 0.25 <= ph2 < 0.75:
                out[bit_pos >> 3] |= 1 << (7 - (bit_pos & 7))
            bit_pos += 1

    return bytes(out)


# Process-pool worker state for parallel QIM embedding across CPU cores
_WORKER_GEOM: StegoFrameGeometry | None = None
_WORKER_SEED: bytes = b""
_WORKER_PACKETS: list[bytes] = []


def _init_embed_worker(
    profile: StegoProfile,
    width: int,
    height: int,
    channel_seed: bytes,
    packets: list[bytes],
) -> None:
    global _WORKER_GEOM, _WORKER_SEED, _WORKER_PACKETS
    _WORKER_GEOM = profile.for_dims(width, height)
    _WORKER_SEED = channel_seed
    _WORKER_PACKETS = packets
    # Warm up block plan cache once per worker
    _get_block_plan(_WORKER_GEOM, _WORKER_SEED)


def _embed_frame_worker(args: tuple[bytes, int]) -> bytes:
    y_plane, pkt_idx = args
    assert _WORKER_GEOM is not None
    return _embed_bytes_in_y_plane(y_plane, _WORKER_PACKETS[pkt_idx], _WORKER_GEOM, _WORKER_SEED)


# ---------------------------------------------------------------------------
# Per-frame packet framing with Reed-Solomon FEC
# ---------------------------------------------------------------------------


def _encode_stego_packet(
    payload: bytes,
    frame_idx: int,
    total_frames: int,
    geom: StegoFrameGeometry,
) -> bytes:
    if len(payload) > geom.payload_cap:
        raise ValueError(
            f"Stego frame payload ({len(payload)} B) exceeds capacity ({geom.payload_cap} B)"
        )
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = STG_FRAME_HDR_STRUCT.pack(
        STG_FRAME_MAGIC,
        STG_FRAME_VERSION,
        geom.profile.profile_id,
        geom.profile.rs_nsym,
        0,  # flags
        frame_idx,
        total_frames,
        len(payload),
        crc,
    )
    rs_data = hdr + payload
    if len(rs_data) < geom.rs_data_bytes:
        rs_data += bytes(geom.rs_data_bytes - len(rs_data))

    num_cw = geom.num_codewords
    k = geom.data_per_cw
    nsym = geom.profile.rs_nsym
    codewords = [
        rs_encode_block(rs_data[i * k : (i + 1) * k], nsym)
        for i in range(num_cw)
    ]

    interleaved = bytearray(num_cw * 255)
    for j, cw in enumerate(codewords):
        interleaved[j::num_cw] = cw
    return bytes(interleaved)


def _decode_stego_packet(
    raw_bytes: bytes,
    geom: StegoFrameGeometry,
) -> StegoFramePacket:
    num_cw = geom.num_codewords
    nsym = geom.profile.rs_nsym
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
    magic, version, profile_id, hdr_nsym, _flags, frame_idx, total_frames, payload_len, expected_crc = (
        STG_FRAME_HDR_STRUCT.unpack_from(rs_data, 0)
    )
    if magic != STG_FRAME_MAGIC:
        raise ValueError(f"Bad stego frame magic: {magic!r}")
    if version != STG_FRAME_VERSION:
        raise ValueError(f"Unsupported stego frame version: {version}")
    if profile_id != geom.profile.profile_id or hdr_nsym != geom.profile.rs_nsym:
        raise ValueError("Stego frame profile mismatch")
    if total_frames == 0 or frame_idx >= total_frames:
        raise ValueError(f"Invalid stego frame index {frame_idx}/{total_frames}")
    if payload_len > geom.payload_cap:
        raise ValueError(
            f"Stego frame payload_len ({payload_len}) exceeds capacity ({geom.payload_cap})"
        )

    payload = rs_data[STG_FRAME_HDR_SIZE : STG_FRAME_HDR_SIZE + payload_len]
    actual_crc = zlib.crc32(payload) & 0xFFFFFFFF
    if actual_crc != expected_crc:
        raise ValueError(
            f"Stego frame {frame_idx} CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )

    return StegoFramePacket(
        profile=geom.profile,
        frame_idx=frame_idx,
        total_frames=total_frames,
        payload=payload,
        rs_corrected_bytes=total_corrected,
    )


def _profile_from_config(config: EncodeConfig) -> StegoProfile:
    for prof in STEGO_PROFILES.values():
        if (
            prof.block_size == config.block_size
            and prof.bits_per_block == config.bits_per_block
            and prof.rs_nsym == config.rs_nsym
            and prof.smooth == config.smooth
        ):
            if config.qim_delta and config.qim_delta != prof.qim_delta:
                return StegoProfile(
                    name=prof.name,
                    profile_id=prof.profile_id,
                    block_size=prof.block_size,
                    bits_per_block=prof.bits_per_block,
                    qim_delta=config.qim_delta,
                    rs_nsym=prof.rs_nsym,
                    default_crf=config.crf or prof.default_crf,
                    smooth=prof.smooth,
                )
            return prof
    return StegoProfile(
        name="custom",
        profile_id=4 if config.smooth else 2,
        block_size=config.block_size,
        bits_per_block=config.bits_per_block,
        qim_delta=config.qim_delta or (12 if config.smooth else 18),
        rs_nsym=config.rs_nsym,
        default_crf=config.crf or (16 if config.smooth else 18),
        smooth=config.smooth,
    )


# ---------------------------------------------------------------------------
# Public API: Encode, Detect, Inspect, Decode
# ---------------------------------------------------------------------------


def encode_perceptual_file(
    input_path: str | Path | None,
    cover_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    *,
    text_data: str | None = None,
    filename: str | None = None,
    password: str | None = None,
    keyfile: str | Path | None = None,
    repeats: int = 2,
    crf: int | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Embed a file or text into a cover video's luma channel via QIM + RS FEC."""
    if text_data is None and input_path is None:
        raise ValueError("Provide either an input file or text payload")
    if repeats < 1:
        raise ValueError(f"repeats must be >= 1, got {repeats}")

    t0 = time.perf_counter()
    ffmpeg = _require_tool("ffmpeg")
    cover = Path(cover_path)
    out = Path(output_path)
    info = _probe_cover(cover)

    width = info["width"]
    height = info["height"]
    fps = info["fps"]
    profile = _profile_from_config(config)
    geom = profile.for_dims(width, height)
    if geom.num_codewords < 1 or geom.payload_cap <= 0:
        raise ValueError(
            f"Cover video ({width}x{height}) is too small for perceptual preset {profile.name!r}"
        )

    channel_seed = derive_channel_seed(password=password, keyfile=keyfile)
    resolved_crf = crf if crf is not None else (config.crf or profile.default_crf)

    _emit_progress(
        progress_cb,
        {
            "phase": "packaging",
            "percent": 5.0,
            "message": "Compressing and packaging stego envelope...",
        },
    )

    if text_data is not None:
        raw_payload = text_data.encode("utf-8")
        is_text = True
        in_label = filename or "message.txt"
        in_display = "<inline text>"
    else:
        assert input_path is not None
        in_p = Path(input_path)
        if not in_p.is_file():
            raise FileNotFoundError(f"Input file not found: {in_p}")
        raw_payload = in_p.read_bytes()
        is_text = False
        in_label = filename or in_p.name
        in_display = str(in_p)

    envelope_blob, env_meta = pack_envelope(
        raw_payload,
        filename=in_label,
        is_text=is_text,
        password=password,
        keyfile=keyfile,
    )

    unique_frames = max(1, math.ceil(len(envelope_blob) / geom.payload_cap))
    # Estimate available frames if ffprobe reported nb_frames or duration
    est_cover_frames = info.get("nb_frames")
    if est_cover_frames is None and info.get("duration_sec"):
        est_cover_frames = max(1, int(math.floor(info["duration_sec"] * fps)))

    if est_cover_frames is not None and unique_frames > est_cover_frames:
        need_sec = unique_frames / max(1, fps)
        have_sec = est_cover_frames / max(1, fps)
        raise ValueError(
            f"Payload ({len(envelope_blob):,} B after compression/encryption) requires "
            f"{unique_frames} frames (~{need_sec:.1f} s) at {profile.name}, "
            f"but cover video only has ~{est_cover_frames} frames (~{have_sec:.1f} s). "
            "Use a longer cover video, switch to stego-high, or use stego-sei."
        )

    # Pre-encode all unique RS-protected packets
    packets = [
        _encode_stego_packet(
            envelope_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap],
            i,
            unique_frames,
            geom,
        )
        for i in range(unique_frames)
    ]

    # Cap total repeated frames to available cover length if known
    target_embed_frames = unique_frames * repeats
    if est_cover_frames is not None:
        target_embed_frames = min(target_embed_frames, est_cover_frames)

    y_size = width * height
    uv_size = (width // 2) * (height // 2) * 2
    frame_size = y_size + uv_size

    out.parent.mkdir(parents=True, exist_ok=True)

    # Reader: decode cover video frames to raw YUV420p
    reader_cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        *build_hwaccel_decode_args(ffmpeg),
        "-i",
        str(cover),
        "-map",
        "0:v:0",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "pipe:1",
    ]
    # Writer: encode modified YUV420p video + copy original audio untouched
    writer_cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
        f"{width}x{height}",
        "-r",
        str(fps),
        "-color_range",
        "tv",
        "-i",
        "pipe:0",
        "-i",
        str(cover),
        "-map",
        "0:v:0",
        "-map",
        "1:a?",
        *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf),
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "tv",
        "-c:a",
        "copy",
        "-movflags",
        "+faststart",
        "-y",
        str(out),
    ]

    reader = subprocess.Popen(reader_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=1024 * 1024)
    writer = subprocess.Popen(writer_cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
    assert reader.stdout is not None
    assert writer.stdin is not None

    r_err: list[bytes] = []
    w_err: list[bytes] = []

    def _drain(stream: BinaryIO | None, target: list[bytes]) -> None:
        if stream is None:
            return
        while True:
            chunk = stream.read(65536)
            if not chunk:
                break
            target.append(chunk)

    t_r = threading.Thread(target=_drain, args=(reader.stderr, r_err), daemon=True)
    t_w = threading.Thread(target=_drain, args=(writer.stderr, w_err), daemon=True)
    t_r.start()
    t_w.start()

    frames_processed = 0
    embedded_frames = 0
    last_emit = 0.0
    stream_error: BaseException | None = None
    total_est = est_cover_frames or target_embed_frames

    def _emit_embed_progress() -> None:
        nonlocal last_emit
        if progress_cb is None:
            return
        now = time.monotonic()
        if now - last_emit >= 0.1 or frames_processed == total_est:
            last_emit = now
            pct = 10.0 + 85.0 * min(1.0, frames_processed / max(1, total_est))
            _emit_progress(
                progress_cb,
                {
                    "phase": "embedding",
                    "frame": frames_processed,
                    "total_frames": total_est,
                    "percent": round(pct, 1),
                    "elapsed_sec": round(time.perf_counter() - t0, 3),
                    "message": (
                        f"Embedding QIM frame {frames_processed}/{total_est}"
                        if frames_processed <= target_embed_frames
                        else f"Copying cover frame {frames_processed}/{total_est}"
                    ),
                },
            )

    use_pool = target_embed_frames >= 8 and (os.cpu_count() or 1) > 1
    max_workers = min(os.cpu_count() or 1, 6)
    window_size = max_workers * 2

    try:
        if use_pool:
            with ProcessPoolExecutor(
                max_workers=max_workers,
                initializer=_init_embed_worker,
                initargs=(profile, width, height, channel_seed, packets),
            ) as executor:
                pending: deque[tuple[Any, bytes]] = deque()
                read_idx = 0
                reader_eof = False

                while True:
                    # Fill bounded sliding window with embed frames
                    while not reader_eof and read_idx < target_embed_frames and len(pending) < window_size:
                        raw_frame = _read_exact(reader.stdout, frame_size)
                        if len(raw_frame) < frame_size:
                            reader_eof = True
                            break
                        pkt_idx = (
                            (read_idx * unique_frames) // target_embed_frames
                            if profile.smooth
                            else read_idx % unique_frames
                        )
                        fut = executor.submit(_embed_frame_worker, (raw_frame[:y_size], pkt_idx))
                        pending.append((fut, raw_frame[y_size:]))
                        read_idx += 1

                    if pending:
                        fut, uv_plane = pending.popleft()
                        y_mod = fut.result()
                        _write_all(writer.stdin, y_mod)
                        _write_all(writer.stdin, uv_plane)
                        embedded_frames += 1
                        frames_processed += 1
                        _emit_embed_progress()
                        continue

                    if reader_eof:
                        break

                    # Remaining pass-through cover frames after embedding finishes
                    raw_frame = _read_exact(reader.stdout, frame_size)
                    if len(raw_frame) < frame_size:
                        break
                    _write_all(writer.stdin, raw_frame)
                    frames_processed += 1
                    _emit_embed_progress()
        else:
            while True:
                raw_frame = _read_exact(reader.stdout, frame_size)
                if len(raw_frame) < frame_size:
                    break
                if frames_processed < target_embed_frames:
                    pkt_idx = (
                        (frames_processed * unique_frames) // target_embed_frames
                        if profile.smooth
                        else frames_processed % unique_frames
                    )
                    y_mod = _embed_bytes_in_y_plane(raw_frame[:y_size], packets[pkt_idx], geom, channel_seed)
                    _write_all(writer.stdin, y_mod)
                    _write_all(writer.stdin, raw_frame[y_size:])
                    embedded_frames += 1
                else:
                    _write_all(writer.stdin, raw_frame)
                frames_processed += 1
                _emit_embed_progress()
    except BaseException as exc:
        stream_error = exc
    finally:
        try:
            writer.stdin.close()
        except OSError:
            pass
        _terminate_proc(reader)
        w_rc = writer.wait()
        t_r.join(timeout=2)
        t_w.join(timeout=2)
        if writer.stderr and not writer.stderr.closed:
            writer.stderr.close()

    if stream_error is not None:
        w_msg = b"".join(w_err).decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"Perceptual QIM embed failed: {stream_error}\n{w_msg}")
    if w_rc != 0:
        w_msg = b"".join(w_err).decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"ffmpeg QIM encode exited with code {w_rc}: {w_msg}")
    if frames_processed < unique_frames:
        out.unlink(missing_ok=True)
        raise ValueError(
            f"Cover video ended after {frames_processed} frames, but payload needed {unique_frames} frames."
        )

    elapsed = time.perf_counter() - t0
    output_size = out.stat().st_size
    duration_sec = frames_processed / max(1, fps)
    net_bps = geom.payload_cap * fps * 8
    actual_repeats = max(1, embedded_frames // unique_frames)

    _emit_progress(
        progress_cb,
        {
            "phase": "finalizing",
            "percent": 100.0,
            "message": "Perceptual embedding complete.",
        },
    )

    return {
        "input_path": in_display,
        "output_path": str(out),
        "cover_path": str(cover),
        "input_size": env_meta["original_size"],
        "stored_size": env_meta["stored_size"],
        "envelope_size": env_meta["envelope_size"],
        "output_size": output_size,
        "sha256_hex": env_meta["sha256_hex"],
        "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": frames_processed,
        "unique_payload_frames": unique_frames,
        "embedded_frames": embedded_frames,
        "repeats": actual_repeats,
        "duration_sec": duration_sec,
        "video_payload_bytes": env_meta["envelope_size"],
        "audio_payload_bytes": 0,
        "video_bps": net_bps,
        "audio_bps": 0,
        "total_bps": net_bps,
        "elapsed_sec": elapsed,
        "stego_mode": profile.name,
        "encrypted": env_meta["encrypted"],
        "compression": env_meta["compression"],
        "is_text": env_meta["is_text"],
        "crf": resolved_crf,
    }


def _stream_info_perceptual(info: dict[str, Any], geom: StegoFrameGeometry) -> dict[str, Any]:
    prof = geom.profile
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
        "pcm_fmt": (
            f"{'smooth-qim' if prof.smooth else 'qim'}-{prof.block_size}x{prof.block_size}"
            f"-{prof.bits_per_block}b/d{prof.qim_delta}/rs{prof.rs_nsym}"
        ),
        "acodec": info.get("acodec", ""),
        "v_frame_bytes": geom.payload_cap,
        "a_frame_bytes": 0,
        "tags": info.get("tags") or {},
    }


def _open_perceptual_y_reader(ffmpeg: str, video_path: Path) -> subprocess.Popen[bytes]:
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
        "-vf",
        "extractplanes=y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "gray",
        "pipe:1",
    ]
    return subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=1024 * 1024)


def _open_and_detect_perceptual(
    video_path: Path,
    *,
    channel_seed: bytes,
    max_probe_frames: int = 12,
    stream_info: dict[str, Any] | None = None,
    password: str | None = None,
    keyfile: str | Path | None = None,
) -> tuple[StegoFrameGeometry, StegoFramePacket, dict[str, Any], subprocess.Popen[bytes]]:
    """Open a Y-only FFmpeg pipe, detect the QIM profile, and leave the pipe open."""
    ffmpeg = _require_tool("ffmpeg")
    info = stream_info if stream_info is not None else _probe_cover(video_path)
    width = info["width"]
    height = info["height"]

    geoms = [p.for_dims(width, height) for p in _PROFILE_ORDER]
    geoms = [g for g in geoms if g.num_codewords >= 1 and g.payload_cap > 0]
    if not geoms:
        raise ValueError(f"Video dimensions {width}x{height} are too small for perceptual QIM")

    y_size = width * height
    proc = _open_perceptual_y_reader(ffmpeg, video_path)
    assert proc.stdout is not None
    smooth_ring: dict[int, deque[list[float]]] = {
        g.profile.profile_id: deque(maxlen=3) for g in geoms if g.profile.smooth
    }
    try:
        for _ in range(max_probe_frames):
            y_plane = _read_exact(proc.stdout, y_size)
            if len(y_plane) < y_size:
                break
            for geom in geoms:
                if geom.profile.smooth:
                    phases = _extract_phases_smooth_from_y_plane(y_plane, geom, channel_seed)
                    raw_bytes = _phases_to_bytes(phases, geom.rs_total_bytes)
                    try:
                        pkt = _decode_stego_packet(raw_bytes, geom)
                        return geom, pkt, info, proc
                    except (RSUncorrectableError, ValueError):
                        pass
                    ring = smooth_ring[geom.profile.profile_id]
                    ring.append(phases)
                    if len(ring) >= 2:
                        frames_list = list(ring)
                        for k in (2, 3):
                            if len(frames_list) >= k:
                                comb = _soft_combine_phases_to_bytes(frames_list[-k:], geom.rs_total_bytes)
                                try:
                                    pkt = _decode_stego_packet(comb, geom)
                                    return geom, pkt, info, proc
                                except (RSUncorrectableError, ValueError):
                                    continue
                else:
                    try:
                        raw_bytes = _extract_bytes_from_y_plane(y_plane, geom, channel_seed)
                        pkt = _decode_stego_packet(raw_bytes, geom)
                        return geom, pkt, info, proc
                    except (RSUncorrectableError, ValueError):
                        continue
    except BaseException:
        _terminate_proc(proc)
        raise

    _terminate_proc(proc)
    hint = ""
    if not password and keyfile is None:
        hint = " (if it was encrypted with a passphrase or keyfile, provide --password or --keyfile)"
    raise ValueError(
        f"No valid VideoEncode perceptual QIM payload detected in {video_path}{hint}"
    )


def detect_perceptual_profile(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    max_probe_frames: int = 12,
    stream_info: dict[str, Any] | None = None,
) -> tuple[StegoFrameGeometry, StegoFramePacket, dict[str, Any]]:
    """Auto-detect which perceptual QIM profile was used on a cover video."""
    channel_seed = derive_channel_seed(password=password, keyfile=keyfile)
    geom, pkt, info, proc = _open_and_detect_perceptual(
        Path(video_path),
        channel_seed=channel_seed,
        max_probe_frames=max_probe_frames,
        stream_info=stream_info,
        password=password,
        keyfile=keyfile,
    )
    _terminate_proc(proc)
    return geom, pkt, info


def _collect_perceptual_blob(
    video_path: Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> tuple[bytes, StegoFrameGeometry, dict[str, Any], int, int, int]:
    """Decode all unique QIM frame packets from a video using a single FFmpeg pipe."""
    channel_seed = derive_channel_seed(password=password, keyfile=keyfile)
    geom, first_pkt, info, proc = _open_and_detect_perceptual(
        video_path,
        channel_seed=channel_seed,
        stream_info=stream_info,
        password=password,
        keyfile=keyfile,
    )

    packets: dict[int, bytes] = {first_pkt.frame_idx: first_pkt.payload}
    expected_total = first_pkt.total_frames
    rs_corrected = first_pkt.rs_corrected_bytes
    dupes_skipped = 0
    corrupt_skipped = 0

    try:
        if len(packets) < expected_total:
            assert proc.stdout is not None
            y_size = info["width"] * info["height"]
            last_emit = 0.0
            smooth_ring: deque[list[float]] = deque(maxlen=3)
            is_smooth = geom.profile.smooth
            while len(packets) < expected_total:
                y_plane = _read_exact(proc.stdout, y_size)
                if len(y_plane) < y_size:
                    break
                pkt: StegoFramePacket | None = None
                if is_smooth:
                    phases = _extract_phases_smooth_from_y_plane(y_plane, geom, channel_seed)
                    raw_bytes = _phases_to_bytes(phases, geom.rs_total_bytes)
                    try:
                        pkt = _decode_stego_packet(raw_bytes, geom)
                        smooth_ring.clear()
                    except (RSUncorrectableError, ValueError):
                        smooth_ring.append(phases)
                        frames_list = list(smooth_ring)
                        for k in (2, 3):
                            if len(frames_list) >= k:
                                comb = _soft_combine_phases_to_bytes(frames_list[-k:], geom.rs_total_bytes)
                                try:
                                    pkt = _decode_stego_packet(comb, geom)
                                    smooth_ring.clear()
                                    break
                                except (RSUncorrectableError, ValueError):
                                    continue
                    if pkt is None:
                        corrupt_skipped += 1
                        continue
                else:
                    try:
                        raw_bytes = _extract_bytes_from_y_plane(y_plane, geom, channel_seed)
                        pkt = _decode_stego_packet(raw_bytes, geom)
                    except (RSUncorrectableError, ValueError):
                        corrupt_skipped += 1
                        continue
                if pkt.total_frames != expected_total:
                    corrupt_skipped += 1
                    continue
                if pkt.frame_idx in packets:
                    dupes_skipped += 1
                    continue
                packets[pkt.frame_idx] = pkt.payload
                rs_corrected += pkt.rs_corrected_bytes
                if progress_cb is not None:
                    now = time.monotonic()
                    if now - last_emit >= 0.1 or len(packets) >= expected_total:
                        last_emit = now
                        pct = 10.0 + 82.0 * (len(packets) / expected_total)
                        _emit_progress(
                            progress_cb,
                            {
                                "phase": "decoding",
                                "frame": len(packets),
                                "total_frames": expected_total,
                                "percent": round(pct, 1),
                                "message": f"Decoded QIM frame {len(packets)}/{expected_total}",
                            },
                        )
    finally:
        _terminate_proc(proc)

    if len(packets) != expected_total:
        raise ValueError(
            f"Incomplete perceptual stego payload: recovered {len(packets)}/{expected_total} unique frames "
            f"(corrupt skipped: {corrupt_skipped})"
        )

    blob = b"".join(packets[i] for i in range(expected_total))
    return blob, geom, info, rs_corrected, dupes_skipped, corrupt_skipped


def inspect_perceptual_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Recover and verify a perceptual QIM payload's metadata without writing to disk."""
    v_path = Path(video_path)
    blob, geom, info, rs_fixed, dupes, corrupt = _collect_perceptual_blob(
        v_path, password=password, keyfile=keyfile, stream_info=stream_info
    )
    env: EnvelopeData = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {
        "stream": _stream_info_perceptual(info, geom),
        "envelope": env,
        "stego_mode": geom.profile.name,
        "rs_corrected_bytes": rs_fixed,
        "duplicate_frames_skipped": dupes,
        "corrupt_frames_skipped": corrupt,
    }


def decode_perceptual_video(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Decode, repair with RS FEC, decrypt, verify SHA-256, and atomically save payload."""
    t0 = time.perf_counter()
    v_path = Path(video_path)
    blob, geom, info, rs_fixed, dupes, corrupt = _collect_perceptual_blob(
        v_path, password=password, keyfile=keyfile, stream_info=stream_info, progress_cb=progress_cb
    )

    _emit_progress(
        progress_cb,
        {
            "phase": "verifying",
            "percent": 95.0,
            "message": "Decrypting, decompressing, and verifying SHA-256...",
        },
    )
    env: EnvelopeData = unpack_envelope(blob, password=password, keyfile=keyfile)

    safe_name = sanitize_output_filename(env.filename)
    if output_path is None:
        dest = Path.cwd() / safe_name
    else:
        cand = Path(output_path)
        dest = cand / safe_name if cand.is_dir() else cand

    atomic_write_bytes(dest, env.payload, force=force)
    elapsed = time.perf_counter() - t0

    return {
        "video_path": str(v_path),
        "output_path": str(dest),
        "file_size": env.orig_size,
        "stored_size": env.stored_size,
        "sha256_hex": env.sha256_hex,
        "frames_read": max(1, math.ceil(len(blob) / max(1, geom.payload_cap))) if geom.payload_cap else 0,
        "elapsed_sec": elapsed,
        "filename": safe_name,
        "stream": _stream_info_perceptual(info, geom),
        "stego_mode": geom.profile.name,
        "encrypted": env.is_encrypted,
        "compression": env.compression,
        "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", errors="replace") if env.is_text else None,
        "rs_corrected_bytes": rs_fixed,
        "duplicate_frames_skipped": dupes,
        "corrupt_frames_skipped": corrupt,
    }

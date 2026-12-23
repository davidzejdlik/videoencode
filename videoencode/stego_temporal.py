"""Temporal inter-frame 8x8x4 dual-Walsh [+1, -1, -1, +1] steganography (v2).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_temporal.rs`` (magic ``VST1``).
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

TEMP_MAGIC = b"VST1"
TEMP_VERSION = 2
TEMP_PROFILE_ID = 1
TEMP_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
TEMP_HDR_SIZE = TEMP_HDR_STRUCT.size
TEMP_BLOCK_SIZE = 8
TEMP_GOP = 4
TEMP_QIM_DELTA = 4
TEMP_RS_NSYM = 96
_CODEWORD_BITS = 255 * 8
_TAU = (1, -1, -1, 1)
_MIN_PIXEL_Y = 32
_MIN_PIXEL_Y_DEC = 30
_MIN_MEAN_HARD = 24.0
_E_INTRA_HI = 4.0
_E_INTRA_LO = 2.6
_SAD_MEAN_HI = 32.0
_SAD_MEAN_LO = 36.0
_SAD_PERP_HI = 18.0
_SAD_PERP_LO = 20.0
_HUBER_CAP = 8.0
_TV_MIN = 32
_TV_MAX = 235
_MASK64 = 0xFFFFFFFFFFFFFFFF

_W_DIAG = [1 if ((r < 4) == (c < 4)) else -1 for r in range(8) for c in range(8)]
_W_LR = [1 if c < 4 else -1 for _r in range(8) for c in range(8)]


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
    z = (
        seed_key
        + ((a * 0x9E3779B97F4A7C15) & _MASK64)
        + ((b * 0xBF58476D1CE4E5B9) & _MASK64)
    ) & _MASK64
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
    return (z ^ (z >> 31)) & _MASK64


def temporal_frames_per_packet(width: int, height: int) -> int:
    cols = width // TEMP_BLOCK_SIZE
    rows = height // TEMP_BLOCK_SIZE
    return 48 if cols * rows >= 24_000 else 60


class TemporalGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = TEMP_RS_NSYM) -> None:
        self.width = width
        self.height = height
        self.cols = width // TEMP_BLOCK_SIZE
        self.rows = height // TEMP_BLOCK_SIZE
        self.num_blocks = self.cols * self.rows
        if self.num_blocks < 400:
            raise ValueError(f"Frame resolution {width}x{height} too small for stego-temporal")
        self.frames_per_packet = temporal_frames_per_packet(width, height)
        self.gops_per_packet = self.frames_per_packet // TEMP_GOP
        self.num_codewords = 1
        self.rs_data_bytes = 255 - rs_nsym
        self.rs_total_bytes = 255
        self.payload_cap = self.rs_data_bytes - TEMP_HDR_SIZE


def _build_plan(geom: TemporalGeometry, seed: bytes) -> tuple[int, list[int], list[int]]:
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"temp_v2_key").digest(), 0)[0]
    perm_rng = _SplitMix64(seed, b"temp_v2_perm", 0)
    block_perm = list(range(geom.num_blocks))
    perm_rng.shuffle(block_perm)
    gop_rng = _SplitMix64(seed, b"temp_v2_gop", 0)
    gop_offsets = [gop_rng.next_u64() % _CODEWORD_BITS for _ in range(geom.gops_per_packet)]
    return seed_key, block_perm, gop_offsets


def _block_stats_8x8(y_plane: bytes | bytearray, base: int, width: int) -> tuple[int, float, float]:
    min_y = 255
    sum_y = 0
    grad_sum = 0
    ro = base
    for r in range(8):
        row = y_plane[ro : ro + 8]
        for c in range(8):
            px = row[c]
            if px < min_y:
                min_y = px
            sum_y += px
            if c > 0:
                d = px - row[c - 1]
                grad_sum += d if d >= 0 else -d
            if r > 0:
                d = px - y_plane[ro - width + c]
                grad_sum += d if d >= 0 else -d
        ro += width
    return min_y, sum_y / 64.0, grad_sum / 56.0


def _count_eligible(y_plane: bytes | bytearray, geom: TemporalGeometry, min_y_thr: int, e_thr: float) -> int:
    w = geom.width
    count = 0
    for br in range(geom.rows):
        rb = br * 8 * w
        for bc in range(geom.cols):
            mn, me, ei = _block_stats_8x8(y_plane, rb + bc * 8, w)
            if mn >= min_y_thr and me > _MIN_MEAN_HARD and ei >= e_thr:
                count += 1
    return count


def _min_dry(geom: TemporalGeometry) -> int:
    return max(16, geom.num_blocks // 400)


def _embed_gop(
    frames: list[bytearray],
    packet: bytes,
    gop_idx: int,
    geom: TemporalGeometry,
    plan: tuple[int, list[int], list[int]],
) -> None:
    seed_key, block_perm, gop_offsets = plan
    w = geom.width
    cols = geom.cols
    g_off = gop_offsets[gop_idx]
    wd, wl = _W_DIAG, _W_LR

    for blk_idx, perm_slot in enumerate(block_perm):
        base = (blk_idx // cols) * 8 * w + (blk_idx % cols) * 8
        min_all = 255
        min_mean = 255.0
        max_mean = 0.0
        min_e = 1e9
        for f in frames:
            mn, me, ei = _block_stats_8x8(f, base, w)
            if mn < min_all:
                min_all = mn
            if me < min_mean:
                min_mean = me
            if me > max_mean:
                max_mean = me
            if ei < min_e:
                min_e = ei
        if min_all < _MIN_PIXEL_Y or min_mean <= _MIN_MEAN_HARD or min_e < _E_INTRA_HI or (max_mean - min_mean) > _SAD_MEAN_HI:
            continue
        p0 = p1 = 0
        tvs = [0] * 64
        ro_off = 0
        idx = 0
        for _ in range(8):
            for c in range(8):
                pxi = base + ro_off + c
                tv = frames[0][pxi] - frames[1][pxi] - frames[2][pxi] + frames[3][pxi]
                tvs[idx] = tv
                p0 += tv * wd[idx]
                p1 += tv * wl[idx]
                idx += 1
            ro_off += w
        fp0, fp1 = p0 / 64.0, p1 / 64.0
        sad_perp = sum(abs(tvs[i] - fp0 * wd[i] - fp1 * wl[i]) for i in range(64)) / 64.0
        if sad_perp > _SAD_PERP_HI:
            continue

        bit_base = (perm_slot * 2 + g_off) % _CODEWORD_BITS
        b1_idx = (bit_base + 1) % _CODEWORD_BITS
        b0 = (packet[bit_base >> 3] >> (7 - (bit_base & 7))) & 1
        b1 = (packet[b1_idx >> 3] >> (7 - (b1_idx & 7))) & 1
        c0 = 1 if (_splitmix_hash2(seed_key, gop_idx, blk_idx * 2) & 1) == 0 else -1
        c1 = 1 if (_splitmix_hash2(seed_key, gop_idx, blk_idx * 2 + 1) & 1) == 0 else -1
        s0 = (1 if b0 else -1) * c0 * 2
        s1 = (1 if b1 else -1) * c1 * 2
        for t in range(4):
            tt = _TAU[t]
            fr = frames[t]
            ro = base
            idx = 0
            for _ in range(8):
                for c in range(8):
                    d = (s0 * wd[idx] + s1 * wl[idx]) * tt
                    if d > 4:
                        d = 4
                    elif d < -4:
                        d = -4
                    v = fr[ro + c] + d
                    fr[ro + c] = _TV_MIN if v < _TV_MIN else (_TV_MAX if v > _TV_MAX else v)
                    idx += 1
                ro += w


def _score_gop(
    frames: list[bytes | bytearray],
    gop_idx: int,
    geom: TemporalGeometry,
    plan: tuple[int, list[int], list[int]],
    bit_scores: list[float],
    bit_weights: list[float],
) -> None:
    seed_key, block_perm, gop_offsets = plan
    w = geom.width
    cols = geom.cols
    g_off = gop_offsets[gop_idx]
    wd, wl = _W_DIAG, _W_LR

    for blk_idx, perm_slot in enumerate(block_perm):
        base = (blk_idx // cols) * 8 * w + (blk_idx % cols) * 8
        min_all = 255
        min_mean = 255.0
        max_mean = 0.0
        min_e = 1e9
        for f in frames:
            mn, me, ei = _block_stats_8x8(f, base, w)
            if mn < min_all:
                min_all = mn
            if me < min_mean:
                min_mean = me
            if me > max_mean:
                max_mean = me
            if ei < min_e:
                min_e = ei
        if min_all < _MIN_PIXEL_Y_DEC or min_mean < 30.0 or min_e < _E_INTRA_LO or (max_mean - min_mean) > _SAD_MEAN_LO:
            continue
        p0 = p1 = 0
        tvs = [0] * 64
        ro_off = 0
        idx = 0
        for _ in range(8):
            for c in range(8):
                pxi = base + ro_off + c
                tv = frames[0][pxi] - frames[1][pxi] - frames[2][pxi] + frames[3][pxi]
                tvs[idx] = tv
                p0 += tv * wd[idx]
                p1 += tv * wl[idx]
                idx += 1
            ro_off += w
        fp0, fp1 = p0 / 64.0, p1 / 64.0
        sad_perp = sum(abs(tvs[i] - fp0 * wd[i] - fp1 * wl[i]) for i in range(64)) / 64.0
        if sad_perp > _SAD_PERP_LO:
            continue
        wt = 1.0 if min_e >= _E_INTRA_HI else (min_e - _E_INTRA_LO) / (_E_INTRA_HI - _E_INTRA_LO)
        bit_base = (perm_slot * 2 + g_off) % _CODEWORD_BITS
        b1_idx = (bit_base + 1) % _CODEWORD_BITS
        c0 = 1.0 if (_splitmix_hash2(seed_key, gop_idx, blk_idx * 2) & 1) == 0 else -1.0
        c1 = 1.0 if (_splitmix_hash2(seed_key, gop_idx, blk_idx * 2 + 1) & 1) == 0 else -1.0
        sc0 = max(-_HUBER_CAP, min(_HUBER_CAP, (p0 / 256.0) * c0))
        sc1 = max(-_HUBER_CAP, min(_HUBER_CAP, (p1 / 256.0) * c1))
        bit_scores[bit_base] += wt * sc0
        bit_weights[bit_base] += wt
        bit_scores[b1_idx] += wt * sc1
        bit_weights[b1_idx] += wt


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: TemporalGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = TEMP_HDR_STRUCT.pack(
        TEMP_MAGIC, TEMP_VERSION, TEMP_PROFILE_ID, TEMP_RS_NSYM, 0,
        pkt_idx, total_pkts, len(payload), crc,
    )
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), TEMP_RS_NSYM)


def _try_decode_packet(
    bit_scores: list[float],
    bit_weights: list[float],
    geom: TemporalGeometry,
) -> tuple[int, int, bytes, int] | None:
    def _validate(rs_data: bytes, fixed: int):
        if len(rs_data) < TEMP_HDR_SIZE:
            return None
        magic, ver, prof, nsym, _flags, pkt_idx, total_pkts, plen, stored_crc = TEMP_HDR_STRUCT.unpack_from(rs_data, 0)
        if magic != TEMP_MAGIC or ver != TEMP_VERSION or prof != TEMP_PROFILE_ID or nsym != TEMP_RS_NSYM:
            return None
        if total_pkts == 0 or pkt_idx >= total_pkts or plen > geom.payload_cap:
            return None
        payload = rs_data[TEMP_HDR_SIZE : TEMP_HDR_SIZE + plen]
        if (zlib.crc32(payload) & 0xFFFFFFFF) != stored_crc:
            return None
        return (pkt_idx, total_pkts, payload, fixed)

    return decode_soft_erasure_rs(bit_scores, bit_weights, TEMP_RS_NSYM, _validate)


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def _stream_info(info: dict[str, Any], geom: TemporalGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {
        **info, "v_frame_bytes": v_fb, "a_frame_bytes": 0, "pcm_fmt": "s16le", "frame_capacity_bytes": v_fb,
        "mode": "stego-temporal", "block_size": TEMP_BLOCK_SIZE, "rs_nsym": TEMP_RS_NSYM,
        "bits_per_block": 2, "qim_delta": TEMP_QIM_DELTA, "smooth": True,
    }


def encode_temporal_file(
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
    geom = TemporalGeometry(width, height, TEMP_RS_NSYM)
    repeats = max(1, repeats)
    resolved_crf = config.crf if crf is None else crf

    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        if input_path is None:
            raise ValueError("Provide either an input file path or --text <message>")
        in_p = Path(input_path)
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)

    envelope_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(envelope_blob) / geom.payload_cap))
    min_gops_needed = unique_pkts * geom.gops_per_packet
    target_gops = min_gops_needed * repeats
    seed = derive_channel_seed(password, keyfile)
    plan = _build_plan(geom, seed)
    packets = [
        _encode_packet(envelope_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap], i, unique_pkts, geom)
        for i in range(unique_pkts)
    ]

    y_size = width * height
    frame_size = y_size + (width // 2) * (height // 2) * 2
    min_dry = _min_dry(geom)
    out_p.parent.mkdir(parents=True, exist_ok=True)
    r_cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg), "-i", str(cover_p),
        "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
        *bt709_decode_color_args(), "pipe:1",
    ]
    vcodec_args = build_video_encode_args(
        ffmpeg, config.vcodec, resolved_crf,
        disable_b_frames=True, gop_len=((max(1, fps) + 3) // 4) * 4,
    )
    w_cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", f"{width}x{height}",
        "-r", str(fps), "-color_range", "tv", "-colorspace", "bt709",
        "-i", "pipe:0", "-i", str(cover_p),
        "-map", "0:v:0", "-map", "1:a?",
        *vcodec_args, *bt709_color_args(),
        "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p),
    ]
    r_proc = subprocess.Popen(r_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    w_proc = subprocess.Popen(w_cmd, stdin=subprocess.PIPE, stderr=subprocess.PIPE)
    assert r_proc.stdout is not None and w_proc.stdin is not None
    frames_processed = embedded_gops = eligible_in_buf = 0
    gop_slots: list[tuple[bool, bytearray]] = []
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            eligible = embedded_gops < target_gops and _count_eligible(raw[:y_size], geom, _MIN_PIXEL_Y, _E_INTRA_HI) >= min_dry
            if not eligible and not gop_slots:
                w_proc.stdin.write(raw)
            else:
                if eligible:
                    eligible_in_buf += 1
                gop_slots.append((eligible, bytearray(raw)))
                if eligible_in_buf == TEMP_GOP:
                    indices = [i for i, (el, _) in enumerate(gop_slots) if el]
                    ys = [bytearray(gop_slots[i][1][:y_size]) for i in indices]
                    pkt_i = (embedded_gops // geom.gops_per_packet) % unique_pkts
                    g_idx = embedded_gops % geom.gops_per_packet
                    _embed_gop(ys, packets[pkt_i], g_idx, geom, plan)
                    for idx_pos, y_new in zip(indices, ys):
                        gop_slots[idx_pos][1][:y_size] = y_new
                    for _, fr in gop_slots:
                        w_proc.stdin.write(fr)
                    gop_slots.clear()
                    eligible_in_buf = 0
                    embedded_gops += 1
            frames_processed += 1
        for _, fr in gop_slots:
            w_proc.stdin.write(fr)
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()

    if embedded_gops < min_gops_needed:
        out_p.unlink(missing_ok=True)
        raise ValueError(f"Cover video has insufficient textured/non-dark frames ({embedded_gops * TEMP_GOP}/{min_gops_needed * TEMP_GOP}) for stego-temporal.")

    duration_sec = frames_processed / max(1, fps)
    net_bps = (env_meta["envelope_size"] * 8.0) / max(1e-6, duration_sec)
    return {
        "input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
        "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": frames_processed, "duration_sec": duration_sec,
        "video_payload_bytes": env_meta["envelope_size"], "audio_payload_bytes": 0,
        "video_bps": net_bps, "audio_bps": 0.0, "total_bps": net_bps,
        "elapsed_sec": time.perf_counter() - t0, "stego_mode": "stego-temporal",
        "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"], "unique_payload_frames": unique_pkts,
        "embedded_frames": embedded_gops * TEMP_GOP, "repeats": max(1, embedded_gops // min_gops_needed),
        "crf": resolved_crf,
    }


def _collect_temporal_blob(
    video_path: Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> tuple[bytes, TemporalGeometry, dict[str, Any], int, int, int]:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = TemporalGeometry(int(info["width"]), int(info["height"]), TEMP_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    plan = _build_plan(geom, seed)
    y_size = geom.width * geom.height
    frame_size = y_size + (geom.width // 2) * (geom.height // 2) * 2
    min_dry = _min_dry(geom)

    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg), "-i", str(video_path),
        "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
        *bt709_decode_color_args(), "pipe:1",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    gop_buf: list[bytes] = []
    gop_idx = 0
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
            if _count_eligible(y, geom, _MIN_PIXEL_Y_DEC, _E_INTRA_LO) < min_dry:
                continue
            gop_buf.append(y)
            if len(gop_buf) < TEMP_GOP:
                continue
            _score_gop(gop_buf, gop_idx, geom, plan, bit_scores, bit_weights)
            gop_buf.clear()
            gop_idx += 1
            if gop_idx >= geom.gops_per_packet:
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
                gop_idx = 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()

    if expected_total is None:
        raise ValueError("No valid stego-temporal payload found in video")
    if len(found) < expected_total:
        raise ValueError(f"Incomplete stego-temporal stream: recovered {len(found)}/{expected_total} packets")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_temporal_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_temporal_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-temporal"}


def decode_temporal_video(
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
    blob, geom, info, rs_fixed, dupes, corrupt = _collect_temporal_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe_name = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe_name if output_path is None else (Path(output_path) / safe_name if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex, "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
        "elapsed_sec": time.perf_counter() - t0, "filename": safe_name, "stream": _stream_info(info, geom),
        "rs_corrected_bytes": rs_fixed, "duplicate_frames_skipped": dupes, "corrupt_frames_skipped": corrupt,
        "stego_mode": "stego-temporal", "encrypted": env.is_encrypted, "compression": env.compression,
        "stored_size": env.stored_size, "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

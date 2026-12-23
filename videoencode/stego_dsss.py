"""Low-frequency 8x8 quadrant-Walsh 2-frame differential DSSS steganography (v2).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_dsss.rs`` (magic ``VSD1``).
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

DSSS_MAGIC = b"VSD1"
DSSS_VERSION = 2
DSSS_PROFILE_ID = 1
DSSS_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
DSSS_HDR_SIZE = DSSS_HDR_STRUCT.size  # 22
DSSS_BLOCK_SIZE = 8
DSSS_RS_NSYM = 96
_CODEWORD_BITS = 255 * 8
_MIN_MEAN_HARD = 24.0
_MIN_PIXEL_Y = 32
_MIN_PIXEL_Y_DEC = 30
_E_INTRA_HI = 4.0
_E_INTRA_LO = 2.6
_SAD_MEAN_HI = 32.0
_SAD_MEAN_LO = 36.0
_SAD_PERP_HI = 14.0
_SAD_PERP_LO = 16.0
_HUBER_CAP = 10.0
_TV_MIN = 32
_TV_MAX = 235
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


def _splitmix_hash2(seed_key: int, a: int, b: int) -> int:
    z = (
        seed_key
        + ((a * 0x9E3779B97F4A7C15) & _MASK64)
        + ((b * 0xBF58476D1CE4E5B9) & _MASK64)
    ) & _MASK64
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
    return (z ^ (z >> 31)) & _MASK64


def dsss_frames_per_packet(width: int, height: int) -> int:
    cols = width // DSSS_BLOCK_SIZE
    rows = height // DSSS_BLOCK_SIZE
    return 48 if cols * rows >= 24_000 else 60


class DsssGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = DSSS_RS_NSYM) -> None:
        self.width = width
        self.height = height
        self.cols = width // DSSS_BLOCK_SIZE
        self.rows = height // DSSS_BLOCK_SIZE
        self.num_blocks = self.cols * self.rows
        if self.num_blocks < _CODEWORD_BITS:
            raise ValueError(
                f"Frame resolution {width}x{height} has only {self.num_blocks} 8x8 blocks; "
                f"stego-dsss requires at least {_CODEWORD_BITS}"
            )
        self.frames_per_packet = dsss_frames_per_packet(width, height)
        self.pairs_per_packet = self.frames_per_packet // 2
        self.num_codewords = 1
        self.rs_data_bytes = 255 - rs_nsym
        self.rs_total_bytes = 255
        self.payload_cap = self.rs_data_bytes - DSSS_HDR_SIZE


def _build_plan(geom: DsssGeometry, seed: bytes) -> tuple[int, list[int], list[int]]:
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"dsss_v2_key").digest(), 0)[0]
    perm_rng = _SplitMix64(seed, b"dsss_v2_perm", 0)
    block_perm = list(range(geom.num_blocks))
    perm_rng.shuffle(block_perm)
    pair_rng = _SplitMix64(seed, b"dsss_v2_pair", 0)
    pair_offsets = [pair_rng.next_u64() % _CODEWORD_BITS for _ in range(geom.pairs_per_packet)]
    return seed_key, block_perm, pair_offsets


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


def _count_eligible(y_plane: bytes | bytearray, geom: DsssGeometry, min_y_thr: int, e_thr: float) -> int:
    w = geom.width
    count = 0
    for br in range(geom.rows):
        rb = br * 8 * w
        for bc in range(geom.cols):
            mn, me, ei = _block_stats_8x8(y_plane, rb + bc * 8, w)
            if mn >= min_y_thr and me > _MIN_MEAN_HARD and ei >= e_thr:
                count += 1
    return count


def _min_dry_frame(geom: DsssGeometry) -> int:
    return max(16, geom.num_blocks // 400)


def _embed_pair(
    y0: bytearray,
    y1: bytearray,
    packet: bytes,
    pair_idx: int,
    geom: DsssGeometry,
    plan: tuple[int, list[int], list[int]],
) -> None:
    seed_key, block_perm, pair_offsets = plan
    w = geom.width
    cols = geom.cols
    pair_off = pair_offsets[pair_idx]
    wq = _W_QUAD_8

    for blk_idx, perm_slot in enumerate(block_perm):
        base = (blk_idx // cols) * 8 * w + (blk_idx % cols) * 8
        min0, mean0, e0 = _block_stats_8x8(y0, base, w)
        if min0 < _MIN_PIXEL_Y or mean0 <= _MIN_MEAN_HARD or e0 < _E_INTRA_HI:
            continue
        min1, mean1, e1 = _block_stats_8x8(y1, base, w)
        if min1 < _MIN_PIXEL_Y or mean1 <= _MIN_MEAN_HARD or e1 < _E_INTRA_HI:
            continue
        if abs(mean0 - mean1) > _SAD_MEAN_HI:
            continue
        proj_w = 0.0
        diffs = [0] * 64
        ro = base
        idx = 0
        for _ in range(8):
            for c in range(8):
                d = y0[ro + c] - y1[ro + c]
                diffs[idx] = d
                proj_w += d * wq[idx]
                idx += 1
            ro += w
        proj_w /= 64.0
        sad_perp = sum(abs(diffs[i] - proj_w * wq[i]) for i in range(64)) / 64.0
        if sad_perp > _SAD_PERP_HI:
            continue

        bit_i = (perm_slot + pair_off) % _CODEWORD_BITS
        bit = (packet[bit_i >> 3] >> (7 - (bit_i & 7))) & 1
        b_sign = 1 if bit else -1
        chip = 1 if (_splitmix_hash2(seed_key, pair_idx, blk_idx) & 1) == 0 else -1
        alpha_px = 5 if min(mean0, mean1) >= 48.0 else 3
        delta0 = b_sign * chip * alpha_px

        ro = base
        idx = 0
        for _ in range(8):
            for c in range(8):
                d = delta0 * wq[idx]
                v0 = y0[ro + c] + d
                v1 = y1[ro + c] - d
                y0[ro + c] = _TV_MIN if v0 < _TV_MIN else (_TV_MAX if v0 > _TV_MAX else v0)
                y1[ro + c] = _TV_MIN if v1 < _TV_MIN else (_TV_MAX if v1 > _TV_MAX else v1)
                idx += 1
            ro += w


def _score_pair(
    y0: bytes | bytearray,
    y1: bytes | bytearray,
    pair_idx: int,
    geom: DsssGeometry,
    plan: tuple[int, list[int], list[int]],
    bit_scores: list[float],
    bit_weights: list[float],
) -> None:
    seed_key, block_perm, pair_offsets = plan
    w = geom.width
    cols = geom.cols
    pair_off = pair_offsets[pair_idx]
    wq = _W_QUAD_8

    for blk_idx, perm_slot in enumerate(block_perm):
        base = (blk_idx // cols) * 8 * w + (blk_idx % cols) * 8
        min0, mean0, e0 = _block_stats_8x8(y0, base, w)
        if min0 < _MIN_PIXEL_Y_DEC or mean0 < 30.0 or e0 < _E_INTRA_LO:
            continue
        min1, mean1, e1 = _block_stats_8x8(y1, base, w)
        if min1 < _MIN_PIXEL_Y_DEC or mean1 < 30.0 or e1 < _E_INTRA_LO:
            continue
        e_min = e0 if e0 < e1 else e1
        if abs(mean0 - mean1) > _SAD_MEAN_LO:
            continue
        corr = 0
        diffs = [0] * 64
        ro = base
        idx = 0
        for _ in range(8):
            for c in range(8):
                d = y0[ro + c] - y1[ro + c]
                diffs[idx] = d
                corr += d * wq[idx]
                idx += 1
            ro += w
        proj_w = corr / 64.0
        sad_perp = sum(abs(diffs[i] - proj_w * wq[i]) for i in range(64)) / 64.0
        if sad_perp > _SAD_PERP_LO:
            continue
        wt = 1.0 if e_min >= _E_INTRA_HI else (e_min - _E_INTRA_LO) / (_E_INTRA_HI - _E_INTRA_LO)
        chip = 1.0 if (_splitmix_hash2(seed_key, pair_idx, blk_idx) & 1) == 0 else -1.0
        sc = proj_w * chip
        if sc > _HUBER_CAP:
            sc = _HUBER_CAP
        elif sc < -_HUBER_CAP:
            sc = -_HUBER_CAP
        bit_i = (perm_slot + pair_off) % _CODEWORD_BITS
        bit_scores[bit_i] += wt * sc
        bit_weights[bit_i] += wt


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: DsssGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = DSSS_HDR_STRUCT.pack(
        DSSS_MAGIC, DSSS_VERSION, DSSS_PROFILE_ID, DSSS_RS_NSYM, 0,
        pkt_idx, total_pkts, len(payload), crc,
    )
    rs_data = (hdr + payload).ljust(geom.rs_data_bytes, b"\x00")
    return rs_encode_block(rs_data, DSSS_RS_NSYM)


def _try_decode_packet(
    bit_scores: list[float],
    bit_weights: list[float],
    geom: DsssGeometry,
) -> tuple[int, int, bytes, int] | None:
    def _validate(rs_data: bytes, fixed: int):
        if len(rs_data) < DSSS_HDR_SIZE:
            return None
        magic, ver, prof, nsym, _flags, pkt_idx, total_pkts, plen, stored_crc = DSSS_HDR_STRUCT.unpack_from(rs_data, 0)
        if magic != DSSS_MAGIC or ver != DSSS_VERSION or prof != DSSS_PROFILE_ID or nsym != DSSS_RS_NSYM:
            return None
        if total_pkts == 0 or pkt_idx >= total_pkts or plen > geom.payload_cap:
            return None
        payload = rs_data[DSSS_HDR_SIZE : DSSS_HDR_SIZE + plen]
        if (zlib.crc32(payload) & 0xFFFFFFFF) != stored_crc:
            return None
        return (pkt_idx, total_pkts, payload, fixed)

    return decode_soft_erasure_rs(bit_scores, bit_weights, DSSS_RS_NSYM, _validate)


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def _stream_info(info: dict[str, Any], geom: DsssGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {
        **info,
        "v_frame_bytes": v_fb,
        "a_frame_bytes": 0, "pcm_fmt": "s16le",
        "frame_capacity_bytes": v_fb,
        "mode": "stego-dsss",
        "block_size": DSSS_BLOCK_SIZE,
        "rs_nsym": DSSS_RS_NSYM,
        "bits_per_block": 1,
        "qim_delta": 0,
        "smooth": True,
    }


def encode_dsss_file(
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
    cover_p = Path(cover_path)
    out_p = Path(output_path)
    info = _probe_cover(cover_p)
    width, height, fps = int(info["width"]), int(info["height"]), int(info["fps"])
    geom = DsssGeometry(width, height, DSSS_RS_NSYM)
    repeats = max(1, repeats)
    resolved_crf = config.crf if crf is None else crf

    if text_data is not None:
        raw_bytes = text_data.encode("utf-8")
        in_name = text_filename or "message.txt"
        is_text = True
        in_display = "<inline text>"
    else:
        if input_path is None:
            raise ValueError("Provide either an input file path or --text <message>")
        in_p = Path(input_path)
        raw_bytes = in_p.read_bytes()
        in_name = in_p.name
        is_text = False
        in_display = str(in_p)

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
    uv_size = (width // 2) * (height // 2) * 2
    frame_size = y_size + uv_size
    min_dry = _min_dry_frame(geom)
    target_pairs = unique_pkts * geom.pairs_per_packet * repeats

    out_p.parent.mkdir(parents=True, exist_ok=True)
    r_cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg),
        "-i", str(cover_p),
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
    frames_processed = 0
    embedded_pairs = 0
    pending_f0: bytearray | None = None
    skipped_between: list[bytes] = []
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            dry = _count_eligible(raw[:y_size], geom, _MIN_PIXEL_Y, _E_INTRA_HI)
            if dry < min_dry or embedded_pairs >= target_pairs:
                if pending_f0 is not None:
                    skipped_between.append(raw)
                else:
                    w_proc.stdin.write(raw)
            elif pending_f0 is not None:
                cur = bytearray(raw)
                pkt_i = (embedded_pairs // geom.pairs_per_packet) % unique_pkts
                p_idx = embedded_pairs % geom.pairs_per_packet
                y0 = bytearray(pending_f0[:y_size])
                y1 = bytearray(cur[:y_size])
                _embed_pair(y0, y1, packets[pkt_i], p_idx, geom, plan)
                pending_f0[:y_size] = y0
                cur[:y_size] = y1
                w_proc.stdin.write(pending_f0)
                for sk in skipped_between:
                    w_proc.stdin.write(sk)
                skipped_between.clear()
                w_proc.stdin.write(cur)
                pending_f0 = None
                embedded_pairs += 1
            else:
                pending_f0 = bytearray(raw)
            frames_processed += 1
        if pending_f0 is not None:
            w_proc.stdin.write(pending_f0)
        for sk in skipped_between:
            w_proc.stdin.write(sk)
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()

    min_pairs = unique_pkts * geom.pairs_per_packet
    if embedded_pairs < min_pairs:
        out_p.unlink(missing_ok=True)
        raise ValueError(
            f"Cover video has insufficient textured/non-dark frames ({embedded_pairs * 2} eligible, "
            f"need {min_pairs * 2}) for stego-dsss."
        )

    duration_sec = frames_processed / max(1, fps)
    net_bps = (env_meta["envelope_size"] * 8.0) / max(1e-6, duration_sec)
    return {
        "input_path": in_display,
        "output_path": str(out_p),
        "cover_path": str(cover_p),
        "input_size": env_meta["original_size"],
        "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"],
        "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": frames_processed,
        "duration_sec": duration_sec,
        "video_payload_bytes": env_meta["envelope_size"],
        "audio_payload_bytes": 0,
        "video_bps": net_bps,
        "audio_bps": 0.0,
        "total_bps": net_bps,
        "elapsed_sec": time.perf_counter() - t0,
        "stego_mode": "stego-dsss",
        "encrypted": env_meta["encrypted"],
        "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"],
        "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"],
        "unique_payload_frames": unique_pkts,
        "embedded_frames": embedded_pairs * 2,
        "repeats": max(1, embedded_pairs // min_pairs),
        "crf": resolved_crf,
    }


def _collect_dsss_blob(
    video_path: Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> tuple[bytes, DsssGeometry, dict[str, Any], int, int, int]:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = DsssGeometry(int(info["width"]), int(info["height"]), DSSS_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    plan = _build_plan(geom, seed)
    y_size = geom.width * geom.height
    frame_size = y_size + (geom.width // 2) * (geom.height // 2) * 2
    min_dry = _min_dry_frame(geom)

    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error",
        *build_hwaccel_decode_args(ffmpeg),
        "-i", str(video_path),
        "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
        *bt709_decode_color_args(), "pipe:1",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    pending_y0: bytes | None = None
    pair_idx = 0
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
            if pending_y0 is not None:
                _score_pair(pending_y0, y, pair_idx, geom, plan, bit_scores, bit_weights)
                pending_y0 = None
                pair_idx += 1
                if pair_idx >= geom.pairs_per_packet:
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
                    pair_idx = 0
                    if expected_total is not None and len(found) == expected_total:
                        break
            else:
                pending_y0 = y
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()

    if expected_total is None:
        raise ValueError("No valid stego-dsss payload found in video")
    if len(found) < expected_total:
        raise ValueError(f"Incomplete stego-dsss stream: recovered {len(found)}/{expected_total} packets")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_dsss_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_dsss_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-dsss"}


def decode_dsss_video(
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
    blob, geom, info, rs_fixed, dupes, corrupt = _collect_dsss_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe_name = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe_name if output_path is None else (Path(output_path) / safe_name if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp),
        "output_path": str(dest),
        "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex,
        "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
        "elapsed_sec": time.perf_counter() - t0,
        "filename": safe_name,
        "stream": _stream_info(info, geom),
        "rs_corrected_bytes": rs_fixed,
        "duplicate_frames_skipped": dupes,
        "corrupt_frames_skipped": corrupt,
        "stego_mode": "stego-dsss",
        "encrypted": env.is_encrypted,
        "compression": env.compression,
        "stored_size": env.stored_size,
        "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

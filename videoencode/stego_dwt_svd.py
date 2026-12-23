"""Clean-room block-local 8x8 Haar DWT + paired 4x4 Jacobi SVD chroma steganography (VSDW).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_dwt_svd.rs`` (magic ``VSDW``).
Leaves the luma (Y) plane 100% untouched. Pure Python stdlib + cryptography.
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

DWT_SVD_MAGIC = b"VSDW"
DWT_SVD_VERSION = 1
DWT_SVD_PROFILE_ID = 0x12
DWT_SVD_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
DWT_SVD_HDR_SIZE = DWT_SVD_HDR_STRUCT.size
DWT_SVD_QIM_DELTA = 64
DWT_SVD_RS_NSYM = 116  # RS(255, 139) -> 117 B net payload
_CODEWORD_BITS = 255 * 8
_Y_MIN_GUARD = 32
_Y_MIN_DEC = 30
_Y_MEAN_GUARD = 36.0
_Y_MEAN_DEC = 32.0
_E_COARSE_HI = 4.0
_E_COARSE_MID = 3.4
_UV_MIN = 16.0
_UV_MAX = 240.0
_MASK64 = 0xFFFFFFFFFFFFFFFF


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


def dwt_svd_frames_per_packet(width: int, height: int) -> int:
    cw, ch = width // 2, height // 2
    pairs = (cw // 16) * (ch // 8) * 2
    return 48 if pairs >= 6_000 else 60


class DwtSvdGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = DWT_SVD_RS_NSYM) -> None:
        self.width = width
        self.height = height
        self.chroma_w = width // 2
        self.chroma_h = height // 2
        self.pair_cols = self.chroma_w // 16
        self.pair_rows = self.chroma_h // 8
        self.pairs_per_plane = self.pair_cols * self.pair_rows
        self.num_pairs = self.pairs_per_plane * 2
        if self.num_pairs < 200:
            raise ValueError(f"Frame resolution {width}x{height} too small for stego-dwt-svd")
        self.frames_per_packet = dwt_svd_frames_per_packet(width, height)
        self.rs_data_bytes = 255 - rs_nsym
        self.payload_cap = max(0, self.rs_data_bytes - DWT_SVD_HDR_SIZE)


def _build_plan(geom: DwtSvdGeometry, seed: bytes) -> tuple[int, list[int], list[int]]:
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"dwtsvd_v1_key").digest(), 0)[0]
    pair_perm = list(range(geom.num_pairs))
    _SplitMix64(seed, b"dwtsvd_v1_perm", 0).shuffle(pair_perm)
    frame_rng = _SplitMix64(seed, b"dwtsvd_v1_frame", 0)
    frame_offsets = [frame_rng.next_u64() % _CODEWORD_BITS for _ in range(geom.frames_per_packet)]
    return seed_key, pair_perm, frame_offsets


def haar_ll1_8x8(plane: bytes | bytearray, base: int, cw: int) -> list[float]:
    ll = [0.0] * 16
    for r in range(4):
        r0 = base + (r * 2) * cw
        r1 = r0 + cw
        for c in range(4):
            cc = c * 2
            ll[r * 4 + c] = 0.5 * (
                plane[r0 + cc] + plane[r0 + cc + 1] + plane[r1 + cc] + plane[r1 + cc + 1]
            )
    return ll


def apply_haar_ll1_delta(plane: bytearray, base: int, cw: int, delta_ll: list[float]) -> None:
    for r in range(4):
        r0 = base + (r * 2) * cw
        r1 = r0 + cw
        for c in range(4):
            cc = c * 2
            d = 0.5 * delta_ll[r * 4 + c]
            for idx in (r0 + cc, r0 + cc + 1, r1 + cc, r1 + cc + 1):
                v = round(plane[idx] + d)
                if v < _UV_MIN:
                    v = int(_UV_MIN)
                elif v > _UV_MAX:
                    v = int(_UV_MAX)
                plane[idx] = v


def jacobi_top_svd_4x4(a: list[float]) -> tuple[float, list[float], list[float]]:
    m = [[0.0] * 4 for _ in range(4)]
    for i in range(4):
        for j in range(i, 4):
            s = sum(a[k * 4 + i] * a[k * 4 + j] for k in range(4))
            m[i][j] = s
            m[j][i] = s
    v = [[1.0 if i == j else 0.0 for j in range(4)] for i in range(4)]
    for _ in range(8):
        for p in range(4):
            for q in range(p + 1, 4):
                apq = m[p][q]
                if abs(apq) < 1e-12:
                    continue
                app = m[p][p]
                aqq = m[q][q]
                tau = (aqq - app) / (2.0 * apq)
                if tau >= 0.0:
                    t = 1.0 / (tau + math.sqrt(1.0 + tau * tau))
                else:
                    t = -1.0 / (-tau + math.sqrt(1.0 + tau * tau))
                c = 1.0 / math.sqrt(1.0 + t * t)
                s = t * c
                m[p][p] = app - t * apq
                m[q][q] = aqq + t * apq
                m[p][q] = 0.0
                m[q][p] = 0.0
                for r in range(4):
                    if r != p and r != q:
                        mrp, mrq = m[r][p], m[r][q]
                        m[r][p] = c * mrp - s * mrq
                        m[p][r] = m[r][p]
                        m[r][q] = s * mrp + c * mrq
                        m[q][r] = m[r][q]
                    vrp, vrq = v[r][p], v[r][q]
                    v[r][p] = c * vrp - s * vrq
                    v[r][q] = s * vrp + c * vrq
    best = max(range(4), key=lambda i: m[i][i])
    sigma = math.sqrt(max(0.0, m[best][best]))
    v1 = [v[r][best] for r in range(4)]
    vn = max(1e-12, math.sqrt(sum(x * x for x in v1)))
    v1 = [x / vn for x in v1]
    if sigma > 1e-9:
        u1 = [sum(a[i * 4 + j] * v1[j] for j in range(4)) / sigma for i in range(4)]
    else:
        u1 = [1.0, 0.0, 0.0, 0.0]
    return sigma, u1, v1


def _colocated_luma_stats_32x16(y: bytes | bytearray, pr: int, pc: int, yw: int) -> tuple[int, float, float]:
    base = pr * 16 * yw + pc * 32
    mn = 255
    sy = 0
    min_ec = float("inf")
    for half in range(2):
        hbase = base + half * 16
        cells = [0] * 16
        ro = hbase
        for r in range(16):
            cr = (r // 4) * 4
            row = y[ro : ro + 16]
            for c, px in enumerate(row):
                if px < mn:
                    mn = px
                sy += px
                cells[cr + c // 4] += px
            ro += yw
        grid = [val * (1.0 / 16.0) for val in cells]
        grad = 0.0
        for r in range(4):
            for c in range(4):
                val = grid[r * 4 + c]
                if c > 0:
                    grad += abs(val - grid[r * 4 + c - 1])
                if r > 0:
                    grad += abs(val - grid[(r - 1) * 4 + c])
        ec = grad * (1.0 / 12.0)
        if ec < min_ec:
            min_ec = ec
    return mn, sy * (1.0 / 512.0), min_ec


def _uv_pair_margin_ok(plane: bytes | bytearray, base_a: int, cw: int, lo: int, hi: int) -> bool:
    ro = base_a
    for _ in range(8):
        for px in plane[ro : ro + 16]:
            if px < lo or px > hi:
                return False
        ro += cw
    return True


def _quantize_dithered(x: float, dither: float, delta: float, bit: int) -> float:
    shift = dither + (delta * 0.5 if bit else 0.0)
    return round((x - shift) / delta) * delta + shift


def _qim_soft_score(x: float, dither: float, delta: float) -> float:
    d0 = abs(x - _quantize_dithered(x, dither, delta, 0))
    d1 = abs(x - _quantize_dithered(x, dither, delta, 1))
    return max(-1.0, min(1.0, (d0 - d1) / (delta * 0.5)))


def _count_eligible(y: bytes | bytearray, geom: DwtSvdGeometry, ym_min: int, ymean_min: float, e_thr: float) -> int:
    yw = geom.width
    cnt = 0
    for pr in range(geom.pair_rows):
        for pc in range(geom.pair_cols):
            mn, me, ec = _colocated_luma_stats_32x16(y, pr, pc, yw)
            if mn >= ym_min and me >= ymean_min and ec >= e_thr:
                cnt += 1
    return cnt * 2


def _min_dry(geom: DwtSvdGeometry) -> int:
    return max(8, geom.num_pairs // 400)


def _read_exact(stream: BinaryIO, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        ch = stream.read(n - len(buf))
        if not ch:
            break
        buf.extend(ch)
    return bytes(buf)


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: DwtSvdGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = DWT_SVD_HDR_STRUCT.pack(
        DWT_SVD_MAGIC,
        DWT_SVD_VERSION,
        DWT_SVD_PROFILE_ID,
        DWT_SVD_RS_NSYM,
        0,
        pkt_idx,
        total_pkts,
        len(payload),
        crc,
    )
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), DWT_SVD_RS_NSYM)


def _try_decode_soft(bit_scores: list[float], bit_weights: list[float], geom: DwtSvdGeometry):
    def _val(rs_data: bytes, fixed: int):
        if len(rs_data) < DWT_SVD_HDR_SIZE:
            return None
        mg, ver, prof, nsym, _fl, pi, tp, pl, scrc = DWT_SVD_HDR_STRUCT.unpack_from(rs_data, 0)
        if mg != DWT_SVD_MAGIC or ver != DWT_SVD_VERSION or prof != DWT_SVD_PROFILE_ID or nsym != DWT_SVD_RS_NSYM:
            return None
        if tp == 0 or pi >= tp or pl > geom.payload_cap:
            return None
        pay = rs_data[DWT_SVD_HDR_SIZE : DWT_SVD_HDR_SIZE + pl]
        return (pi, tp, pay, fixed) if (zlib.crc32(pay) & 0xFFFFFFFF) == scrc else None

    return decode_soft_erasure_rs(bit_scores, bit_weights, DWT_SVD_RS_NSYM, _val)


def _stream_info(info: dict[str, Any], geom: DwtSvdGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {
        **info,
        "v_frame_bytes": v_fb,
        "a_frame_bytes": 0, "pcm_fmt": "s16le",
        "frame_capacity_bytes": v_fb,
        "mode": "stego-dwt-svd",
        "block_size": 16,
        "rs_nsym": DWT_SVD_RS_NSYM,
        "bits_per_block": 1,
        "qim_delta": DWT_SVD_QIM_DELTA,
        "smooth": True,
    }


def _embed_frame(
    y: bytes | bytearray,
    cb: bytearray,
    cr: bytearray,
    pkt: bytes,
    frame_idx: int,
    geom: DwtSvdGeometry,
    seed_key: int,
    pair_perm: list[int],
    frame_offsets: list[int],
    delta: float,
) -> None:
    yw = geom.width
    cw = geom.chroma_w
    f_off = frame_offsets[frame_idx]
    for pair_idx, perm_slot in enumerate(pair_perm):
        is_cr = pair_idx >= geom.pairs_per_plane
        local = pair_idx - geom.pairs_per_plane if is_cr else pair_idx
        pr = local // geom.pair_cols
        pc = local % geom.pair_cols
        mn, me, ec = _colocated_luma_stats_32x16(y, pr, pc, yw)
        if mn < _Y_MIN_GUARD or me < _Y_MEAN_GUARD or ec < _E_COARSE_HI:
            continue
        base_a = pr * 8 * cw + pc * 16
        base_b = base_a + 8
        plane = cr if is_cr else cb
        if not _uv_pair_margin_ok(plane, base_a, cw, 22, 234):
            continue
        s_a, u_a, v_a = jacobi_top_svd_4x4(haar_ll1_8x8(plane, base_a, cw))
        s_b, u_b, v_b = jacobi_top_svd_4x4(haar_ll1_8x8(plane, base_b, cw))
        diff_s = s_a - s_b
        bit_i = (perm_slot + f_off) % _CODEWORD_BITS
        bit = (pkt[bit_i >> 3] >> (7 - (bit_i & 7))) & 1
        dither = _splitmix_f64(seed_key, frame_idx, pair_idx) * delta
        d_half = 0.5 * (_quantize_dithered(diff_s, dither, delta, bit) - diff_s)
        d_ll_a = [d_half * u_a[i] * v_a[j] for i in range(4) for j in range(4)]
        d_ll_b = [-d_half * u_b[i] * v_b[j] for i in range(4) for j in range(4)]
        apply_haar_ll1_delta(plane, base_a, cw, d_ll_a)
        apply_haar_ll1_delta(plane, base_b, cw, d_ll_b)


def _score_frame(
    y: bytes | bytearray,
    cb: bytes | bytearray,
    cr: bytes | bytearray,
    frame_idx: int,
    geom: DwtSvdGeometry,
    seed_key: int,
    pair_perm: list[int],
    frame_offsets: list[int],
    delta: float,
    bit_scores: list[float],
    bit_weights: list[float],
) -> None:
    yw = geom.width
    cw = geom.chroma_w
    f_off = frame_offsets[frame_idx]
    for pair_idx, perm_slot in enumerate(pair_perm):
        is_cr = pair_idx >= geom.pairs_per_plane
        local = pair_idx - geom.pairs_per_plane if is_cr else pair_idx
        pr = local // geom.pair_cols
        pc = local % geom.pair_cols
        mn, me, ec = _colocated_luma_stats_32x16(y, pr, pc, yw)
        if mn < _Y_MIN_DEC or me < _Y_MEAN_DEC or ec < _E_COARSE_MID:
            continue
        base_a = pr * 8 * cw + pc * 16
        base_b = base_a + 8
        plane = cr if is_cr else cb
        if not _uv_pair_margin_ok(plane, base_a, cw, 18, 238):
            continue
        s_a, _, _ = jacobi_top_svd_4x4(haar_ll1_8x8(plane, base_a, cw))
        s_b, _, _ = jacobi_top_svd_4x4(haar_ll1_8x8(plane, base_b, cw))
        dither = _splitmix_f64(seed_key, frame_idx, pair_idx) * delta
        bit_i = (perm_slot + f_off) % _CODEWORD_BITS
        bit_scores[bit_i] += _qim_soft_score(s_a - s_b, dither, delta)
        bit_weights[bit_i] += 1.0


def encode_dwt_svd_file(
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
    geom = DwtSvdGeometry(width, height, DWT_SVD_RS_NSYM)
    repeats = max(1, repeats)
    resolved_crf = config.crf if crf is None else crf
    delta = float(DWT_SVD_QIM_DELTA)

    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        in_p = Path(input_path)  # type: ignore[arg-type]
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)

    env_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(env_blob) / geom.payload_cap))
    min_frames_needed = unique_pkts * geom.frames_per_packet
    seed = derive_channel_seed(password, keyfile)
    seed_key, pair_perm, frame_offsets = _build_plan(geom, seed)
    packets = [
        _encode_packet(env_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap], i, unique_pkts, geom)
        for i in range(unique_pkts)
    ]
    y_size = width * height
    uv_size = geom.chroma_w * geom.chroma_h
    frame_size = y_size + uv_size * 2
    min_d = _min_dry(geom)
    target_frames = min_frames_needed * repeats

    out_p.parent.mkdir(parents=True, exist_ok=True)
    r_proc = subprocess.Popen(
        [
            ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
            "-i", str(cover_p), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
            *bt709_decode_color_args(), "pipe:1",
        ],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    gop_len = ((max(1, fps) + 3) // 4) * 4
    w_proc = subprocess.Popen(
        [
            ffmpeg, "-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "yuv420p",
            "-s", f"{width}x{height}", "-r", str(fps), "-color_range", "tv", "-colorspace", "bt709",
            "-i", "pipe:0", "-i", str(cover_p), "-map", "0:v:0", "-map", "1:a?",
            *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf, disable_b_frames=True, gop_len=gop_len),
            *bt709_color_args(), "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p),
        ],
        stdin=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert r_proc.stdout is not None and w_proc.stdin is not None
    frames_processed = embedded_frames = 0
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            y = raw[:y_size]
            if embedded_frames < target_frames and _count_eligible(y, geom, _Y_MIN_GUARD, _Y_MEAN_GUARD, _E_COARSE_HI) >= min_d:
                pkt_i = (embedded_frames // geom.frames_per_packet) % unique_pkts
                f_in = embedded_frames % geom.frames_per_packet
                cb = bytearray(raw[y_size : y_size + uv_size])
                cr = bytearray(raw[y_size + uv_size :])
                _embed_frame(y, cb, cr, packets[pkt_i], f_in, geom, seed_key, pair_perm, frame_offsets, delta)
                w_proc.stdin.write(y)
                w_proc.stdin.write(cb)
                w_proc.stdin.write(cr)
                embedded_frames += 1
            else:
                w_proc.stdin.write(raw)
            frames_processed += 1
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()
    if r_proc.returncode != 0 or w_proc.returncode != 0:
        raise RuntimeError("FFmpeg failed during stego-dwt-svd encode")
    if embedded_frames < min_frames_needed:
        out_p.unlink(missing_ok=True)
        raise ValueError(
            f"Cover video has insufficient textured/non-dark frames ({embedded_frames}/{min_frames_needed}) for stego-dwt-svd."
        )
    dur = frames_processed / max(1, fps)
    nbps = (env_meta["envelope_size"] * 8.0) / max(1e-6, dur)
    return {
        "input_path": in_display,
        "output_path": str(out_p),
        "cover_path": str(cover_p),
        "input_size": env_meta["original_size"],
        "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"],
        "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": frames_processed,
        "duration_sec": dur,
        "video_payload_bytes": env_meta["envelope_size"],
        "audio_payload_bytes": 0,
        "video_bps": nbps,
        "audio_bps": 0.0,
        "total_bps": nbps,
        "elapsed_sec": time.perf_counter() - t0,
        "stego_mode": "stego-dwt-svd",
        "encrypted": env_meta["encrypted"],
        "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"],
        "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"],
        "unique_payload_frames": unique_pkts,
        "embedded_frames": embedded_frames,
        "repeats": max(1, embedded_frames // min_frames_needed),
        "crf": resolved_crf,
    }


def _collect_dwt_svd_blob(video_path: Path, *, password=None, keyfile=None, stream_info=None):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = DwtSvdGeometry(int(info["width"]), int(info["height"]), DWT_SVD_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    seed_key, pair_perm, frame_offsets = _build_plan(geom, seed)
    delta = float(DWT_SVD_QIM_DELTA)
    y_size = geom.width * geom.height
    uv_size = geom.chroma_w * geom.chroma_h
    frame_size = y_size + uv_size * 2
    min_d = _min_dry(geom)
    proc = subprocess.Popen(
        [
            ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
            "-i", str(video_path), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
            *bt709_decode_color_args(), "pipe:1",
        ],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None
    fi = rs_fixed = dupes = corrupt = 0
    bit_scores, bit_weights = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS
    found: dict[int, Any] = {}
    expected_total: int | None = None
    try:
        while True:
            raw = _read_exact(proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            y = raw[:y_size]
            if _count_eligible(y, geom, _Y_MIN_DEC, _Y_MEAN_DEC, _E_COARSE_MID) < min_d:
                continue
            cb = raw[y_size : y_size + uv_size]
            cr = raw[y_size + uv_size :]
            _score_frame(y, cb, cr, fi, geom, seed_key, pair_perm, frame_offsets, delta, bit_scores, bit_weights)
            fi += 1
            if fi >= geom.frames_per_packet:
                pkt = _try_decode_soft(bit_scores, bit_weights, geom)
                if pkt is not None:
                    expected_total = pkt[1]
                    if pkt[0] not in found:
                        found[pkt[0]] = pkt
                        rs_fixed += pkt[3]
                    else:
                        dupes += 1
                else:
                    corrupt += 1
                bit_scores, bit_weights, fi = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS, 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()
    if expected_total is None or len(found) < expected_total:
        raise ValueError("No valid stego-dwt-svd payload found in video")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_dwt_svd_video(video_path: str | Path, *, password=None, keyfile=None, stream_info=None) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_dwt_svd_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-dwt-svd"}


def decode_dwt_svd_video(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    password=None,
    keyfile=None,
    stream_info=None,
    progress_cb=None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, geom, info, fx, dp, cp = _collect_dwt_svd_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe if output_path is None else (Path(output_path) / safe if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp),
        "output_path": str(dest),
        "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex,
        "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
        "elapsed_sec": time.perf_counter() - t0,
        "filename": safe,
        "stream": _stream_info(info, geom),
        "rs_corrected_bytes": fx,
        "duplicate_frames_skipped": dp,
        "corrupt_frames_skipped": cp,
        "stego_mode": "stego-dwt-svd",
        "encrypted": env.is_encrypted,
        "compression": env.compression,
        "stored_size": env.stored_size,
        "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

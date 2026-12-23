"""Clean-room JND + sparse w_r=3 LDGM wet-paper syndrome steganography (VSW1).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_jnd_wp.rs`` (magic ``VSW1``).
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
from .rs_codec import RSUncorrectableError, decode_interleaved_rs_erasures, rs_encode_block
from .stego_envelope import (
    atomic_write_bytes,
    derive_channel_seed,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from .stego_sei import _probe_cover

JND_WP_MAGIC = b"VSW1"
JND_WP_VERSION = 1
JND_WP_PROFILE_ID = 0x11
JND_WP_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
JND_WP_HDR_SIZE = JND_WP_HDR_STRUCT.size
JND_WP_BLOCK_SIZE = 16
JND_WP_QIM_DELTA = 128
JND_WP_RS_NSYM = 116
JND_WP_FRAMES_PER_PKT = 60
_NUM_STRIPES = 255
_STRIPE_ROWS = 8
_STRIPE_COLS = 20
_NUM_VARS = _NUM_STRIPES * _STRIPE_COLS
_MIN_PIXEL_Y = 32
_MIN_PIXEL_Y_DEC = 30
_MIN_MEAN_HARD = 24.0
_E_COARSE_HI = 4.0
_E_COARSE_MID = 3.4
_TV_MIN = 32
_TV_MAX = 235
_MASK64 = 0xFFFFFFFFFFFFFFFF
_W_QUAD_16 = [1 if ((r < 8) == (c < 8)) else -1 for r in range(16) for c in range(16)]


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


def _splitmix_f64(seed_key: int, a: int) -> float:
    z = (seed_key + ((a * 0x9E3779B97F4A7C15) & _MASK64)) & _MASK64
    z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & _MASK64
    z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & _MASK64
    z = (z ^ (z >> 31)) & _MASK64
    return (z >> 11) * (1.0 / (1 << 53))


def _build_h_stripe(seed: bytes) -> list[int]:
    rng = _SplitMix64(seed, b"jndwp_h", 0)
    h_rows = [0] * _STRIPE_ROWS
    rows_idx = list(range(_STRIPE_ROWS))
    for c in range(_STRIPE_COLS):
        rng.shuffle(rows_idx)
        for r in rows_idx[:3]:
            h_rows[r] |= 1 << c
    return h_rows


class JndWpGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = JND_WP_RS_NSYM) -> None:
        self.width, self.height = width, height
        self.cols, self.rows = width // JND_WP_BLOCK_SIZE, height // JND_WP_BLOCK_SIZE
        self.num_blocks = self.cols * self.rows
        self.frames_per_packet = JND_WP_FRAMES_PER_PKT
        self.rs_data_bytes = 255 - rs_nsym
        self.payload_cap = self.rs_data_bytes - JND_WP_HDR_SIZE


def _build_plan(geom: JndWpGeometry, seed: bytes):
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"jndwp_v1_key").digest(), 0)[0]
    perm = list(range(geom.num_blocks))
    _SplitMix64(seed, b"jndwp_v1_perm", 0).shuffle(perm)
    fr_rng = _SplitMix64(seed, b"jndwp_v1_frame", 0)
    frame_offsets = [fr_rng.next_u64() % _NUM_VARS for _ in range(geom.frames_per_packet)]
    return seed_key, perm, frame_offsets, _build_h_stripe(seed)


def _solve_stripe_gf2(h_rows: list[int], dry_mask: int, target_syn: int) -> int | None:
    rows = [h_rows[r] & dry_mask for r in range(_STRIPE_ROWS)]
    rhs = [(target_syn >> (7 - r)) & 1 for r in range(_STRIPE_ROWS)]
    pivot_col: list[int | None] = [None] * _STRIPE_ROWS
    cur_r = 0
    for c in range(_STRIPE_COLS):
        if not (dry_mask & (1 << c)):
            continue
        bit = 1 << c
        p_row = next((r for r in range(cur_r, _STRIPE_ROWS) if rows[r] & bit), None)
        if p_row is None:
            continue
        rows[cur_r], rows[p_row] = rows[p_row], rows[cur_r]
        rhs[cur_r], rhs[p_row] = rhs[p_row], rhs[cur_r]
        pivot_col[cur_r] = c
        pr, prhs = rows[cur_r], rhs[cur_r]
        for r in range(_STRIPE_ROWS):
            if r != cur_r and (rows[r] & bit):
                rows[r] ^= pr
                rhs[r] ^= prhs
        cur_r += 1
        if cur_r == _STRIPE_ROWS:
            break
    if any(rhs[r] for r in range(cur_r, _STRIPE_ROWS)):
        return None
    flips = 0
    for r in range(cur_r):
        if rhs[r] and pivot_col[r] is not None:
            flips |= 1 << pivot_col[r]  # type: ignore[operator]
    return flips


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


def _proj(y: bytes | bytearray, base: int, w: int) -> float:
    acc = idx = 0
    ro = base
    wq = _W_QUAD_16
    for _ in range(16):
        row = y[ro : ro + 16]
        for c in range(16):
            acc += row[c] * wq[idx]
            idx += 1
        ro += w
    return acc / 16.0


def _apply_balanced(y: bytearray, base: int, w: int, delta_proj: float) -> None:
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
        r0, c0 = divmod(idx, 16)
        rp, cp, rn, cn = (r0, c0, r0, c0 + 8) if c0 < 8 else (r0 + 8, c0, r0 + 8, c0 - 8)
        po, no = base + rp * w + cp, base + rn * w + cn
        dp = direction * steps
        vp, vn = y[po] + dp, y[no] - dp
        y[po] = _TV_MIN if vp < _TV_MIN else (_TV_MAX if vp > _TV_MAX else vp)
        y[no] = _TV_MIN if vn < _TV_MIN else (_TV_MAX if vn > _TV_MAX else vn)


def _quantize(x: float, dither: float, delta: float, bit: int) -> float:
    shift = dither + (delta * 0.5 if bit else 0.0)
    return round((x - shift) / delta) * delta + shift


def _qim_bit(x: float, dither: float, delta: float) -> int:
    return 1 if abs(x - _quantize(x, dither, delta, 1)) < abs(x - _quantize(x, dither, delta, 0)) else 0


def _count_eligible(y: bytes | bytearray, geom: JndWpGeometry, min_y: int, e_thr: float) -> int:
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


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: JndWpGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = JND_WP_HDR_STRUCT.pack(JND_WP_MAGIC, JND_WP_VERSION, JND_WP_PROFILE_ID, JND_WP_RS_NSYM, 0, pkt_idx, total_pkts, len(payload), crc)
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), JND_WP_RS_NSYM)


def _stream_info(info: dict[str, Any], geom: JndWpGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {**info, "v_frame_bytes": v_fb, "a_frame_bytes": 0, "pcm_fmt": "s16le", "frame_capacity_bytes": v_fb,
            "mode": "stego-jnd-wp", "block_size": JND_WP_BLOCK_SIZE, "rs_nsym": JND_WP_RS_NSYM,
            "bits_per_block": 1, "qim_delta": JND_WP_QIM_DELTA, "smooth": True}


def encode_jnd_wp_file(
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
    geom = JndWpGeometry(width, height, JND_WP_RS_NSYM)
    repeats, resolved_crf, delta = max(1, repeats), (config.crf if crf is None else crf), float(JND_WP_QIM_DELTA)
    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        in_p = Path(input_path)  # type: ignore[arg-type]
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)
    env_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(env_blob) / geom.payload_cap))
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, frame_offsets, h_rows = _build_plan(geom, seed)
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
    frames_processed = embedded_pkts = 0
    win_frames: list[bytearray] = []
    win_dry_pos: list[int] = []
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            elig = embedded_pkts < target_pkts and _count_eligible(raw[:y_size], geom, _MIN_PIXEL_Y, _E_COARSE_HI) >= min_d
            if not elig and not win_frames:
                w_proc.stdin.write(raw)
            else:
                if elig:
                    win_dry_pos.append(len(win_frames))
                win_frames.append(bytearray(raw))
                if len(win_dry_pos) == geom.frames_per_packet:
                    pkt = packets[embedded_pkts % unique_pkts]
                    sum_p, cnt_p = [0.0] * _NUM_VARS, [0] * _NUM_VARS
                    slots = []
                    for fi, pos in enumerate(win_dry_pos):
                        y = win_frames[pos]
                        fo = frame_offsets[fi]
                        for bi, ps in enumerate(perm):
                            base = (bi // geom.cols) * 16 * width + (bi % geom.cols) * 16
                            mn, me, ec = _block_coarse_16(y, base, width)
                            if mn < _MIN_PIXEL_Y or me <= _MIN_MEAN_HARD or ec < _E_COARSE_HI:
                                continue
                            vi = (ps + fo) % _NUM_VARS
                            sum_p[vi] += _proj(y, base, width)
                            cnt_p[vi] += 1
                            slots.append((pos, bi, vi))
                    hbits = [0] * _NUM_VARS
                    mproj = [0.0] * _NUM_VARS
                    for v in range(_NUM_VARS):
                        if cnt_p[v]:
                            xb = sum_p[v] / cnt_p[v]
                            mproj[v] = xb
                            hbits[v] = _qim_bit(xb, _splitmix_f64(seed_key, v) * delta, delta)
                    tbits = hbits[:]
                    mod_v = [False] * _NUM_VARS
                    for s in range(_NUM_STRIPES):
                        bv = s * _STRIPE_COLS
                        dm = vh = 0
                        for c in range(_STRIPE_COLS):
                            v = bv + c
                            if cnt_p[v]:
                                dm |= 1 << c
                                if hbits[v]:
                                    vh |= 1 << c
                        cur_syn = 0
                        for r in range(_STRIPE_ROWS):
                            if (h_rows[r] & vh).bit_count() & 1:
                                cur_syn |= 1 << (7 - r)
                        flips = _solve_stripe_gf2(h_rows, dm, cur_syn ^ pkt[s])
                        if flips is not None:
                            for c in range(_STRIPE_COLS):
                                v = bv + c
                                if cnt_p[v]:
                                    mod_v[v] = True
                                    if flips & (1 << c):
                                        tbits[v] ^= 1
                    deltas = [0.0] * _NUM_VARS
                    for v in range(_NUM_VARS):
                        if cnt_p[v] and mod_v[v]:
                            d = _splitmix_f64(seed_key, v) * delta
                            deltas[v] = _quantize(mproj[v], d, delta, tbits[v]) - mproj[v]
                    for pos, bi, vi in slots:
                        if abs(deltas[vi]) > 1e-9:
                            base = (bi // geom.cols) * 16 * width + (bi % geom.cols) * 16
                            _apply_balanced(win_frames[pos], base, width, deltas[vi])
                    for fr in win_frames:
                        w_proc.stdin.write(fr)
                    win_frames.clear()
                    win_dry_pos.clear()
                    embedded_pkts += 1
            frames_processed += 1
        for fr in win_frames:
            w_proc.stdin.write(fr)
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()
    if embedded_pkts < unique_pkts:
        out_p.unlink(missing_ok=True)
        raise ValueError("Cover video has insufficient textured/non-dark frames for stego-jnd-wp.")
    dur = frames_processed / max(1, fps)
    nbps = (env_meta["envelope_size"] * 8.0) / max(1e-6, dur)
    return {"input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
            "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
            "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
            "frames": frames_processed, "duration_sec": dur, "video_payload_bytes": env_meta["envelope_size"],
            "audio_payload_bytes": 0, "video_bps": nbps, "audio_bps": 0.0, "total_bps": nbps,
            "elapsed_sec": time.perf_counter() - t0, "stego_mode": "stego-jnd-wp",
            "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
            "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
            "is_text": env_meta["is_text"], "unique_payload_frames": unique_pkts,
            "embedded_frames": embedded_pkts * geom.frames_per_packet,
            "repeats": max(1, embedded_pkts // unique_pkts), "crf": resolved_crf}


def _collect_jnd_wp_blob(video_path: Path, *, password=None, keyfile=None, stream_info=None):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = JndWpGeometry(int(info["width"]), int(info["height"]), JND_WP_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, frame_offsets, h_rows = _build_plan(geom, seed)
    delta = float(JND_WP_QIM_DELTA)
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
    ps, pc = [0.0] * _NUM_VARS, [0] * _NUM_VARS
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
                vi = (pslot + fo) % _NUM_VARS
                ps[vi] += _proj(y, base, geom.width)
                pc[vi] += 1
            fi += 1
            if fi >= geom.frames_per_packet:
                raw_b = bytearray(_NUM_STRIPES)
                er = [False] * _NUM_STRIPES
                for s in range(_NUM_STRIPES):
                    bv = s * _STRIPE_COLS
                    dm = vh = 0
                    for c in range(_STRIPE_COLS):
                        v = bv + c
                        if pc[v]:
                            dm |= 1 << c
                            xb = ps[v] / pc[v]
                            if _qim_bit(xb, _splitmix_f64(seed_key, v) * delta, delta):
                                vh |= 1 << c
                    syn = 0
                    is_er = False
                    for r in range(_STRIPE_ROWS):
                        if (h_rows[r] & dm) == 0:
                            is_er = True
                        if (h_rows[r] & vh).bit_count() & 1:
                            syn |= 1 << (7 - r)
                    raw_b[s] = syn
                    er[s] = is_er
                try:
                    rs_data, fx = decode_interleaved_rs_erasures(raw_b, er, 1, JND_WP_RS_NSYM)
                    mg, ver, prof, nsym, _fl, pi, tp, pl, scrc = JND_WP_HDR_STRUCT.unpack_from(rs_data, 0)
                    if mg == JND_WP_MAGIC and ver == JND_WP_VERSION and prof == JND_WP_PROFILE_ID and nsym == JND_WP_RS_NSYM and tp > 0 and pi < tp and pl <= geom.payload_cap:
                        pay = rs_data[JND_WP_HDR_SIZE : JND_WP_HDR_SIZE + pl]
                        if (zlib.crc32(pay) & 0xFFFFFFFF) == scrc:
                            expected_total = tp
                            if pi not in found:
                                found[pi] = (pi, tp, pay, fx)
                                rs_fixed += fx
                            else:
                                dupes += 1
                        else:
                            corrupt += 1
                    else:
                        corrupt += 1
                except RSUncorrectableError:
                    corrupt += 1
                ps, pc, fi = [0.0] * _NUM_VARS, [0] * _NUM_VARS, 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()
    if expected_total is None or len(found) < expected_total:
        raise ValueError("No valid stego-jnd-wp payload found in video")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_jnd_wp_video(video_path: str | Path, *, password=None, keyfile=None, stream_info=None) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_jnd_wp_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-jnd-wp"}


def decode_jnd_wp_video(video_path: str | Path, output_path: str | Path | None = None, *, force: bool = False, password=None, keyfile=None, stream_info=None, progress_cb=None) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, geom, info, fx, dp, cp = _collect_jnd_wp_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe if output_path is None else (Path(output_path) / safe if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {"video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
            "sha256_hex": env.sha256_hex, "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
            "elapsed_sec": time.perf_counter() - t0, "filename": safe, "stream": _stream_info(info, geom),
            "rs_corrected_bytes": fx, "duplicate_frames_skipped": dp, "corrupt_frames_skipped": cp,
            "stego_mode": "stego-jnd-wp", "encrypted": env.is_encrypted, "compression": env.compression,
            "stored_size": env.stored_size, "is_text": env.is_text,
            "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None}

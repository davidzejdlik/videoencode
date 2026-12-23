"""Clean-room sub-threshold spatiotemporal ISS/DSSS steganography (VSI1).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_iss.rs`` (magic ``VSI1``).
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

ISS_MAGIC = b"VSI1"
ISS_VERSION = 1
ISS_PROFILE_ID = 0x13
ISS_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
ISS_HDR_SIZE = ISS_HDR_STRUCT.size
ISS_BLOCK_SIZE = 8
ISS_GOP = 4
ISS_RS_NSYM = 112
_CODEWORD_BITS = 255 * 8
_TAU = (1, -1, -1, 1)
_LAMBDA = 0.25
_MIN_PIXEL_Y = 32
_MIN_PIXEL_Y_DEC = 30
_MIN_MEAN_HARD = 24.0
_E_INTRA_HI = 4.0
_E_INTRA_LO = 2.6
_SAD_PERP_HI = 18.0
_SAD_PERP_LO = 20.0
_HUBER_CAP = 8.0
_TV_MIN = 32
_TV_MAX = 235
_MASK64 = 0xFFFFFFFFFFFFFFFF
_W_QUAD = [1 if ((r < 4) == (c < 4)) else -1 for r in range(8) for c in range(8)]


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


def iss_frames_per_packet(width: int, height: int) -> int:
    return 48 if (width // ISS_BLOCK_SIZE) * (height // ISS_BLOCK_SIZE) >= 24_000 else 60


class IssGeometry:
    def __init__(self, width: int, height: int, rs_nsym: int = ISS_RS_NSYM) -> None:
        self.width, self.height = width, height
        self.cols, self.rows = width // ISS_BLOCK_SIZE, height // ISS_BLOCK_SIZE
        self.num_blocks = self.cols * self.rows
        self.frames_per_packet = iss_frames_per_packet(width, height)
        self.gops_per_packet = self.frames_per_packet // ISS_GOP
        self.rs_data_bytes = 255 - rs_nsym
        self.payload_cap = self.rs_data_bytes - ISS_HDR_SIZE


def _build_plan(geom: IssGeometry, seed: bytes):
    seed_key = struct.unpack_from("<Q", hashlib.sha256(seed + b"iss_v1_key").digest(), 0)[0]
    perm = list(range(geom.num_blocks))
    _SplitMix64(seed, b"iss_v1_perm", 0).shuffle(perm)
    grng = _SplitMix64(seed, b"iss_v1_gop", 0)
    gop_offsets = [grng.next_u64() % _CODEWORD_BITS for _ in range(geom.gops_per_packet)]
    return seed_key, perm, gop_offsets


def _block_stats_8(y: bytes | bytearray, base: int, w: int) -> tuple[int, float, float]:
    mn, sy, g = 255, 0, 0
    ro = base
    for r in range(8):
        row = y[ro : ro + 8]
        for c in range(8):
            px = row[c]
            if px < mn:
                mn = px
            sy += px
            if c > 0:
                d = px - row[c - 1]
                g += d if d >= 0 else -d
            if r > 0:
                d = px - y[ro - w + c]
                g += d if d >= 0 else -d
        ro += w
    return mn, sy / 64.0, g / 56.0


def _count_eligible(y: bytes | bytearray, geom: IssGeometry, min_y: int, e_thr: float) -> int:
    w, cnt = geom.width, 0
    for br in range(geom.rows):
        rb = br * 8 * w
        for bc in range(geom.cols):
            mn, me, ei = _block_stats_8(y, rb + bc * 8, w)
            if mn >= min_y and me > _MIN_MEAN_HARD and ei >= e_thr:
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


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int, geom: IssGeometry) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = ISS_HDR_STRUCT.pack(ISS_MAGIC, ISS_VERSION, ISS_PROFILE_ID, ISS_RS_NSYM, 0, pkt_idx, total_pkts, len(payload), crc)
    return rs_encode_block((hdr + payload).ljust(geom.rs_data_bytes, b"\x00"), ISS_RS_NSYM)


def _stream_info(info: dict[str, Any], geom: IssGeometry) -> dict[str, Any]:
    v_fb = geom.payload_cap // geom.frames_per_packet
    return {**info, "v_frame_bytes": v_fb, "a_frame_bytes": 0, "pcm_fmt": "s16le", "frame_capacity_bytes": v_fb,
            "mode": "stego-iss", "block_size": ISS_BLOCK_SIZE, "rs_nsym": ISS_RS_NSYM,
            "bits_per_block": 1, "qim_delta": 0, "smooth": True}


def encode_iss_file(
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
    geom = IssGeometry(width, height, ISS_RS_NSYM)
    repeats, resolved_crf = max(1, repeats), (config.crf if crf is None else crf)
    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename or "message.txt", True, "<inline text>"
    else:
        in_p = Path(input_path)  # type: ignore[arg-type]
        raw_bytes, in_name, is_text, in_display = in_p.read_bytes(), in_p.name, False, str(in_p)
    env_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(env_blob) / geom.payload_cap))
    min_gops = unique_pkts * geom.gops_per_packet
    target_gops = min_gops * repeats
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, gop_offsets = _build_plan(geom, seed)
    packets = [_encode_packet(env_blob[i * geom.payload_cap : (i + 1) * geom.payload_cap], i, unique_pkts, geom) for i in range(unique_pkts)]
    y_size = width * height
    frame_size = y_size + (width // 2) * (height // 2) * 2
    min_d = max(16, geom.num_blocks // 400)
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
         *build_video_encode_args(ffmpeg, config.vcodec, resolved_crf, disable_b_frames=True, gop_len=((max(1, fps) + 3) // 4) * 4),
         *bt709_color_args(), "-c:a", "copy", "-movflags", "+faststart", "-y", str(out_p)],
        stdin=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert r_proc.stdout is not None and w_proc.stdin is not None
    frames_processed = embedded_gops = elig_in_buf = 0
    gop_slots: list[tuple[bool, bytearray]] = []
    wq = _W_QUAD
    try:
        while True:
            raw = _read_exact(r_proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            elig = embedded_gops < target_gops and _count_eligible(raw[:y_size], geom, _MIN_PIXEL_Y, _E_INTRA_HI) >= min_d
            if not elig and not gop_slots:
                w_proc.stdin.write(raw)
            else:
                if elig:
                    elig_in_buf += 1
                gop_slots.append((elig, bytearray(raw)))
                if elig_in_buf == ISS_GOP:
                    idxs = [i for i, (e, _) in enumerate(gop_slots) if e]
                    ys = [gop_slots[i][1] for i in idxs]
                    pkt = packets[(embedded_gops // geom.gops_per_packet) % unique_pkts]
                    gi = embedded_gops % geom.gops_per_packet
                    go = gop_offsets[gi]
                    for bi, ps in enumerate(perm):
                        base = (bi // geom.cols) * 8 * width + (bi % geom.cols) * 8
                        mn_a, mn_m, mx_m, mn_e = 255, 255.0, 0.0, 1e9
                        for fy in ys:
                            mn, me, ei = _block_stats_8(fy, base, width)
                            if mn < mn_a:
                                mn_a = mn
                            if me < mn_m:
                                mn_m = me
                            if me > mx_m:
                                mx_m = me
                            if ei < mn_e:
                                mn_e = ei
                        if mn_a < _MIN_PIXEL_Y or mn_m <= _MIN_MEAN_HARD or mn_e < _E_INTRA_HI or (mx_m - mn_m) > 32.0:
                            continue
                        corr = 0
                        tvs = [0] * 64
                        ro_off = idx = 0
                        for _ in range(8):
                            for c in range(8):
                                pxi = base + ro_off + c
                                tv = ys[0][pxi] - ys[1][pxi] - ys[2][pxi] + ys[3][pxi]
                                tvs[idx] = tv
                                corr += tv * wq[idx]
                                idx += 1
                            ro_off += width
                        p0 = corr / 64.0
                        if sum(abs(tvs[i] - p0 * wq[i]) for i in range(64)) / 64.0 > _SAD_PERP_HI:
                            continue
                        bit_i = (ps + go) % _CODEWORD_BITS
                        bit = (pkt[bit_i >> 3] >> (7 - (bit_i & 7))) & 1
                        chip = 1.0 if (_splitmix_hash2(seed_key, gi, bi) & 1) == 0 else -1.0
                        bsign = (1.0 if bit else -1.0) * chip
                        amax = 3.0 if mn_m >= 48.0 else 2.0
                        dk = round(max(-amax, min(amax, amax * bsign - _LAMBDA * (corr / 256.0))))
                        if dk == 0:
                            continue
                        for t in range(4):
                            tt, fr = _TAU[t], ys[t]
                            ro = base
                            idx = 0
                            for _ in range(8):
                                for c in range(8):
                                    v = fr[ro + c] + dk * wq[idx] * tt
                                    fr[ro + c] = _TV_MIN if v < _TV_MIN else (_TV_MAX if v > _TV_MAX else v)
                                    idx += 1
                                ro += width
                    for _, fr in gop_slots:
                        w_proc.stdin.write(fr)
                    gop_slots.clear()
                    elig_in_buf = 0
                    embedded_gops += 1
            frames_processed += 1
        for _, fr in gop_slots:
            w_proc.stdin.write(fr)
        w_proc.stdin.close()
    finally:
        r_proc.stdout.close()
        r_proc.wait()
        w_proc.wait()
    if embedded_gops < min_gops:
        out_p.unlink(missing_ok=True)
        raise ValueError("Cover video has insufficient textured/non-dark frames for stego-iss.")
    dur = frames_processed / max(1, fps)
    nbps = (env_meta["envelope_size"] * 8.0) / max(1e-6, dur)
    return {"input_path": in_display, "output_path": str(out_p), "cover_path": str(cover_p),
            "input_size": env_meta["original_size"], "output_size": out_p.stat().st_size,
            "sha256_hex": env_meta["sha256_hex"], "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
            "frames": frames_processed, "duration_sec": dur, "video_payload_bytes": env_meta["envelope_size"],
            "audio_payload_bytes": 0, "video_bps": nbps, "audio_bps": 0.0, "total_bps": nbps,
            "elapsed_sec": time.perf_counter() - t0, "stego_mode": "stego-iss",
            "encrypted": env_meta["encrypted"], "compression": env_meta["compression"],
            "stored_size": env_meta["stored_size"], "envelope_size": env_meta["envelope_size"],
            "is_text": env_meta["is_text"], "unique_payload_frames": unique_pkts,
            "embedded_frames": embedded_gops * ISS_GOP,
            "repeats": max(1, embedded_gops // min_gops), "crf": resolved_crf}


def _collect_iss_blob(video_path: Path, *, password=None, keyfile=None, stream_info=None):
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("ffmpeg not found on PATH")
    info = stream_info or _probe_cover(video_path)
    geom = IssGeometry(int(info["width"]), int(info["height"]), ISS_RS_NSYM)
    seed = derive_channel_seed(password, keyfile)
    seed_key, perm, gop_offsets = _build_plan(geom, seed)
    y_size = geom.width * geom.height
    frame_size = y_size + (geom.width // 2) * (geom.height // 2) * 2
    min_d = max(16, geom.num_blocks // 400)
    proc = subprocess.Popen(
        [ffmpeg, "-hide_banner", "-loglevel", "error", *build_hwaccel_decode_args(ffmpeg),
         "-i", str(video_path), "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p",
         *bt709_decode_color_args(), "pipe:1"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None
    gop_buf: list[bytes] = []
    gi = rs_fixed = dupes = corrupt = 0
    bs, bw = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS
    found: dict[int, Any] = {}
    expected_total: int | None = None
    wq = _W_QUAD
    try:
        while True:
            raw = _read_exact(proc.stdout, frame_size)
            if len(raw) < frame_size:
                break
            y = raw[:y_size]
            if _count_eligible(y, geom, _MIN_PIXEL_Y_DEC, _E_INTRA_LO) < min_d:
                continue
            gop_buf.append(y)
            if len(gop_buf) < ISS_GOP:
                continue
            go = gop_offsets[gi]
            for bi, ps in enumerate(perm):
                base = (bi // geom.cols) * 8 * geom.width + (bi % geom.cols) * 8
                mn_a, mn_m, mx_m, mn_e = 255, 255.0, 0.0, 1e9
                for fy in gop_buf:
                    mn, me, ei = _block_stats_8(fy, base, geom.width)
                    if mn < mn_a:
                        mn_a = mn
                    if me < mn_m:
                        mn_m = me
                    if me > mx_m:
                        mx_m = me
                    if ei < mn_e:
                        mn_e = ei
                if mn_a < _MIN_PIXEL_Y_DEC or mn_m < 30.0 or mn_e < _E_INTRA_LO or (mx_m - mn_m) > 36.0:
                    continue
                corr = 0
                tvs = [0] * 64
                ro_off = idx = 0
                for _ in range(8):
                    for c in range(8):
                        pxi = base + ro_off + c
                        tv = gop_buf[0][pxi] - gop_buf[1][pxi] - gop_buf[2][pxi] + gop_buf[3][pxi]
                        tvs[idx] = tv
                        corr += tv * wq[idx]
                        idx += 1
                    ro_off += geom.width
                p0 = corr / 64.0
                if sum(abs(tvs[i] - p0 * wq[i]) for i in range(64)) / 64.0 > _SAD_PERP_LO:
                    continue
                wt = 1.0 if mn_e >= _E_INTRA_HI else (mn_e - _E_INTRA_LO) / (_E_INTRA_HI - _E_INTRA_LO)
                chip = 1.0 if (_splitmix_hash2(seed_key, gi, bi) & 1) == 0 else -1.0
                sc = max(-_HUBER_CAP, min(_HUBER_CAP, (corr / 256.0) * chip))
                bit_i = (ps + go) % _CODEWORD_BITS
                bs[bit_i] += wt * sc
                bw[bit_i] += wt
            gop_buf.clear()
            gi += 1
            if gi >= geom.gops_per_packet:
                def _val(rs_data: bytes, fx: int):
                    if len(rs_data) < ISS_HDR_SIZE:
                        return None
                    mg, ver, prof, nsym, _fl, pi, tp, pl, scrc = ISS_HDR_STRUCT.unpack_from(rs_data, 0)
                    if mg != ISS_MAGIC or ver != ISS_VERSION or prof != ISS_PROFILE_ID or nsym != ISS_RS_NSYM:
                        return None
                    if tp == 0 or pi >= tp or pl > geom.payload_cap:
                        return None
                    pay = rs_data[ISS_HDR_SIZE : ISS_HDR_SIZE + pl]
                    return (pi, tp, pay, fx) if (zlib.crc32(pay) & 0xFFFFFFFF) == scrc else None
                pkt = decode_soft_erasure_rs(bs, bw, ISS_RS_NSYM, _val)
                if pkt is not None:
                    expected_total = pkt[1]
                    if pkt[0] not in found:
                        found[pkt[0]] = pkt
                        rs_fixed += pkt[3]
                    else:
                        dupes += 1
                else:
                    corrupt += 1
                bs, bw, gi = [0.0] * _CODEWORD_BITS, [0.0] * _CODEWORD_BITS, 0
                if expected_total is not None and len(found) == expected_total:
                    break
    finally:
        proc.stdout.close()
        proc.terminate()
        proc.wait()
    if expected_total is None or len(found) < expected_total:
        raise ValueError("No valid stego-iss payload found in video")
    return b"".join(found[i][2] for i in range(expected_total)), geom, info, rs_fixed, dupes, corrupt


def inspect_iss_video(video_path: str | Path, *, password=None, keyfile=None, stream_info=None) -> dict[str, Any]:
    blob, geom, info, _, _, _ = _collect_iss_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info, geom), "envelope": env, "stego_mode": "stego-iss"}


def decode_iss_video(video_path: str | Path, output_path: str | Path | None = None, *, force: bool = False, password=None, keyfile=None, stream_info=None, progress_cb=None) -> dict[str, Any]:
    t0 = time.perf_counter()
    vp = Path(video_path)
    blob, geom, info, fx, dp, cp = _collect_iss_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    dest = Path.cwd() / safe if output_path is None else (Path(output_path) / safe if Path(output_path).is_dir() else Path(output_path))
    atomic_write_bytes(dest, env.payload, force=force)
    return {"video_path": str(vp), "output_path": str(dest), "file_size": env.orig_size,
            "sha256_hex": env.sha256_hex, "frames_read": math.ceil(len(blob) / geom.payload_cap) * geom.frames_per_packet,
            "elapsed_sec": time.perf_counter() - t0, "filename": safe, "stream": _stream_info(info, geom),
            "rs_corrected_bytes": fx, "duplicate_frames_skipped": dp, "corrupt_frames_skipped": cp,
            "stego_mode": "stego-iss", "encrypted": env.is_encrypted, "compression": env.compression,
            "stored_size": env.stored_size, "is_text": env.is_text,
            "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None}

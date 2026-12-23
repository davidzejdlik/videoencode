"""Audio-track FFT pair-magnitude steganography (video stream 100% untouched).

Bit-exact wire-compatible with ``rust/videoencode-core/src/stego_audio.rs`` (magic ``VSA1``).
"""

from __future__ import annotations

import array
import hashlib
import math
import shutil
import struct
import subprocess
import sys
import time
import zlib
from collections.abc import Callable
from pathlib import Path
from typing import Any

from .presets import EncodeConfig
from .rs_codec import RSUncorrectableError, rs_decode_block, rs_encode_block
from .stego_envelope import (
    atomic_write_bytes,
    derive_channel_seed,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from .stego_sei import _probe_cover

AUDIO_MAGIC = b"VSA1"
AUDIO_VERSION = 1
AUDIO_PROFILE_ID = 1
AUDIO_HDR_STRUCT = struct.Struct("<4sBBBBIIHI")
AUDIO_HDR_SIZE = AUDIO_HDR_STRUCT.size
AUDIO_SAMPLE_RATE = 48_000
AUDIO_FFT_N = 256
AUDIO_BIN_START = 8
AUDIO_BITS_PER_FRAME = 6
AUDIO_PAIRS_PER_BIT = 4
AUDIO_NUM_PAIRS = AUDIO_BITS_PER_FRAME * AUDIO_PAIRS_PER_BIT
AUDIO_RS_DATA = 96
AUDIO_RS_NSYM = 32
AUDIO_RS_CW_LEN = AUDIO_RS_DATA + AUDIO_RS_NSYM
AUDIO_PAYLOAD_CAP = AUDIO_RS_DATA - AUDIO_HDR_SIZE
AUDIO_SYNC_BITS = 16
AUDIO_PKT_TOTAL_BITS = AUDIO_SYNC_BITS + AUDIO_RS_CW_LEN * 8
AUDIO_FRAMES_PER_PKT = math.ceil(AUDIO_PKT_TOTAL_BITS / AUDIO_BITS_PER_FRAME)
_ALPHA = 0.35
_MIN_BASE = 0.0008
_FADE_LEN = 16
_MASK64 = 0xFFFFFFFFFFFFFFFF
_TAU = math.tau

_FADE = [1.0] * AUDIO_FFT_N
for _i in range(_FADE_LEN):
    _w = 0.5 * (1.0 - math.cos(math.pi * (_i + 0.5) / _FADE_LEN))
    _FADE[_i] = _w
    _FADE[AUDIO_FFT_N - 1 - _i] = _w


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


def _build_plan(seed: bytes) -> tuple[list[float], int]:
    rng = _SplitMix64(seed, b"audio_signs", 0)
    signs = [-1.0 if (rng.next_u64() & 1) else 1.0 for _ in range(AUDIO_NUM_PAIRS)]
    sync_word = _SplitMix64(seed, b"audio_sync", 0).next_u64() & 0xFFFF
    return signs, sync_word


def _fft_256(re: list[float], im: list[float], inverse: bool = False) -> None:
    j = 0
    for i in range(1, 256):
        bit = 128
        while j & bit:
            j ^= bit
            bit >>= 1
        j ^= bit
        if i < j:
            re[i], re[j] = re[j], re[i]
            im[i], im[j] = im[j], im[i]
    length = 2
    sign = 1.0 if inverse else -1.0
    while length <= 256:
        half = length // 2
        angle = sign * _TAU / length
        wlen_re = math.cos(angle)
        wlen_im = math.sin(angle)
        for i in range(0, 256, length):
            wre = 1.0
            wim = 0.0
            for k in range(half):
                u_re = re[i + k]
                u_im = im[i + k]
                vr = re[i + k + half] * wre - im[i + k + half] * wim
                vi = re[i + k + half] * wim + im[i + k + half] * wre
                re[i + k] = u_re + vr
                im[i + k] = u_im + vi
                re[i + k + half] = u_re - vr
                im[i + k + half] = u_im - vi
                wre, wim = wre * wlen_re - wim * wlen_im, wre * wlen_im + wim * wlen_re
        length <<= 1
    if inverse:
        inv = 1.0 / 256.0
        for i in range(256):
            re[i] *= inv
            im[i] *= inv


def _embed_frame(mono: list[float], bits: list[int], signs: list[float]) -> list[float]:
    re = mono[:]
    im = [0.0] * 256
    _fft_256(re, im, False)
    dre = [0.0] * 256
    dim = [0.0] * 256
    for bit_i in range(AUDIO_BITS_PER_FRAME):
        s = 1.0 if bits[bit_i] else -1.0
        for p in range(AUDIO_PAIRS_PER_BIT):
            pair_idx = bit_i * AUDIO_PAIRS_PER_BIT + p
            ka = AUDIO_BIN_START + pair_idx * 2
            kb = ka + 1
            ma = math.hypot(re[ka], im[ka])
            mb = math.hypot(re[kb], im[kb])
            base = max(0.5 * (ma + mb), _MIN_BASE)
            hi = (s * signs[pair_idx]) > 0.0
            ta = base * (1.0 + _ALPHA) if hi else base * (1.0 - _ALPHA)
            tb = base * (1.0 - _ALPHA) if hi else base * (1.0 + _ALPHA)
            ca, sa = (re[ka] / ma, im[ka] / ma) if ma > 1e-9 else (1.0, 0.0)
            cb, sb = (re[kb] / mb, im[kb] / mb) if mb > 1e-9 else (1.0, 0.0)
            dar, dai = ta * ca - re[ka], ta * sa - im[ka]
            dbr, dbi = tb * cb - re[kb], tb * sb - im[kb]
            dre[ka], dim[ka] = dar, dai
            dre[kb], dim[kb] = dbr, dbi
            dre[256 - ka], dim[256 - ka] = dar, -dai
            dre[256 - kb], dim[256 - kb] = dbr, -dbi
    _fft_256(dre, dim, True)
    return [dre[i] * _FADE[i] for i in range(256)]


def _score_frame(mono: list[float], signs: list[float]) -> list[float]:
    re = mono[:]
    im = [0.0] * 256
    _fft_256(re, im, False)
    scores = [0.0] * AUDIO_BITS_PER_FRAME
    for bit_i in range(AUDIO_BITS_PER_FRAME):
        acc = 0.0
        for p in range(AUDIO_PAIRS_PER_BIT):
            pair_idx = bit_i * AUDIO_PAIRS_PER_BIT + p
            ka = AUDIO_BIN_START + pair_idx * 2
            kb = ka + 1
            ma = math.hypot(re[ka], im[ka])
            mb = math.hypot(re[kb], im[kb])
            acc += signs[pair_idx] * ((ma - mb) / max(ma + mb, 1e-6))
        scores[bit_i] = acc
    return scores


def _encode_packet(payload: bytes, pkt_idx: int, total_pkts: int) -> bytes:
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    hdr = AUDIO_HDR_STRUCT.pack(
        AUDIO_MAGIC, AUDIO_VERSION, AUDIO_PROFILE_ID, AUDIO_RS_NSYM, 0, pkt_idx, total_pkts, len(payload), crc
    )
    data = hdr + payload + bytes(AUDIO_RS_DATA - AUDIO_HDR_SIZE - len(payload))
    return rs_encode_block(data, AUDIO_RS_NSYM)


def _try_decode_cw(cw: bytes) -> tuple[int, int, bytes, int] | None:
    try:
        data, fixed = rs_decode_block(cw, AUDIO_RS_NSYM)
    except (RSUncorrectableError, ValueError):
        return None
    if len(data) < AUDIO_HDR_SIZE:
        return None
    magic, ver, pid, nsym, _flags, pkt_idx, total_pkts, plen, exp_crc = AUDIO_HDR_STRUCT.unpack_from(data, 0)
    if magic != AUDIO_MAGIC or ver != AUDIO_VERSION or pid != AUDIO_PROFILE_ID or nsym != AUDIO_RS_NSYM:
        return None
    if total_pkts == 0 or pkt_idx >= total_pkts or AUDIO_HDR_SIZE + plen > len(data):
        return None
    payload = data[AUDIO_HDR_SIZE : AUDIO_HDR_SIZE + plen]
    if (zlib.crc32(payload) & 0xFFFFFFFF) != exp_crc:
        return None
    return pkt_idx, total_pkts, payload, fixed


def _require_tool(name: str) -> str:
    p = shutil.which(name)
    if not p:
        raise RuntimeError(f"Required tool {name!r} was not found on PATH")
    return p


def _decode_audio_f32(ffmpeg: str, path: Path) -> array.array[float]:
    cmd = [ffmpeg, "-hide_banner", "-loglevel", "error", "-i", str(path), "-map", "0:a:0", "-ac", "2", "-ar", str(AUDIO_SAMPLE_RATE), "-f", "f32le", "pipe:1"]
    res = subprocess.run(cmd, capture_output=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(f"FFmpeg audio decode failed: {res.stderr.decode('utf-8', 'replace').strip()}")
    arr = array.array("f")
    arr.frombytes(res.stdout[: len(res.stdout) - (len(res.stdout) % 4)])
    if sys.byteorder != "little":
        arr.byteswap()
    return arr


def _stream_info(info: dict[str, Any]) -> dict[str, Any]:
    bps = round(AUDIO_PAYLOAD_CAP * AUDIO_SAMPLE_RATE / (AUDIO_FRAMES_PER_PKT * AUDIO_FFT_N))
    return {
        "video_path": info["video_path"],
        "container": info["container"],
        "file_size_bytes": info["file_size_bytes"],
        "duration_sec": info["duration_sec"],
        "width": info["width"],
        "height": info["height"],
        "fps": info["fps"],
        "pix_fmt": info["pix_fmt"],
        "vcodec": info["vcodec"],
        "sample_rate": AUDIO_SAMPLE_RATE,
        "channels": 2,
        "pcm_fmt": "audio-fft-256/6bpf/rs128-96",
        "acodec": info["acodec"],
        "v_frame_bytes": 0,
        "a_frame_bytes": max(1, bps // max(1, int(info["fps"]))),
    }


def encode_audio_file(
    input_path: str | Path | None,
    cover_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    *,
    text_data: str | None = None,
    text_filename: str = "message.txt",
    password: str | None = None,
    keyfile: str | Path | None = None,
    repeats: int = 2,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    ffmpeg = _require_tool("ffmpeg")
    cover = Path(cover_path)
    out_p = Path(output_path)
    info = _probe_cover(cover)
    if not info.get("acodec"):
        raise ValueError("stego-audio requires a cover video with an audio track")

    if text_data is not None:
        raw_bytes, in_name, is_text, in_display = text_data.encode("utf-8"), text_filename, True, "<inline text>"
    else:
        if input_path is None:
            raise ValueError("Provide either an input file path or --text <message>")
        inp = Path(input_path)
        raw_bytes, in_name, is_text, in_display = inp.read_bytes(), inp.name, False, str(inp)

    envelope_blob, env_meta = pack_envelope(raw_bytes, filename=in_name, is_text=is_text, password=password, keyfile=keyfile)
    unique_pkts = max(1, math.ceil(len(envelope_blob) / AUDIO_PAYLOAD_CAP))
    seed = derive_channel_seed(password=password, keyfile=keyfile)
    signs, sync_word = _build_plan(seed)

    samples = _decode_audio_f32(ffmpeg, cover)
    total_stereo = len(samples) // 2
    total_fft = total_stereo // AUDIO_FFT_N
    min_fft = unique_pkts * AUDIO_FRAMES_PER_PKT
    if total_fft < min_fft:
        raise ValueError(
            f"Cover audio too short ({total_stereo / AUDIO_SAMPLE_RATE:.2f}s) for stego-audio payload "
            f"(need {min_fft * AUDIO_FFT_N / AUDIO_SAMPLE_RATE:.2f}s)."
        )

    pkt_bits_list: list[list[int]] = []
    for i in range(unique_pkts):
        cw = _encode_packet(envelope_blob[i * AUDIO_PAYLOAD_CAP : (i + 1) * AUDIO_PAYLOAD_CAP], i, unique_pkts)
        bits = [(sync_word >> s) & 1 for s in range(AUDIO_SYNC_BITS - 1, -1, -1)]
        for byte_v in cw:
            for sh in range(7, -1, -1):
                bits.append((byte_v >> sh) & 1)
        pkt_bits_list.append(bits)

    actual_repeats = min(max(1, int(repeats)), max(1, total_fft // min_fft))
    total_embed_pkts = unique_pkts * actual_repeats
    for rep_pkt in range(total_embed_pkts):
        p_bits = pkt_bits_list[rep_pkt % unique_pkts]
        base_fft = rep_pkt * AUDIO_FRAMES_PER_PKT
        for f in range(AUDIO_FRAMES_PER_PKT):
            s_off = (base_fft + f) * AUDIO_FFT_N
            mono = [0.5 * (samples[(s_off + i) * 2] + samples[(s_off + i) * 2 + 1]) for i in range(AUDIO_FFT_N)]
            bits = [p_bits[f * AUDIO_BITS_PER_FRAME + bi] if f * AUDIO_BITS_PER_FRAME + bi < len(p_bits) else 0 for bi in range(AUDIO_BITS_PER_FRAME)]
            delta = _embed_frame(mono, bits, signs)
            for i in range(AUDIO_FFT_N):
                li = (s_off + i) * 2
                dv = delta[i]
                lv = samples[li] + dv
                rv = samples[li + 1] + dv
                samples[li] = -1.0 if lv < -1.0 else (1.0 if lv > 1.0 else lv)
                samples[li + 1] = -1.0 if rv < -1.0 else (1.0 if rv > 1.0 else rv)

    if sys.byteorder != "little":
        samples.byteswap()
    out_p.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        ffmpeg, "-hide_banner", "-loglevel", "error", "-i", str(cover),
        "-f", "f32le", "-ar", str(AUDIO_SAMPLE_RATE), "-ac", "2", "-i", "pipe:0",
        "-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
        "-shortest", "-movflags", "+faststart", "-y", str(out_p),
    ]
    res = subprocess.run(cmd, input=samples.tobytes(), capture_output=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(f"FFmpeg stego-audio mux failed: {res.stderr.decode('utf-8', 'replace').strip()}")

    elapsed = time.perf_counter() - t0
    dur = total_stereo / AUDIO_SAMPLE_RATE
    net_bps = (env_meta["envelope_size"] * 8.0) / max(dur, 1e-6)
    if progress_cb:
        progress_cb({"phase": "finalizing", "percent": 100.0, "message": "Audio stego embedding complete."})
    return {
        "input_path": in_display,
        "output_path": str(out_p),
        "cover_path": str(cover),
        "input_size": env_meta["original_size"],
        "output_size": out_p.stat().st_size,
        "sha256_hex": env_meta["sha256_hex"],
        "header_bytes": env_meta["envelope_size"] - env_meta["stored_size"],
        "frames": info.get("nb_frames") or 0,
        "duration_sec": dur,
        "video_payload_bytes": 0,
        "audio_payload_bytes": env_meta["envelope_size"],
        "video_bps": 0.0,
        "audio_bps": net_bps,
        "total_bps": net_bps,
        "elapsed_sec": elapsed,
        "config": config,
        "stego_mode": "stego-audio",
        "encrypted": env_meta["encrypted"],
        "compression": env_meta["compression"],
        "stored_size": env_meta["stored_size"],
        "envelope_size": env_meta["envelope_size"],
        "is_text": env_meta["is_text"],
        "unique_payload_frames": unique_pkts,
        "embedded_frames": total_embed_pkts * AUDIO_FRAMES_PER_PKT,
        "repeats": actual_repeats,
        "crf": None,
    }


def _collect_audio_blob(
    video_path: Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> tuple[bytes, dict[str, Any], int, int, int]:
    ffmpeg = _require_tool("ffmpeg")
    info = stream_info or _probe_cover(video_path)
    if not info.get("acodec"):
        raise ValueError("No audio track available for stego-audio decoding")
    samples = _decode_audio_f32(ffmpeg, video_path)
    total_stereo = len(samples) // 2
    mono_all = [0.5 * (samples[i * 2] + samples[i * 2 + 1]) for i in range(total_stereo)]
    seed = derive_channel_seed(password=password, keyfile=keyfile)
    signs, sync_word = _build_plan(seed)
    sync_bits = [(sync_word >> (AUDIO_SYNC_BITS - 1 - i)) & 1 for i in range(AUDIO_SYNC_BITS)]

    for off in (0, 64, 128, 192):
        if len(mono_all) < off + AUDIO_FRAMES_PER_PKT * AUDIO_FFT_N:
            continue
        n_fft = (len(mono_all) - off) // AUDIO_FFT_N
        all_bits: list[int] = []
        for f in range(n_fft):
            s = off + f * AUDIO_FFT_N
            sc = _score_frame(mono_all[s : s + AUDIO_FFT_N], signs)
            all_bits.extend(1 if v >= 0.0 else 0 for v in sc)

        found: dict[int, tuple[int, int, bytes, int]] = {}
        expected_total: int | None = None
        rs_fixed = 0
        dupes = 0
        corrupt = 0
        pos = 0
        while pos + AUDIO_PKT_TOTAL_BITS <= len(all_bits):
            errs = 0
            for i in range(AUDIO_SYNC_BITS):
                if all_bits[pos + i] != sync_bits[i]:
                    errs += 1
                    if errs > 2:
                        break
            if errs <= 2:
                cw = bytearray(AUDIO_RS_CW_LEN)
                cw_start = pos + AUDIO_SYNC_BITS
                for bi in range(AUDIO_RS_CW_LEN * 8):
                    if all_bits[cw_start + bi]:
                        cw[bi >> 3] |= 1 << (7 - (bi & 7))
                pkt = _try_decode_cw(bytes(cw))
                if pkt is not None:
                    if expected_total is None:
                        expected_total = pkt[1]
                    if pkt[0] in found:
                        dupes += 1
                    else:
                        rs_fixed += pkt[3]
                        found[pkt[0]] = pkt
                    if expected_total is not None and len(found) == expected_total:
                        return b"".join(found[i][2] for i in range(expected_total)), info, rs_fixed, dupes, corrupt
                    pos += AUDIO_FRAMES_PER_PKT * AUDIO_BITS_PER_FRAME
                    continue
                corrupt += 1
            pos += AUDIO_BITS_PER_FRAME
    raise ValueError("No valid stego-audio payload found in audio track")


def inspect_audio_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    blob, info, _, _, _ = _collect_audio_blob(Path(video_path), password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {"stream": _stream_info(info), "envelope": env, "stego_mode": "stego-audio"}


def decode_audio_video(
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
    blob, info, rs_fixed, dupes, corrupt = _collect_audio_blob(vp, password=password, keyfile=keyfile, stream_info=stream_info)
    env = unpack_envelope(blob, password=password, keyfile=keyfile)
    safe_name = sanitize_output_filename(env.filename, "message.txt" if env.is_text else "extracted.bin")
    if output_path is None:
        dest = Path.cwd() / safe_name
    else:
        cand = Path(output_path)
        dest = cand / safe_name if cand.is_dir() else cand
    atomic_write_bytes(dest, env.payload, force=force)
    return {
        "video_path": str(vp),
        "output_path": str(dest),
        "file_size": env.orig_size,
        "sha256_hex": env.sha256_hex,
        "frames_read": max(1, math.ceil(len(blob) / AUDIO_PAYLOAD_CAP)) * AUDIO_FRAMES_PER_PKT,
        "elapsed_sec": time.perf_counter() - t0,
        "filename": safe_name,
        "stream": _stream_info(info),
        "rs_corrected_bytes": rs_fixed,
        "duplicate_frames_skipped": dupes,
        "corrupt_frames_skipped": corrupt,
        "stego_mode": "stego-audio",
        "encrypted": env.is_encrypted,
        "compression": env.compression,
        "stored_size": env.stored_size,
        "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", "replace") if env.is_text else None,
    }

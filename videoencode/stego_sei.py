"""Zero-reencode H.264 / HEVC SEI bitstream steganography codec.

Embeds an encrypted/compressed VSTE envelope directly inside standard
``user_data_unregistered`` (payloadType=5) SEI NAL units distributed evenly
across existing video frames. Zero video or audio transcoding is performed,
so visual quality is 100% bit-identical to the cover video.

Injection uses a pure-Python MP4 box parser/rebuilder that updates ``stsz``,
``stco``/``co64`` for all tracks (including audio) and emits a ``+faststart``
MP4. Non-MP4 covers (MKV/TS/AVI) are losslessly remuxed via ``ffmpeg -c copy``.

Extraction streams Annex-B NAL units through FFmpeg's ``*_mp4toannexb``
bitstream filter, so hidden payloads survive lossless remuxing between MP4,
MOV, MKV, and TS containers.
"""

from __future__ import annotations

import json
import math
import shutil
import struct
import subprocess
import tempfile
import time
import zlib
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, BinaryIO

from .stego_envelope import (
    EnvelopeData,
    atomic_write_bytes,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)

SEI_UUID = b"VENCSEI1\x9f\x07\x0c\xfc\x20\x26\x01\x00"  # 16 bytes
SEI_CHUNK_MAGIC = b"VSEI"
SEI_CHUNK_HDR_STRUCT = struct.Struct("<4sIII")  # magic, chunk_idx, total_chunks, crc32
SEI_CHUNK_HDR_SIZE = SEI_CHUNK_HDR_STRUCT.size  # 16 bytes
DEFAULT_CHUNK_SIZE = 32768
MAX_CHUNK_SIZE = 65536

_CONTAINER_BOXES = {
    b"moov",
    b"trak",
    b"mdia",
    b"minf",
    b"stbl",
    b"edts",
    b"dinf",
    b"udta",
}
_SUPPORTED_VCODECS = {"h264", "hevc"}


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


def _probe_cover(video_path: Path) -> dict[str, Any]:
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

    fps = 30
    rate_str = v_stream.get("r_frame_rate") or v_stream.get("avg_frame_rate")
    if rate_str and "/" in rate_str:
        num_s, den_s = rate_str.split("/", 1)
        try:
            num, den = int(num_s), int(den_s)
            if den > 0 and num > 0:
                fps = max(1, round(num / den))
        except ValueError:
            pass

    nb_frames_raw = v_stream.get("nb_frames")
    nb_frames = int(nb_frames_raw) if nb_frames_raw and str(nb_frames_raw).isdigit() else None

    return {
        "video_path": str(video_path),
        "container": fmt.get("format_name", ""),
        "file_size_bytes": int(fmt.get("size", video_path.stat().st_size)),
        "duration_sec": float(fmt["duration"]) if fmt.get("duration") is not None else None,
        "width": int(v_stream["width"]),
        "height": int(v_stream["height"]),
        "fps": fps,
        "pix_fmt": str(v_stream.get("pix_fmt", "yuv420p")),
        "vcodec": str(v_stream.get("codec_name", "")),
        "nb_frames": nb_frames,
        "sample_rate": int(a_stream["sample_rate"]) if a_stream and a_stream.get("sample_rate") else 0,
        "channels": int(a_stream["channels"]) if a_stream and a_stream.get("channels") else 0,
        "acodec": str(a_stream.get("codec_name", "")) if a_stream else "",
        "tags": fmt.get("tags") or {},
    }


# ---------------------------------------------------------------------------
# SEI NAL unit encoding & emulation prevention bytes
# ---------------------------------------------------------------------------


def _add_epb(rbsp: bytes) -> bytes:
    """Insert H.264/HEVC emulation-prevention bytes (0x03) into an RBSP."""
    if b"\x00\x00" not in rbsp:
        return rbsp
    out = bytearray()
    n = len(rbsp)
    pos = 0
    while True:
        idx = rbsp.find(b"\x00\x00", pos)
        if idx == -1 or idx + 2 >= n:
            out.extend(rbsp[pos:])
            break
        if rbsp[idx + 2] <= 3:
            out.extend(rbsp[pos : idx + 2])
            out.append(3)
            pos = idx + 2
        else:
            out.extend(rbsp[pos : idx + 3])
            pos = idx + 3
    return bytes(out)


def _remove_epb(ebsp: bytes) -> bytes:
    """Strip H.264/HEVC emulation-prevention bytes (0x03) from an EBSP."""
    if b"\x00\x00\x03" not in ebsp:
        return ebsp
    out = bytearray()
    n = len(ebsp)
    pos = 0
    while True:
        idx = ebsp.find(b"\x00\x00\x03", pos)
        if idx == -1:
            out.extend(ebsp[pos:])
            break
        if idx + 3 < n and ebsp[idx + 3] <= 3:
            out.extend(ebsp[pos : idx + 2])
            pos = idx + 3
        else:
            out.extend(ebsp[pos : idx + 3])
            pos = idx + 3
    return bytes(out)


def _encode_sei_int(value: int) -> bytes:
    if value < 0:
        raise ValueError(f"SEI integer must be non-negative, got {value}")
    q, r = divmod(value, 255)
    return (b"\xff" * q) + bytes([r])


def _build_sei_nalu(codec: str, chunk_idx: int, total_chunks: int, chunk_data: bytes) -> bytes:
    """Build a raw H.264 or HEVC user_data_unregistered SEI NAL unit (no length/startcode prefix)."""
    crc = zlib.crc32(chunk_data) & 0xFFFFFFFF
    chunk_hdr = SEI_CHUNK_HDR_STRUCT.pack(SEI_CHUNK_MAGIC, chunk_idx, total_chunks, crc)
    user_payload = SEI_UUID + chunk_hdr + chunk_data

    # payloadType = 5 (user_data_unregistered)
    rbsp = b"\x05" + _encode_sei_int(len(user_payload)) + user_payload + b"\x80"
    ebsp = _add_epb(rbsp)

    if codec == "h264":
        return b"\x06" + ebsp
    if codec == "hevc":
        # PREFIX_SEI_NUT = 39 -> (39 << 1) = 0x4E, nuh_temporal_id_plus1 = 1
        return b"\x4e\x01" + ebsp
    raise ValueError(f"Unsupported codec for SEI embedding: {codec!r}")


# ---------------------------------------------------------------------------
# Pure-Python MP4 box tree parser / rebuilder
# ---------------------------------------------------------------------------


@dataclass
class _MP4Box:
    box_type: bytes
    payload: bytes = b""
    children: list[_MP4Box] | None = None
    uuid: bytes = b""

    def serialize(self) -> bytes:
        body = b"".join(c.serialize() for c in self.children) if self.children is not None else self.payload
        total = 8 + len(body)
        if self.box_type == b"uuid" and self.uuid:
            total += 16
            if total <= 0xFFFFFFFF:
                return struct.pack(">I4s", total, b"uuid") + self.uuid + body
            return struct.pack(">I4sQ", 1, b"uuid", total + 8) + self.uuid + body
        if total <= 0xFFFFFFFF:
            return struct.pack(">I4s", total, self.box_type) + body
        return struct.pack(">I4sQ", 1, self.box_type, total + 8) + body

    def find_child(self, box_type: bytes) -> _MP4Box | None:
        if not self.children:
            return None
        for child in self.children:
            if child.box_type == box_type:
                return child
        return None

    def find_children(self, box_type: bytes) -> list[_MP4Box]:
        if not self.children:
            return []
        return [c for c in self.children if c.box_type == box_type]


def _parse_boxes(data: bytes) -> list[_MP4Box]:
    boxes: list[_MP4Box] = []
    pos = 0
    end = len(data)
    while pos + 8 <= end:
        size, btype = struct.unpack_from(">I4s", data, pos)
        hdr_len = 8
        if size == 1:
            if pos + 16 > end:
                raise ValueError("Truncated MP4 extended box header")
            size = struct.unpack_from(">Q", data, pos + 8)[0]
            hdr_len = 16
        elif size == 0:
            size = end - pos
        if size < hdr_len or pos + size > end:
            raise ValueError(f"Invalid MP4 box size {size} for {btype!r} at offset {pos}")
        uuid_bytes = b""
        if btype == b"uuid":
            if hdr_len + 16 > size:
                raise ValueError("Truncated MP4 uuid box")
            uuid_bytes = data[pos + hdr_len : pos + hdr_len + 16]
            hdr_len += 16
        payload = data[pos + hdr_len : pos + size]
        if btype in _CONTAINER_BOXES:
            boxes.append(_MP4Box(box_type=btype, children=_parse_boxes(payload)))
        else:
            boxes.append(_MP4Box(box_type=btype, payload=payload, uuid=uuid_bytes))
        pos += size
    return boxes


def _scan_top_level_boxes(f: BinaryIO) -> list[tuple[bytes, int, int, int]]:
    """Return list of (box_type, file_offset, hdr_len, total_size) for top-level MP4 boxes."""
    f.seek(0, 2)
    file_len = f.tell()
    pos = 0
    out: list[tuple[bytes, int, int, int]] = []
    while pos + 8 <= file_len:
        f.seek(pos)
        hdr = f.read(16)
        if len(hdr) < 8:
            break
        size, btype = struct.unpack_from(">I4s", hdr, 0)
        hdr_len = 8
        if size == 1:
            if len(hdr) < 16:
                raise ValueError("Truncated MP4 extended header")
            size = struct.unpack_from(">Q", hdr, 8)[0]
            hdr_len = 16
        elif size == 0:
            size = file_len - pos
        if size < hdr_len or pos + size > file_len:
            raise ValueError(f"Invalid top-level MP4 box {btype!r} size={size} at {pos}")
        out.append((btype, pos, hdr_len, size))
        pos += size
    return out


def _read_nal_length_size(stsd_box: _MP4Box, codec: str) -> int:
    """Read NALU length-field byte size (1, 2, or 4) from avcC or hvcC inside stsd."""
    payload = stsd_box.payload
    if len(payload) < 8:
        return 4
    entry_count = struct.unpack_from(">I", payload, 4)[0]
    pos = 8
    for _ in range(entry_count):
        if pos + 8 > len(payload):
            break
        entry_size, entry_type = struct.unpack_from(">I4s", payload, pos)
        entry_end = pos + entry_size
        if entry_end > len(payload):
            break
        if entry_type in (b"avc1", b"avc3", b"hvc1", b"hev1", b"encv"):
            # VisualSampleEntry fixed fields after 8-byte box header = 78 bytes
            sub_pos = pos + 8 + 78
            while sub_pos + 8 <= entry_end:
                sub_size, sub_type = struct.unpack_from(">I4s", payload, sub_pos)
                if sub_size < 8 or sub_pos + sub_size > entry_end:
                    break
                cfg = payload[sub_pos + 8 : sub_pos + sub_size]
                if sub_type == b"avcC" and len(cfg) >= 5:
                    return (cfg[4] & 0x03) + 1
                if sub_type == b"hvcC" and len(cfg) >= 22:
                    return (cfg[21] & 0x03) + 1
                sub_pos += sub_size
        pos = entry_end
    return 4


@dataclass
class _TrackLayout:
    trak: _MP4Box
    stbl: _MP4Box
    is_video: bool
    sample_sizes: list[int]
    uniform_sample_size: int
    chunk_offsets: list[int]
    chunk_sample_counts: list[int]
    offset_box_type: bytes  # b"stco" or b"co64"
    new_chunk_offsets: list[int] = field(default_factory=list)


def _parse_track_layout(trak: _MP4Box) -> _TrackLayout | None:
    mdia = trak.find_child(b"mdia")
    if mdia is None:
        return None
    hdlr = mdia.find_child(b"hdlr")
    is_video = bool(hdlr and len(hdlr.payload) >= 12 and hdlr.payload[8:12] == b"vide")
    minf = mdia.find_child(b"minf")
    if minf is None:
        return None
    stbl = minf.find_child(b"stbl")
    if stbl is None:
        return None

    stsz = stbl.find_child(b"stsz")
    stsc = stbl.find_child(b"stsc")
    stco = stbl.find_child(b"stco")
    co64 = stbl.find_child(b"co64")
    if stsz is None or stsc is None or (stco is None and co64 is None):
        return None

    # Parse stsz
    uniform_size, sample_count = struct.unpack_from(">II", stsz.payload, 4)
    if uniform_size != 0:
        sample_sizes = [uniform_size] * sample_count
    else:
        sample_sizes = list(struct.unpack_from(f">{sample_count}I", stsz.payload, 12))

    # Parse stco / co64
    if stco is not None:
        offset_box_type = b"stco"
        chunk_count = struct.unpack_from(">I", stco.payload, 4)[0]
        chunk_offsets = list(struct.unpack_from(f">{chunk_count}I", stco.payload, 8))
    else:
        assert co64 is not None
        offset_box_type = b"co64"
        chunk_count = struct.unpack_from(">I", co64.payload, 4)[0]
        chunk_offsets = list(struct.unpack_from(f">{chunk_count}Q", co64.payload, 8))

    # Parse stsc -> expand sample counts per chunk
    stsc_count = struct.unpack_from(">I", stsc.payload, 4)[0]
    entries = [
        struct.unpack_from(">III", stsc.payload, 8 + i * 12)
        for i in range(stsc_count)
    ]
    chunk_sample_counts = [0] * chunk_count
    for idx, (first_chunk, samples_per_chunk, _sdi) in enumerate(entries):
        start_c = max(0, first_chunk - 1)
        end_c = entries[idx + 1][0] - 1 if idx + 1 < len(entries) else chunk_count
        for c in range(start_c, min(end_c, chunk_count)):
            chunk_sample_counts[c] = samples_per_chunk

    return _TrackLayout(
        trak=trak,
        stbl=stbl,
        is_video=is_video,
        sample_sizes=sample_sizes,
        uniform_sample_size=uniform_size,
        chunk_offsets=chunk_offsets,
        chunk_sample_counts=chunk_sample_counts,
        offset_box_type=offset_box_type,
    )


def _set_offset_box(stbl: _MP4Box, offsets: list[int], use_co64: bool) -> None:
    assert stbl.children is not None
    if use_co64:
        new_box = _MP4Box(
            box_type=b"co64",
            payload=struct.pack(">II", 0, len(offsets)) + struct.pack(f">{len(offsets)}Q", *offsets),
        )
    else:
        new_box = _MP4Box(
            box_type=b"stco",
            payload=struct.pack(">II", 0, len(offsets)) + struct.pack(f">{len(offsets)}I", *offsets),
        )
    for idx, child in enumerate(stbl.children):
        if child.box_type in (b"stco", b"co64"):
            stbl.children[idx] = new_box
            return
    stbl.children.append(new_box)


def _set_stsz_box(stbl: _MP4Box, sample_sizes: list[int]) -> None:
    assert stbl.children is not None
    payload = struct.pack(">III", 0, 0, len(sample_sizes)) + struct.pack(
        f">{len(sample_sizes)}I", *sample_sizes
    )
    new_box = _MP4Box(box_type=b"stsz", payload=payload)
    for idx, child in enumerate(stbl.children):
        if child.box_type == b"stsz":
            stbl.children[idx] = new_box
            return


def _inject_sei_into_mp4(
    mp4_in: Path,
    mp4_out: Path,
    codec: str,
    chunks: list[bytes],
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, int]:
    """Inject SEI chunks into an MP4 file with zero transcoding and exact faststart offsets."""
    with open(mp4_in, "rb", buffering=1024 * 1024) as src:
        top_boxes = _scan_top_level_boxes(src)
        moov_entry = next((b for b in top_boxes if b[0] == b"moov"), None)
        if moov_entry is None:
            raise ValueError("MP4 file is missing a 'moov' box")

        # Keep non-moov, non-mdat header boxes (usually ftyp, optional free)
        prefix_bytes_list: list[bytes] = []
        for btype, offset, _hdr_len, size in top_boxes:
            if btype in (b"moov", b"mdat"):
                continue
            # Keep ftyp at front; drop stray free boxes or move after moov
            if btype == b"ftyp":
                src.seek(offset)
                prefix_bytes_list.append(src.read(size))

        _, moov_off, moov_hdr, moov_size = moov_entry
        src.seek(moov_off + moov_hdr)
        moov_box = _MP4Box(box_type=b"moov", children=_parse_boxes(src.read(moov_size - moov_hdr)))

        traks = moov_box.find_children(b"trak")
        tracks: list[_TrackLayout] = []
        video_track: _TrackLayout | None = None
        for t in traks:
            layout = _parse_track_layout(t)
            if layout is None:
                continue
            tracks.append(layout)
            if layout.is_video and video_track is None:
                video_track = layout

        if video_track is None:
            raise ValueError("No supported video track table found in MP4")
        num_video_samples = len(video_track.sample_sizes)
        if num_video_samples == 0:
            raise ValueError("Cover video contains 0 video samples")

        stsd = video_track.stbl.find_child(b"stsd")
        if stsd is None:
            raise ValueError("Video track missing 'stsd' box")
        nal_len_size = _read_nal_length_size(stsd, codec)
        if nal_len_size not in (1, 2, 4):
            nal_len_size = 4

        # Build sample_idx -> list[SEI prefixed bytes] spreading chunks smoothly
        total_chunks = len(chunks)
        sample_prefixes: dict[int, bytearray] = {}
        sei_bytes_total = 0
        for ci, chunk_data in enumerate(chunks):
            nalu = _build_sei_nalu(codec, ci, total_chunks, chunk_data)
            if nal_len_size == 1 and len(nalu) > 0xFF:
                raise ValueError("Cover video uses 1-byte NAL length prefix; too small for SEI chunk")
            if nal_len_size == 2 and len(nalu) > 0xFFFF:
                raise ValueError("Cover video uses 2-byte NAL length prefix; too small for SEI chunk")
            prefixed = len(nalu).to_bytes(nal_len_size, "big") + nalu
            target_sample = (ci * num_video_samples) // total_chunks
            sample_prefixes.setdefault(target_sample, bytearray()).extend(prefixed)
            sei_bytes_total += len(prefixed)

        # Build list of all chunks across all tracks sorted by original offset
        all_chunks: list[tuple[int, int, int, int, int]] = []
        # tuple: (orig_offset, track_idx, chunk_idx, first_sample_idx, sample_count)
        for ti, tr in enumerate(tracks):
            s_cursor = 0
            for ci, (off, scount) in enumerate(zip(tr.chunk_offsets, tr.chunk_sample_counts)):
                all_chunks.append((off, ti, ci, s_cursor, scount))
                s_cursor += scount
            tr.new_chunk_offsets = [0] * len(tr.chunk_offsets)

        all_chunks.sort(key=lambda item: item[0])

        # Compute exact new video sample sizes and relative chunk offsets inside mdat payload
        new_video_sizes = list(video_track.sample_sizes)
        rel_cursor = 0
        for _orig_off, ti, ci, first_s, scount in all_chunks:
            tr = tracks[ti]
            tr.new_chunk_offsets[ci] = rel_cursor
            if tr is video_track:
                for si in range(first_s, first_s + scount):
                    extra = len(sample_prefixes[si]) if si in sample_prefixes else 0
                    new_size = tr.sample_sizes[si] + extra
                    new_video_sizes[si] = new_size
                    rel_cursor += new_size
            else:
                for si in range(first_s, first_s + scount):
                    rel_cursor += tr.sample_sizes[si]

        mdat_payload_size = rel_cursor
        mdat_hdr_size = 16 if (8 + mdat_payload_size) > 0xFFFFFFFF else 8

        # Update video stsz
        _set_stsz_box(video_track.stbl, new_video_sizes)

        # Solve exact faststart moov size and absolute stco/co64 offsets (converges in <= 2 passes)
        prefix_bytes = b"".join(prefix_bytes_list)
        use_co64 = [tr.offset_box_type == b"co64" for tr in tracks]
        for ti, tr in enumerate(tracks):
            _set_offset_box(tr.stbl, tr.new_chunk_offsets, use_co64[ti])

        moov_bytes = b""
        for _ in range(4):
            moov_bytes = moov_box.serialize()
            mdat_data_start = len(prefix_bytes) + len(moov_bytes) + mdat_hdr_size
            changed = False
            for ti, tr in enumerate(tracks):
                abs_offsets = [mdat_data_start + r for r in tr.new_chunk_offsets]
                need_64 = use_co64[ti] or (bool(abs_offsets) and max(abs_offsets) > 0xFFFFFFFF)
                if need_64 != use_co64[ti]:
                    use_co64[ti] = need_64
                    changed = True
                _set_offset_box(tr.stbl, abs_offsets, use_co64[ti])
            if not changed:
                moov_bytes = moov_box.serialize()
                break

        # Final write: prefix (ftyp) + moov + mdat
        mp4_out.parent.mkdir(parents=True, exist_ok=True)
        with open(mp4_out, "wb", buffering=1024 * 1024) as dst:
            dst.write(prefix_bytes)
            dst.write(moov_bytes)
            if mdat_hdr_size == 16:
                dst.write(struct.pack(">I4sQ", 1, b"mdat", 16 + mdat_payload_size))
            else:
                dst.write(struct.pack(">I4s", 8 + mdat_payload_size, b"mdat"))

            total_all = len(all_chunks)
            last_emit = 0.0
            for idx, (orig_off, ti, _ci, first_s, scount) in enumerate(all_chunks):
                tr = tracks[ti]
                src.seek(orig_off)
                if tr is video_track:
                    si = first_s
                    end_s = first_s + scount
                    while si < end_s:
                        if si in sample_prefixes:
                            dst.write(sample_prefixes[si])
                            raw_sample = src.read(tr.sample_sizes[si])
                            if len(raw_sample) != tr.sample_sizes[si]:
                                raise ValueError(
                                    f"Truncated MP4 video sample {si} at offset {orig_off}"
                                )
                            dst.write(raw_sample)
                            si += 1
                        else:
                            run_start = si
                            run_len = 0
                            while si < end_s and si not in sample_prefixes:
                                run_len += tr.sample_sizes[si]
                                si += 1
                            raw_run = src.read(run_len)
                            if len(raw_run) != run_len:
                                raise ValueError(
                                    f"Truncated MP4 video samples {run_start}..{si - 1} at offset {orig_off}"
                                )
                            dst.write(raw_run)
                else:
                    chunk_bytes = sum(tr.sample_sizes[first_s : first_s + scount])
                    raw_chunk = src.read(chunk_bytes)
                    if len(raw_chunk) != chunk_bytes:
                        raise ValueError(
                            f"Truncated MP4 chunk at offset {orig_off}"
                        )
                    dst.write(raw_chunk)

                if progress_cb is not None:
                    now = time.monotonic()
                    if now - last_emit >= 0.1 or idx + 1 == total_all:
                        last_emit = now
                        pct = 20.0 + 75.0 * ((idx + 1) / max(1, total_all))
                        _emit_progress(
                            progress_cb,
                            {
                                "phase": "embedding",
                                "percent": round(pct, 1),
                                "frame": idx + 1,
                                "total_frames": total_all,
                                "message": f"Injecting SEI NALUs ({idx + 1}/{total_all} chunks)...",
                            },
                        )

        return {
            "video_samples": num_video_samples,
            "sei_chunks": total_chunks,
            "sei_bytes": sei_bytes_total,
        }


# ---------------------------------------------------------------------------
# Universal Annex-B SEI extraction (works across MP4, MOV, MKV, TS)
# ---------------------------------------------------------------------------


def _parse_sei_nalu_for_chunks(
    codec: str,
    nalu: bytes,
) -> list[tuple[int, int, bytes]]:
    """Extract matching (chunk_idx, total_chunks, chunk_data) tuples from one SEI NAL unit."""
    if codec == "h264":
        if len(nalu) < 2 or (nalu[0] & 0x1F) != 6:
            return []
        ebsp = nalu[1:]
    elif codec == "hevc":
        if len(nalu) < 3 or ((nalu[0] >> 1) & 0x3F) != 39:
            return []
        ebsp = nalu[2:]
    else:
        return []

    rbsp = _remove_epb(ebsp)
    n = len(rbsp)
    pos = 0
    found: list[tuple[int, int, bytes]] = []
    uuid_len = len(SEI_UUID)

    while pos < n:
        if pos == n - 1 and rbsp[pos] == 0x80:
            break
        # Read payloadType
        payload_type = 0
        while pos < n and rbsp[pos] == 0xFF:
            payload_type += 255
            pos += 1
        if pos >= n:
            break
        payload_type += rbsp[pos]
        pos += 1

        # Read payloadSize
        payload_size = 0
        while pos < n and rbsp[pos] == 0xFF:
            payload_size += 255
            pos += 1
        if pos >= n:
            break
        payload_size += rbsp[pos]
        pos += 1

        if pos + payload_size > n:
            break
        body = rbsp[pos : pos + payload_size]
        pos += payload_size

        if payload_type == 5 and payload_size >= uuid_len + SEI_CHUNK_HDR_SIZE:
            if body[:uuid_len] == SEI_UUID:
                magic, chunk_idx, total_chunks, expected_crc = SEI_CHUNK_HDR_STRUCT.unpack_from(
                    body, uuid_len
                )
                if magic == SEI_CHUNK_MAGIC and total_chunks > 0 and chunk_idx < total_chunks:
                    chunk_data = body[uuid_len + SEI_CHUNK_HDR_SIZE :]
                    if (zlib.crc32(chunk_data) & 0xFFFFFFFF) == expected_crc:
                        found.append((chunk_idx, total_chunks, chunk_data))
    return found


def _iter_annexb_nalus(
    stream: BinaryIO,
    stop_event: dict[str, bool] | None = None,
    *,
    sei_codec: str | None = None,
    max_bytes: int | None = None,
):
    """Yield individual NAL units (without start codes) from an Annex-B byte stream."""
    buf = bytearray()
    read_size = 1024 * 1024
    start_code_re_3 = b"\x00\x00\x01"
    total_read = 0

    while True:
        if stop_event and stop_event.get("stop"):
            return
        chunk = stream.read(read_size)
        if not chunk:
            break
        total_read += len(chunk)
        buf.extend(chunk)
        # Find first start code
        pos = 0
        while True:
            idx3 = buf.find(start_code_re_3, pos)
            if idx3 == -1:
                break
            sc_start = idx3 - 1 if idx3 > 0 and buf[idx3 - 1] == 0 else idx3
            sc_len = 4 if sc_start != idx3 else 3
            nal_start = sc_start + sc_len

            # Find next start code
            next3 = buf.find(start_code_re_3, nal_start)
            if next3 == -1:
                # Keep from current start code onwards
                del buf[:sc_start]
                pos = 0
                break
            next_start = next3 - 1 if next3 > nal_start and buf[next3 - 1] == 0 else next3
            nal_len = next_start - nal_start
            if sei_codec == "h264":
                if nal_len >= 2 and (buf[nal_start] & 0x1F) == 6:
                    yield bytes(buf[nal_start:next_start])
            elif sei_codec == "hevc":
                if nal_len >= 3 and ((buf[nal_start] >> 1) & 0x3F) == 39:
                    yield bytes(buf[nal_start:next_start])
            else:
                yield bytes(buf[nal_start:next_start])
            pos = next_start
        if pos > 0:
            del buf[:pos]
        if max_bytes is not None and total_read >= max_bytes:
            break

    # Flush trailing NAL unit
    if buf:
        idx3 = buf.find(start_code_re_3)
        if idx3 != -1:
            sc_len = 3
            if idx3 > 0 and buf[idx3 - 1] == 0:
                sc_len = 4
                idx3 -= 1
            nal_start = idx3 + sc_len
            tail_len = len(buf) - nal_start
            if tail_len > 0:
                if sei_codec == "h264":
                    if tail_len >= 2 and (buf[nal_start] & 0x1F) == 6:
                        yield bytes(buf[nal_start:])
                elif sei_codec == "hevc":
                    if tail_len >= 3 and ((buf[nal_start] >> 1) & 0x3F) == 39:
                        yield bytes(buf[nal_start:])
                else:
                    yield bytes(buf[nal_start:])


def _extract_sei_blob(
    video_path: Path,
    *,
    probe_only: bool = False,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> tuple[bytes, dict[str, Any]] | None:
    """Scan a video stream for VENCSEI1 user_data_unregistered NAL units."""
    ffmpeg = _require_tool("ffmpeg")
    info = dict(stream_info) if stream_info is not None else _probe_cover(video_path)
    codec = info["vcodec"]
    if codec not in _SUPPORTED_VCODECS:
        return None

    bsf = "h264_mp4toannexb" if codec == "h264" else "hevc_mp4toannexb"
    out_fmt = "h264" if codec == "h264" else "hevc"
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        str(video_path),
        "-map",
        "0:v:0",
        "-c:v",
        "copy",
        "-bsf:v",
        bsf,
        "-f",
        out_fmt,
        "pipe:1",
    ]

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=1024 * 1024,
    )
    assert proc.stdout is not None
    chunks: dict[int, bytes] = {}
    expected_total: int | None = None
    found_any = False

    try:
        for nalu in _iter_annexb_nalus(
            proc.stdout,
            sei_codec=codec,
            max_bytes=(8 * 1024 * 1024 if probe_only else None),
        ):
            for c_idx, c_total, c_data in _parse_sei_nalu_for_chunks(codec, nalu):
                found_any = True
                if probe_only:
                    return b"", info
                if expected_total is None:
                    expected_total = c_total
                elif c_total != expected_total:
                    continue
                if c_idx not in chunks:
                    chunks[c_idx] = c_data
                    if progress_cb is not None:
                        pct = 10.0 + 80.0 * (len(chunks) / expected_total)
                        _emit_progress(
                            progress_cb,
                            {
                                "phase": "scanning",
                                "percent": round(pct, 1),
                                "frame": len(chunks),
                                "total_frames": expected_total,
                                "message": f"Extracted SEI chunk {len(chunks)}/{expected_total}",
                            },
                        )
                if len(chunks) >= expected_total:
                    break
            if expected_total is not None and len(chunks) >= expected_total:
                break
    finally:
        if proc.stdout and not proc.stdout.closed:
            proc.stdout.close()
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=3)
        if proc.stderr and not proc.stderr.closed:
            proc.stderr.close()

    if not found_any or expected_total is None:
        return None
    if len(chunks) != expected_total:
        raise ValueError(
            f"Incomplete SEI payload: recovered {len(chunks)}/{expected_total} chunks "
            "(the video may have been truncated or re-encoded)"
        )

    blob = b"".join(chunks[i] for i in range(expected_total))
    info["sei_chunks"] = expected_total
    return blob, info


# ---------------------------------------------------------------------------
# Public API
# ---------------------------------------------------------------------------


def has_sei_payload(
    video_path: str | Path,
    *,
    stream_info: dict[str, Any] | None = None,
) -> bool:
    """Quickly check whether a video file contains a VENCSEI1 bitstream payload."""
    try:
        return (
            _extract_sei_blob(
                Path(video_path),
                probe_only=True,
                stream_info=stream_info,
            )
            is not None
        )
    except Exception:
        return False


def encode_sei_file(
    input_path: str | Path | None,
    cover_path: str | Path,
    output_path: str | Path,
    *,
    text_data: str | None = None,
    filename: str | None = None,
    password: str | None = None,
    keyfile: str | Path | None = None,
    chunk_size: int = DEFAULT_CHUNK_SIZE,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Embed a file or text string into an existing H.264/HEVC video with zero re-encoding."""
    if text_data is None and input_path is None:
        raise ValueError("Provide either an input file or text payload")
    if not (1024 <= chunk_size <= MAX_CHUNK_SIZE):
        raise ValueError(f"chunk_size must be in 1024..{MAX_CHUNK_SIZE}, got {chunk_size}")

    t0 = time.perf_counter()
    cover = Path(cover_path)
    out = Path(output_path)
    info = _probe_cover(cover)
    codec = info["vcodec"]
    if codec not in _SUPPORTED_VCODECS:
        raise ValueError(
            f"SEI bitstream mode requires an H.264 or HEVC cover video, got {codec!r}. "
            "Use a perceptual preset (e.g. stego-balanced) instead."
        )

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

    num_chunks = max(1, math.ceil(len(envelope_blob) / chunk_size))
    chunks = [
        envelope_blob[i * chunk_size : (i + 1) * chunk_size]
        for i in range(num_chunks)
    ]

    # If cover is not already MP4/MOV, losslessly remux to a temp MP4 first
    is_mp4_like = any(ext in info["container"].lower() for ext in ("mp4", "mov", "m4a", "m4v"))
    if is_mp4_like:
        patch_stats = _inject_sei_into_mp4(cover, out, codec, chunks, progress_cb=progress_cb)
    else:
        ffmpeg = _require_tool("ffmpeg")
        with tempfile.TemporaryDirectory(prefix="venc_sei_") as td:
            remuxed = Path(td) / "cover.mp4"
            _emit_progress(
                progress_cb,
                {
                    "phase": "remuxing",
                    "percent": 12.0,
                    "message": "Losslessly remuxing cover container to MP4...",
                },
            )
            cmd = [
                ffmpeg,
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                str(cover),
                "-c",
                "copy",
                "-movflags",
                "+faststart",
                "-y",
                str(remuxed),
            ]
            res = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if res.returncode != 0:
                raise RuntimeError(f"Failed to remux cover to MP4: {res.stderr.strip()}")
            patch_stats = _inject_sei_into_mp4(remuxed, out, codec, chunks, progress_cb=progress_cb)

    elapsed = time.perf_counter() - t0
    output_size = out.stat().st_size
    duration_sec = info["duration_sec"] or (patch_stats["video_samples"] / max(1, info["fps"]))
    effective_bps = (len(raw_payload) * 8) / max(1e-6, duration_sec)

    _emit_progress(
        progress_cb,
        {
            "phase": "finalizing",
            "percent": 100.0,
            "message": "SEI embedding complete.",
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
        "frames": patch_stats["video_samples"],
        "duration_sec": duration_sec,
        "video_payload_bytes": env_meta["envelope_size"],
        "audio_payload_bytes": 0,
        "video_bps": effective_bps,
        "audio_bps": 0,
        "total_bps": effective_bps,
        "elapsed_sec": elapsed,
        "stego_mode": "stego-sei",
        "encrypted": env_meta["encrypted"],
        "compression": env_meta["compression"],
        "is_text": env_meta["is_text"],
        "sei_chunks": patch_stats["sei_chunks"],
        "sei_bytes": patch_stats["sei_bytes"],
    }


def _stream_info_sei(info: dict[str, Any]) -> dict[str, Any]:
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
        "pcm_fmt": "sei-bitstream",
        "acodec": info.get("acodec", ""),
        "v_frame_bytes": 0,
        "a_frame_bytes": 0,
        "tags": info.get("tags") or {},
    }


def inspect_sei_video(
    video_path: str | Path,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Extract and inspect a VENCSEI1 payload without writing anything to disk."""
    v_path = Path(video_path)
    result = _extract_sei_blob(v_path, stream_info=stream_info)
    if result is None:
        raise ValueError(f"No VideoEncode SEI stego payload found in {v_path}")
    blob, info = result
    env: EnvelopeData = unpack_envelope(blob, password=password, keyfile=keyfile)
    return {
        "stream": _stream_info_sei(info),
        "envelope": env,
        "stego_mode": "stego-sei",
    }


def decode_sei_video(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    password: str | None = None,
    keyfile: str | Path | None = None,
    stream_info: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Extract, authenticate, verify, and atomically write an SEI-embedded payload."""
    t0 = time.perf_counter()
    v_path = Path(video_path)
    result = _extract_sei_blob(v_path, stream_info=stream_info, progress_cb=progress_cb)
    if result is None:
        raise ValueError(f"No VideoEncode SEI stego payload found in {v_path}")
    blob, info = result

    _emit_progress(
        progress_cb,
        {
            "phase": "verifying",
            "percent": 94.0,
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
        "frames_read": info.get("sei_chunks", 0),
        "elapsed_sec": elapsed,
        "filename": safe_name,
        "stream": _stream_info_sei(info),
        "stego_mode": "stego-sei",
        "encrypted": env.is_encrypted,
        "compression": env.compression,
        "is_text": env.is_text,
        "text_preview": env.payload[:512].decode("utf-8", errors="replace") if env.is_text else None,
    }

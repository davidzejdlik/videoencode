"""Binary header format and SHA-256 helpers for raw video+audio payloads."""

from __future__ import annotations

import hashlib
import os
import struct
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

MAGIC = b"VENC0001"
VERSION = 1
FIXED_HEADER_STRUCT = struct.Struct("<8sHHQQQ32sH")
FIXED_HEADER_SIZE = FIXED_HEADER_STRUCT.size  # 70 bytes
_HASH_CHUNK_SIZE = 4 * 1024 * 1024


@dataclass(frozen=True)
class PayloadHeader:
    version: int
    flags: int
    file_size: int
    v_frame_bytes: int
    a_frame_bytes: int
    sha256: bytes
    filename: str
    header_len: int

    @property
    def sha256_hex(self) -> str:
        return self.sha256.hex()


def pack_header(
    file_size: int,
    v_frame_bytes: int,
    a_frame_bytes: int,
    sha256: bytes,
    filename: str,
    flags: int = 0,
) -> bytes:
    if len(sha256) != 32:
        raise ValueError(f"sha256 digest must be 32 bytes, got {len(sha256)}")
    if file_size < 0:
        raise ValueError(f"file_size must be non-negative, got {file_size}")
    if v_frame_bytes <= 0 or a_frame_bytes < 0:
        raise ValueError(
            f"Invalid frame sizes: v_frame_bytes={v_frame_bytes}, a_frame_bytes={a_frame_bytes}"
        )
    basename = os.path.basename(filename)
    name_bytes = basename.encode("utf-8")
    if len(name_bytes) > 65535:
        raise ValueError(f"Encoded filename too long ({len(name_bytes)} bytes > 65535)")
    total_len = FIXED_HEADER_SIZE + len(name_bytes)
    if total_len > v_frame_bytes:
        raise ValueError(
            f"Header ({total_len} bytes) does not fit in a single video frame "
            f"({v_frame_bytes} bytes)"
        )
    fixed = FIXED_HEADER_STRUCT.pack(
        MAGIC,
        VERSION,
        flags,
        file_size,
        v_frame_bytes,
        a_frame_bytes,
        sha256,
        len(name_bytes),
    )
    return fixed + name_bytes


def unpack_header(buf: bytes) -> PayloadHeader:
    if len(buf) < FIXED_HEADER_SIZE:
        raise ValueError(
            f"Buffer too short for header: got {len(buf)} bytes, need at least {FIXED_HEADER_SIZE}"
        )
    magic, version, flags, file_size, v_frame_bytes, a_frame_bytes, sha256, name_len = (
        FIXED_HEADER_STRUCT.unpack_from(buf, 0)
    )
    if magic != MAGIC:
        raise ValueError(f"Invalid header magic: {magic!r} (expected {MAGIC!r})")
    if version != VERSION:
        raise ValueError(f"Unsupported header version: {version} (expected {VERSION})")
    header_len = FIXED_HEADER_SIZE + name_len
    if len(buf) < header_len:
        raise ValueError(
            f"Buffer truncated in filename: got {len(buf)} bytes, need {header_len}"
        )
    if header_len > v_frame_bytes:
        raise ValueError(
            f"Corrupt header: header_len ({header_len}) > v_frame_bytes ({v_frame_bytes})"
        )
    filename = buf[FIXED_HEADER_SIZE:header_len].decode("utf-8")
    return PayloadHeader(
        version=version,
        flags=flags,
        file_size=file_size,
        v_frame_bytes=v_frame_bytes,
        a_frame_bytes=a_frame_bytes,
        sha256=sha256,
        filename=filename,
        header_len=header_len,
    )


def compute_file_sha256(
    path: str | Path,
    progress_cb: Callable[[int, int], None] | None = None,
) -> tuple[int, bytes]:
    total_size = os.path.getsize(path)
    if progress_cb is None:
        with open(path, "rb") as f:
            digest = hashlib.file_digest(f, "sha256").digest()
        return total_size, digest

    hasher = hashlib.sha256()
    buf = bytearray(8 * 1024 * 1024)
    mv = memoryview(buf)
    total = 0
    last_emit = 0.0
    with open(path, "rb") as f:
        while True:
            n = f.readinto(buf)
            if not n:
                break
            hasher.update(mv[:n])
            total += n
            now = time.monotonic()
            if now - last_emit >= 0.1 or total >= total_size:
                progress_cb(total, total_size)
                last_emit = now
    if total == 0:
        progress_cb(0, total_size)
    return total, hasher.digest()

"""Shared steganography envelope: auto-compression, AES-256-GCM encryption, and safe writes."""

from __future__ import annotations

import base64
import hashlib
import lzma
import os
import re
import struct
import tempfile
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives.ciphers.aead import AESGCM

ENVELOPE_MAGIC = b"VSTE"
ENVELOPE_VERSION = 1

FLAG_COMPRESSED_ZLIB = 1 << 0
FLAG_COMPRESSED_LZMA = 1 << 1
FLAG_ENCRYPTED_GCM = 1 << 2
FLAG_TEXT = 1 << 3
FLAG_KEYFILE = 1 << 4

# Outer header (authenticated as AAD when AES-256-GCM is enabled):
# magic(4), version(1), flags(1), salt(16), nonce(12), body_len(4) = 38 bytes
OUTER_HEADER_STRUCT = struct.Struct("<4sBB16s12sI")
OUTER_HEADER_SIZE = OUTER_HEADER_STRUCT.size

# Inner plaintext header (encrypted inside AES-GCM when encryption is enabled):
# orig_size(8), name_len(2), orig_sha256(32) = 42 bytes
INNER_HEADER_STRUCT = struct.Struct("<QH32s")
INNER_HEADER_SIZE = INNER_HEADER_STRUCT.size

_SCRYPT_N = 32768
_SCRYPT_R = 8
_SCRYPT_P = 1
_KEY_LEN = 32
_SALT_LEN = 16
_NONCE_LEN = 12
_LZMA_THRESHOLD = 512

_CONTROL_CHARS_RE = re.compile(r"[\x00-\x1f\x7f]+")


class EnvelopeError(ValueError):
    """Raised when a steganography envelope is invalid or corrupted."""


class EnvelopeAuthError(EnvelopeError):
    """Raised when decryption fails due to missing/wrong key or tampered ciphertext."""


@dataclass(frozen=True)
class EnvelopeData:
    filename: str
    orig_size: int
    stored_size: int
    sha256: bytes
    payload: bytes
    is_encrypted: bool
    compression: str  # "none" | "zlib" | "lzma"
    is_text: bool
    flags: int
    used_keyfile: bool

    @property
    def sha256_hex(self) -> str:
        return self.sha256.hex()

    @property
    def compression_ratio(self) -> float:
        if self.orig_size <= 0:
            return 1.0
        return self.stored_size / self.orig_size


def _compress_best(raw: bytes) -> tuple[bytes, int, str]:
    """Compress using zlib (or lzma for >= 512 B) only when strictly smaller."""
    best_data = raw
    best_flag = 0
    best_name = "none"
    raw_len = len(raw)

    if raw_len:
        z_data: bytes | None = None
        z_level = 6 if raw_len >= 1_048_576 else 9
        try:
            z_data = zlib.compress(raw, level=z_level)
            if len(z_data) < len(best_data):
                best_data = z_data
                best_flag = FLAG_COMPRESSED_ZLIB
                best_name = "zlib"
        except zlib.error:
            pass

        # Skip expensive LZMA on large incompressible/high-entropy payloads (JPEG/ZIP/random)
        skip_lzma = (
            z_data is not None
            and raw_len >= 4096
            and len(z_data) >= int(raw_len * 0.995)
        )
        if not skip_lzma and raw_len >= _LZMA_THRESHOLD:
            try:
                l_data = lzma.compress(raw, preset=6)
                if len(l_data) < len(best_data):
                    best_data = l_data
                    best_flag = FLAG_COMPRESSED_LZMA
                    best_name = "lzma"
            except lzma.LZMAError:
                pass

    return best_data, best_flag, best_name


def load_keyfile(path: str | Path) -> bytes:
    """Load a 32-byte key from a keyfile (raw 32B, hex, or base64/base64url)."""
    kf = Path(path)
    if not kf.is_file():
        raise FileNotFoundError(f"Keyfile not found: {kf}")
    raw = kf.read_bytes()
    if len(raw) == _KEY_LEN:
        return raw

    text = raw.strip().decode("ascii", errors="ignore")
    # Try urlsafe base64 (our generator's format) or standard base64
    for decoder in (base64.urlsafe_b64decode, base64.b64decode):
        try:
            padded = text + "=" * ((4 - len(text) % 4) % 4)
            decoded = decoder(padded.encode("ascii"))
            if len(decoded) == _KEY_LEN:
                return decoded
        except (ValueError, UnicodeEncodeError):
            continue

    # Try hex
    try:
        decoded_hex = bytes.fromhex(text)
        if len(decoded_hex) == _KEY_LEN:
            return decoded_hex
    except ValueError:
        pass

    raise ValueError(
        f"Invalid keyfile {kf}: expected 32 raw bytes, 64 hex chars, or base64url-encoded 32-byte key"
    )


def generate_keyfile(path: str | Path, *, force: bool = False) -> Path:
    """Generate a cryptographically secure 256-bit keyfile with mode 0600."""
    dest = Path(path)
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and not force:
        raise FileExistsError(f"Keyfile already exists (use --force to overwrite): {dest}")
    encoded = base64.urlsafe_b64encode(os.urandom(_KEY_LEN)) + b"\n"
    fd, tmp_name = tempfile.mkstemp(prefix=".venc_key_", dir=str(dest.parent))
    try:
        os.chmod(tmp_name, 0o600)
        with os.fdopen(fd, "wb") as f:
            f.write(encoded)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_name, dest)
        os.chmod(dest, 0o600)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise
    return dest


def derive_key_from_password(password: str, salt: bytes) -> bytes:
    """Derive a 256-bit encryption key from a passphrase using scrypt."""
    if len(salt) != _SALT_LEN:
        raise ValueError(f"Salt must be {_SALT_LEN} bytes, got {len(salt)}")
    return hashlib.scrypt(
        password.encode("utf-8"),
        salt=salt,
        n=_SCRYPT_N,
        r=_SCRYPT_R,
        p=_SCRYPT_P,
        maxmem=64 * 1024 * 1024,
        dklen=_KEY_LEN,
    )


def derive_channel_seed(
    password: str | None = None,
    keyfile: str | Path | None = None,
) -> bytes:
    """Return a deterministic 32-byte seed for QIM block permutation and dithering."""
    if keyfile is not None:
        secret = b"kf:" + load_keyfile(keyfile)
        return hashlib.sha256(b"VENC-QIM-SEED-v1:" + secret).digest()
    if password is not None and password != "":
        secret = b"pw:" + password.encode("utf-8")
        return hashlib.sha256(b"VENC-QIM-SEED-v1:" + secret).digest()
    return hashlib.sha256(b"VENC-QIM-PUBLIC-v1").digest()


def sanitize_output_filename(name: str, default: str = "extracted.bin") -> str:
    """Sanitize an embedded filename to prevent path traversal and control chars."""
    if not name:
        return default
    # Strip both POSIX and Windows directory components
    cleaned = name.replace("\\", "/").split("/")[-1]
    cleaned = _CONTROL_CHARS_RE.sub("", cleaned).strip()
    # Reject traversal or hidden-only names
    if cleaned in ("", ".", ".."):
        return default
    cleaned = cleaned.lstrip(".")
    if not cleaned:
        return default
    # Guard length for common filesystems (255 bytes UTF-8)
    raw_bytes = cleaned.encode("utf-8")
    if len(raw_bytes) > 200:
        stem, dot, ext = cleaned.rpartition(".")
        if dot and len(ext.encode("utf-8")) <= 20:
            max_stem = 200 - 1 - len(ext.encode("utf-8"))
            stem_trim = stem.encode("utf-8")[:max_stem].decode("utf-8", errors="ignore")
            cleaned = f"{stem_trim}.{ext}" if stem_trim else default
        else:
            cleaned = raw_bytes[:200].decode("utf-8", errors="ignore") or default
    return cleaned


def atomic_write_bytes(dest: str | Path, data: bytes, *, force: bool = False) -> Path:
    """Write verified bytes atomically to dest, refusing overwrite unless force=True."""
    out_path = Path(dest)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    if out_path.exists() and not force:
        raise FileExistsError(
            f"Output file already exists (use --force to overwrite): {out_path}"
        )
    fd, tmp_name = tempfile.mkstemp(prefix=".venc_out_", dir=str(out_path.parent))
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_name, out_path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise
    return out_path


def _resolve_encrypt_params(
    password: str | None,
    keyfile: str | Path | None,
) -> tuple[bytes | None, bytes, bool]:
    """Return (key, salt, used_keyfile) or (None, zeros, False) if unencrypted."""
    if keyfile is not None and password is not None and password != "":
        raise ValueError("Specify either --password or --keyfile, not both")
    if keyfile is not None:
        return load_keyfile(keyfile), bytes(_SALT_LEN), True
    if password is not None and password != "":
        salt = os.urandom(_SALT_LEN)
        return derive_key_from_password(password, salt), salt, False
    return None, bytes(_SALT_LEN), False


def pack_envelope(
    payload: bytes,
    *,
    filename: str,
    is_text: bool = False,
    password: str | None = None,
    keyfile: str | Path | None = None,
) -> tuple[bytes, dict[str, Any]]:
    """Compress (if beneficial), optionally AES-256-GCM encrypt, and pack into a VSTE envelope."""
    safe_name = sanitize_output_filename(filename, default="message.txt" if is_text else "payload.bin")
    name_bytes = safe_name.encode("utf-8")
    if len(name_bytes) > 65535:
        raise ValueError(f"Filename too long ({len(name_bytes)} bytes > 65535)")

    orig_size = len(payload)
    orig_sha256 = hashlib.sha256(payload).digest()

    stored_payload, comp_flag, comp_name = _compress_best(payload)
    flags = comp_flag
    if is_text:
        flags |= FLAG_TEXT

    inner_header = INNER_HEADER_STRUCT.pack(orig_size, len(name_bytes), orig_sha256)
    inner_plaintext = inner_header + name_bytes + stored_payload

    key, salt, used_keyfile = _resolve_encrypt_params(password, keyfile)
    if key is not None:
        flags |= FLAG_ENCRYPTED_GCM
        if used_keyfile:
            flags |= FLAG_KEYFILE
        nonce = os.urandom(_NONCE_LEN)
        # AES-GCM adds a 16-byte authentication tag
        ct_len = len(inner_plaintext) + 16
        outer_header = OUTER_HEADER_STRUCT.pack(
            ENVELOPE_MAGIC, ENVELOPE_VERSION, flags, salt, nonce, ct_len
        )
        body = AESGCM(key).encrypt(nonce, inner_plaintext, outer_header)
    else:
        nonce = bytes(_NONCE_LEN)
        outer_header = OUTER_HEADER_STRUCT.pack(
            ENVELOPE_MAGIC, ENVELOPE_VERSION, flags, salt, nonce, len(inner_plaintext)
        )
        body = inner_plaintext

    blob = outer_header + body
    meta = {
        "filename": safe_name,
        "original_size": orig_size,
        "stored_size": len(stored_payload),
        "envelope_size": len(blob),
        "compression": comp_name,
        "compression_ratio": round(len(stored_payload) / orig_size, 4) if orig_size else 1.0,
        "encrypted": key is not None,
        "used_keyfile": used_keyfile,
        "is_text": is_text,
        "sha256_hex": orig_sha256.hex(),
    }
    return blob, meta


def is_envelope_encrypted(blob: bytes) -> bool:
    """Peek outer envelope header to check if AES-256-GCM encryption is enabled."""
    if len(blob) < OUTER_HEADER_SIZE:
        return False
    magic, version, flags, _salt, _nonce, _body_len = OUTER_HEADER_STRUCT.unpack_from(blob, 0)
    return magic == ENVELOPE_MAGIC and version == ENVELOPE_VERSION and bool(flags & FLAG_ENCRYPTED_GCM)


def unpack_envelope(
    blob: bytes,
    *,
    password: str | None = None,
    keyfile: str | Path | None = None,
) -> EnvelopeData:
    """Verify, decrypt (if encrypted), decompress, and validate a VSTE envelope."""
    if len(blob) < OUTER_HEADER_SIZE:
        raise EnvelopeError(
            f"Envelope too short: got {len(blob)} bytes, need at least {OUTER_HEADER_SIZE}"
        )
    outer_header = blob[:OUTER_HEADER_SIZE]
    magic, version, flags, salt, nonce, body_len = OUTER_HEADER_STRUCT.unpack(outer_header)
    if magic != ENVELOPE_MAGIC:
        raise EnvelopeError(f"Invalid stego envelope magic: {magic!r}")
    if version != ENVELOPE_VERSION:
        raise EnvelopeError(f"Unsupported stego envelope version: {version}")
    if OUTER_HEADER_SIZE + body_len > len(blob):
        raise EnvelopeError(
            f"Truncated stego envelope: expected {OUTER_HEADER_SIZE + body_len} bytes, got {len(blob)}"
        )

    body = blob[OUTER_HEADER_SIZE : OUTER_HEADER_SIZE + body_len]
    is_encrypted = bool(flags & FLAG_ENCRYPTED_GCM)
    used_keyfile = bool(flags & FLAG_KEYFILE)
    is_text = bool(flags & FLAG_TEXT)

    if is_encrypted:
        if used_keyfile:
            if keyfile is None:
                raise EnvelopeAuthError(
                    "This hidden payload is encrypted with a keyfile. Provide --keyfile <path> to unlock it."
                )
            key = load_keyfile(keyfile)
        else:
            if password is None or password == "":
                raise EnvelopeAuthError(
                    "This hidden payload is encrypted with a passphrase. Provide --password or --password-prompt to unlock it."
                )
            key = derive_key_from_password(password, salt)
        try:
            inner = AESGCM(key).decrypt(nonce, body, outer_header)
        except InvalidTag as exc:
            raise EnvelopeAuthError(
                "Authentication failed: wrong passphrase/keyfile or the embedded data was modified/corrupted."
            ) from exc
    else:
        inner = body

    if len(inner) < INNER_HEADER_SIZE:
        raise EnvelopeError(f"Inner envelope header truncated ({len(inner)} bytes)")
    orig_size, name_len, expected_sha = INNER_HEADER_STRUCT.unpack_from(inner, 0)
    if INNER_HEADER_SIZE + name_len > len(inner):
        raise EnvelopeError("Inner envelope truncated inside filename")

    raw_name = inner[INNER_HEADER_SIZE : INNER_HEADER_SIZE + name_len].decode("utf-8", errors="replace")
    safe_name = sanitize_output_filename(raw_name, default="message.txt" if is_text else "extracted.bin")
    stored_payload = inner[INNER_HEADER_SIZE + name_len :]

    comp_bits = flags & (FLAG_COMPRESSED_ZLIB | FLAG_COMPRESSED_LZMA)
    if comp_bits == FLAG_COMPRESSED_ZLIB:
        compression = "zlib"
        try:
            payload = zlib.decompress(stored_payload)
        except zlib.error as exc:
            raise EnvelopeError(f"zlib decompression failed: {exc}") from exc
    elif comp_bits == FLAG_COMPRESSED_LZMA:
        compression = "lzma"
        try:
            payload = lzma.decompress(stored_payload)
        except lzma.LZMAError as exc:
            raise EnvelopeError(f"lzma decompression failed: {exc}") from exc
    elif comp_bits == 0:
        compression = "none"
        payload = stored_payload
    else:
        raise EnvelopeError(f"Invalid compression flags: {comp_bits:#x}")

    if len(payload) != orig_size:
        raise EnvelopeError(
            f"Decompressed size mismatch: expected {orig_size} bytes, got {len(payload)}"
        )

    actual_sha = hashlib.sha256(payload).digest()
    if actual_sha != expected_sha:
        raise EnvelopeError("SHA-256 verification failed after extracting payload")

    return EnvelopeData(
        filename=safe_name,
        orig_size=orig_size,
        stored_size=len(stored_payload),
        sha256=actual_sha,
        payload=payload,
        is_encrypted=is_encrypted,
        compression=compression,
        is_text=is_text,
        flags=flags,
        used_keyfile=used_keyfile,
    )

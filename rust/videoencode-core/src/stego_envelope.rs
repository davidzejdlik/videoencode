use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use base64::Engine;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rand::rngs::OsRng;
use rand::RngCore;
use scrypt::{scrypt, Params as ScryptParams};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use xz2::read::XzDecoder;
use xz2::stream::Stream as XzStream;
use xz2::write::XzEncoder;
use zeroize::Zeroizing;

use crate::error::{CoreError, Result};

pub const ENVELOPE_MAGIC: &[u8; 4] = b"VSTE";
pub const ENVELOPE_VERSION: u8 = 1;

pub const FLAG_COMPRESSED_ZLIB: u8 = 1 << 0;
pub const FLAG_COMPRESSED_LZMA: u8 = 1 << 1;
pub const FLAG_ENCRYPTED_GCM: u8 = 1 << 2;
pub const FLAG_TEXT: u8 = 1 << 3;
pub const FLAG_KEYFILE: u8 = 1 << 4;

pub const OUTER_HEADER_SIZE: usize = 38;
pub const INNER_HEADER_SIZE: usize = 42;

const SCRYPT_LOG_N: u8 = 15; // N = 32768
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const LZMA_THRESHOLD: usize = 512;

#[derive(Debug, Clone)]
pub struct EnvelopeData {
    pub filename: String,
    pub orig_size: u64,
    pub stored_size: u64,
    pub sha256: [u8; 32],
    pub payload: Vec<u8>,
    pub is_encrypted: bool,
    pub compression: String,
    pub is_text: bool,
    pub flags: u8,
    pub used_keyfile: bool,
}

impl EnvelopeData {
    pub fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }

    pub fn compression_ratio(&self) -> f64 {
        if self.orig_size == 0 {
            1.0
        } else {
            self.stored_size as f64 / self.orig_size as f64
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnvelopeMeta {
    pub filename: String,
    pub original_size: u64,
    pub stored_size: u64,
    pub envelope_size: u64,
    pub compression: String,
    pub compression_ratio: f64,
    pub encrypted: bool,
    pub used_keyfile: bool,
    pub is_text: bool,
    pub sha256_hex: String,
}

pub fn compress_best(raw: &[u8]) -> (Vec<u8>, u8, &'static str) {
    let raw_len = raw.len();
    let mut best_data = raw.to_vec();
    let mut best_flag = 0u8;
    let mut best_name = "none";

    if raw_len > 0 {
        let mut z_len: Option<usize> = None;
        let z_level = if raw_len >= 1_048_576 { 6 } else { 9 };
        let mut z_enc = ZlibEncoder::new(Vec::new(), Compression::new(z_level));
        if z_enc.write_all(raw).is_ok() {
            if let Ok(z_data) = z_enc.finish() {
                z_len = Some(z_data.len());
                if z_data.len() < best_data.len() {
                    best_data = z_data;
                    best_flag = FLAG_COMPRESSED_ZLIB;
                    best_name = "zlib";
                }
            }
        }

        let skip_lzma = z_len.is_some_and(|zl| raw_len >= 4096 && zl >= (raw_len * 995) / 1000);
        if !skip_lzma && raw_len >= LZMA_THRESHOLD {
            let mut xz_enc = XzEncoder::new(Vec::new(), 6);
            if xz_enc.write_all(raw).is_ok() {
                if let Ok(l_data) = xz_enc.finish() {
                    if l_data.len() < best_data.len() {
                        best_data = l_data;
                        best_flag = FLAG_COMPRESSED_LZMA;
                        best_name = "lzma";
                    }
                }
            }
        }
    }

    (best_data, best_flag, best_name)
}

pub fn load_keyfile(path: &Path) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    if !path.is_file() {
        return Err(CoreError::NotFound(path.to_path_buf()));
    }
    let raw = fs::read(path)?;
    if raw.len() == KEY_LEN {
        let mut out = Zeroizing::new([0u8; KEY_LEN]);
        out.copy_from_slice(&raw);
        return Ok(out);
    }

    let ascii_only: String = raw
        .iter()
        .copied()
        .filter(|b| b.is_ascii())
        .map(|b| b as char)
        .collect();
    let text = ascii_only.trim();

    let pad_len = (4 - (text.len() % 4)) % 4;
    let mut padded = String::with_capacity(text.len() + pad_len);
    padded.push_str(text);
    for _ in 0..pad_len {
        padded.push('=');
    }

    if let Ok(decoded) = URL_SAFE.decode(padded.as_bytes()) {
        if decoded.len() == KEY_LEN {
            let mut out = Zeroizing::new([0u8; KEY_LEN]);
            out.copy_from_slice(&decoded);
            return Ok(out);
        }
    }
    if let Ok(decoded) = STANDARD.decode(padded.as_bytes()) {
        if decoded.len() == KEY_LEN {
            let mut out = Zeroizing::new([0u8; KEY_LEN]);
            out.copy_from_slice(&decoded);
            return Ok(out);
        }
    }
    if let Ok(decoded) = hex::decode(text) {
        if decoded.len() == KEY_LEN {
            let mut out = Zeroizing::new([0u8; KEY_LEN]);
            out.copy_from_slice(&decoded);
            return Ok(out);
        }
    }

    Err(CoreError::InvalidInput(format!(
        "Invalid keyfile {}: expected 32 raw bytes, 64 hex chars, or base64url-encoded 32-byte key",
        path.display()
    )))
}

pub fn generate_keyfile(path: &Path, force: bool) -> Result<PathBuf> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    if path.exists() && !force {
        return Err(CoreError::OverwriteRefused(path.to_path_buf()));
    }

    let mut raw_key = Zeroizing::new([0u8; KEY_LEN]);
    OsRng.fill_bytes(&mut *raw_key);
    let mut encoded = Zeroizing::new(URL_SAFE.encode(*raw_key));
    encoded.push('\n');

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    }

    tmp.write_all(encoded.as_bytes())?;
    tmp.as_file().flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| CoreError::Io(e.error))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }

    Ok(path.to_path_buf())
}

pub fn derive_key_from_password(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    if salt.len() != SALT_LEN {
        return Err(CoreError::InvalidInput(format!(
            "Salt must be {SALT_LEN} bytes, got {}",
            salt.len()
        )));
    }
    let params = ScryptParams::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|e| CoreError::InvalidInput(format!("Invalid scrypt params: {e}")))?;
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    scrypt(password.as_bytes(), salt, &params, &mut *out)
        .map_err(|e| CoreError::InvalidInput(format!("scrypt key derivation failed: {e}")))?;
    Ok(out)
}

pub fn derive_channel_seed(password: Option<&str>, keyfile: Option<&Path>) -> Result<[u8; 32]> {
    if let Some(kf) = keyfile {
        let key = load_keyfile(kf)?;
        let mut h = Sha256::new();
        h.update(b"VENC-QIM-SEED-v1:kf:");
        h.update(*key);
        return Ok(h.finalize().into());
    }
    if let Some(pw) = password {
        if !pw.is_empty() {
            let mut h = Sha256::new();
            h.update(b"VENC-QIM-SEED-v1:pw:");
            h.update(pw.as_bytes());
            return Ok(h.finalize().into());
        }
    }
    let h = Sha256::digest(b"VENC-QIM-PUBLIC-v1");
    Ok(h.into())
}

pub fn sanitize_output_filename(name: &str, default: &str) -> String {
    if name.is_empty() {
        return default.to_string();
    }
    let normalized = name.replace('\\', "/");
    let last = normalized.rsplit('/').next().unwrap_or("");
    let no_ctrl: String = last
        .chars()
        .filter(|&c| {
            let code = c as u32;
            code > 0x1f && code != 0x7f
        })
        .collect();
    let trimmed = no_ctrl.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return default.to_string();
    }
    let cleaned = trimmed.trim_start_matches('.');
    if cleaned.is_empty() {
        return default.to_string();
    }

    if cleaned.len() > 200 {
        if let Some((stem, ext)) = cleaned.rsplit_once('.') {
            if ext.len() <= 20 && !stem.is_empty() {
                let max_stem = 200 - 1 - ext.len();
                let mut end = max_stem.min(stem.len());
                while end > 0 && !stem.is_char_boundary(end) {
                    end -= 1;
                }
                let stem_trim = &stem[..end];
                return if stem_trim.is_empty() {
                    default.to_string()
                } else {
                    format!("{stem_trim}.{ext}")
                };
            }
        }
        let mut end = 200.min(cleaned.len());
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            return default.to_string();
        }
        return cleaned[..end].to_string();
    }

    cleaned.to_string()
}

pub fn atomic_write_bytes(dest: &Path, data: &[u8], force: bool) -> Result<PathBuf> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    if dest.exists() && !force {
        return Err(CoreError::OverwriteRefused(dest.to_path_buf()));
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| CoreError::Io(e.error))?;
    Ok(dest.to_path_buf())
}

type EncryptParams = (Option<Zeroizing<[u8; KEY_LEN]>>, [u8; SALT_LEN], bool);

fn resolve_encrypt_params(password: Option<&str>, keyfile: Option<&Path>) -> Result<EncryptParams> {
    let has_pw = password.is_some_and(|p| !p.is_empty());
    if keyfile.is_some() && has_pw {
        return Err(CoreError::InvalidInput(
            "Specify either --password or --keyfile, not both".to_string(),
        ));
    }
    if let Some(kf) = keyfile {
        let key = load_keyfile(kf)?;
        return Ok((Some(key), [0u8; SALT_LEN], true));
    }
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        let mut salt = [0u8; SALT_LEN];
        OsRng.fill_bytes(&mut salt);
        let key = derive_key_from_password(pw, &salt)?;
        return Ok((Some(key), salt, false));
    }
    Ok((None, [0u8; SALT_LEN], false))
}

pub fn pack_envelope(
    payload: &[u8],
    filename: &str,
    is_text: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
) -> Result<(Vec<u8>, EnvelopeMeta)> {
    let safe_name = sanitize_output_filename(
        filename,
        if is_text {
            "message.txt"
        } else {
            "payload.bin"
        },
    );
    let name_bytes = safe_name.as_bytes();
    if name_bytes.len() > usize::from(u16::MAX) {
        return Err(CoreError::InvalidInput(format!(
            "Filename too long ({} bytes > 65535)",
            name_bytes.len()
        )));
    }

    let orig_size = payload.len() as u64;
    let orig_sha256: [u8; 32] = Sha256::digest(payload).into();

    let (stored_payload, comp_flag, comp_name) = compress_best(payload);
    let mut flags = comp_flag;
    if is_text {
        flags |= FLAG_TEXT;
    }

    let mut inner_plaintext =
        Vec::with_capacity(INNER_HEADER_SIZE + name_bytes.len() + stored_payload.len());
    inner_plaintext.extend_from_slice(&orig_size.to_le_bytes());
    inner_plaintext.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    inner_plaintext.extend_from_slice(&orig_sha256);
    inner_plaintext.extend_from_slice(name_bytes);
    inner_plaintext.extend_from_slice(&stored_payload);

    let (key_opt, salt, used_keyfile) = resolve_encrypt_params(password, keyfile)?;
    let encrypted = key_opt.is_some();

    let (outer_header, body) = if let Some(key) = key_opt {
        flags |= FLAG_ENCRYPTED_GCM;
        if used_keyfile {
            flags |= FLAG_KEYFILE;
        }
        let mut nonce_bytes = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce_bytes);
        let ct_len = inner_plaintext.len() + 16;
        let ct_len_u32 = u32::try_from(ct_len).map_err(|_| {
            CoreError::InvalidInput("Envelope payload exceeds 4 GiB limit".to_string())
        })?;
        let outer_header = build_outer_header(flags, &salt, &nonce_bytes, ct_len_u32);
        let cipher = Aes256Gcm::new_from_slice(&*key)
            .map_err(|e| CoreError::InvalidInput(format!("Invalid AES-256-GCM key: {e}")))?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let body = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &inner_plaintext,
                    aad: &outer_header,
                },
            )
            .map_err(|e| CoreError::InvalidInput(format!("AES-256-GCM encrypt failed: {e}")))?;
        (outer_header, body)
    } else {
        let nonce_bytes = [0u8; NONCE_LEN];
        let body_len_u32 = u32::try_from(inner_plaintext.len()).map_err(|_| {
            CoreError::InvalidInput("Envelope payload exceeds 4 GiB limit".to_string())
        })?;
        let outer_header = build_outer_header(flags, &salt, &nonce_bytes, body_len_u32);
        (outer_header, inner_plaintext)
    };

    let mut blob = Vec::with_capacity(OUTER_HEADER_SIZE + body.len());
    blob.extend_from_slice(&outer_header);
    blob.extend_from_slice(&body);

    let stored_size = stored_payload.len() as u64;
    let ratio = if orig_size > 0 {
        ((stored_size as f64 / orig_size as f64) * 10000.0).round() / 10000.0
    } else {
        1.0
    };

    let meta = EnvelopeMeta {
        filename: safe_name,
        original_size: orig_size,
        stored_size,
        envelope_size: blob.len() as u64,
        compression: comp_name.to_string(),
        compression_ratio: ratio,
        encrypted,
        used_keyfile,
        is_text,
        sha256_hex: hex::encode(orig_sha256),
    };

    Ok((blob, meta))
}

fn build_outer_header(
    flags: u8,
    salt: &[u8; SALT_LEN],
    nonce: &[u8; NONCE_LEN],
    body_len: u32,
) -> [u8; OUTER_HEADER_SIZE] {
    let mut hdr = [0u8; OUTER_HEADER_SIZE];
    hdr[0..4].copy_from_slice(ENVELOPE_MAGIC);
    hdr[4] = ENVELOPE_VERSION;
    hdr[5] = flags;
    hdr[6..22].copy_from_slice(salt);
    hdr[22..34].copy_from_slice(nonce);
    hdr[34..38].copy_from_slice(&body_len.to_le_bytes());
    hdr
}

pub fn is_envelope_encrypted(blob: &[u8]) -> bool {
    if blob.len() < OUTER_HEADER_SIZE {
        return false;
    }
    &blob[0..4] == ENVELOPE_MAGIC
        && blob[4] == ENVELOPE_VERSION
        && (blob[5] & FLAG_ENCRYPTED_GCM) != 0
}

pub fn unpack_envelope(
    blob: &[u8],
    password: Option<&str>,
    keyfile: Option<&Path>,
) -> Result<EnvelopeData> {
    if blob.len() < OUTER_HEADER_SIZE {
        return Err(CoreError::Format(format!(
            "Envelope too short: got {} bytes, need at least {OUTER_HEADER_SIZE}",
            blob.len()
        )));
    }
    let outer_header = &blob[..OUTER_HEADER_SIZE];
    if &outer_header[0..4] != ENVELOPE_MAGIC {
        return Err(CoreError::Format(format!(
            "Invalid stego envelope magic: {:?}",
            &outer_header[0..4]
        )));
    }
    let version = outer_header[4];
    if version != ENVELOPE_VERSION {
        return Err(CoreError::Format(format!(
            "Unsupported stego envelope version: {version}"
        )));
    }
    let flags = outer_header[5];
    let salt = &outer_header[6..22];
    let nonce_bytes = &outer_header[22..34];
    let body_len = u32::from_le_bytes(outer_header[34..38].try_into().unwrap()) as usize;

    if OUTER_HEADER_SIZE + body_len > blob.len() {
        return Err(CoreError::Format(format!(
            "Truncated stego envelope: expected {} bytes, got {}",
            OUTER_HEADER_SIZE + body_len,
            blob.len()
        )));
    }

    let body = &blob[OUTER_HEADER_SIZE..OUTER_HEADER_SIZE + body_len];
    let is_encrypted = (flags & FLAG_ENCRYPTED_GCM) != 0;
    let used_keyfile = (flags & FLAG_KEYFILE) != 0;
    let is_text = (flags & FLAG_TEXT) != 0;

    let inner: Vec<u8> = if is_encrypted {
        let key = if used_keyfile {
            let kf = keyfile.ok_or_else(|| {
                CoreError::AuthError(
                    "This hidden payload is encrypted with a keyfile. Provide --keyfile <path> to unlock it."
                        .to_string(),
                )
            })?;
            load_keyfile(kf)?
        } else {
            let pw = password.filter(|p| !p.is_empty()).ok_or_else(|| {
                CoreError::AuthError(
                    "This hidden payload is encrypted with a passphrase. Provide --password or --password-prompt to unlock it."
                        .to_string(),
                )
            })?;
            derive_key_from_password(pw, salt)?
        };

        let cipher = Aes256Gcm::new_from_slice(&*key)
            .map_err(|e| CoreError::AuthError(format!("Invalid AES-256-GCM key: {e}")))?;
        let nonce = Nonce::from_slice(nonce_bytes);
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: body,
                    aad: outer_header,
                },
            )
            .map_err(|_| {
                CoreError::AuthError(
                    "Authentication failed: wrong passphrase/keyfile or the embedded data was modified/corrupted."
                        .to_string(),
                )
            })?
    } else {
        body.to_vec()
    };

    if inner.len() < INNER_HEADER_SIZE {
        return Err(CoreError::Format(format!(
            "Inner envelope header truncated ({} bytes)",
            inner.len()
        )));
    }

    let orig_size = u64::from_le_bytes(inner[0..8].try_into().unwrap());
    let name_len = u16::from_le_bytes(inner[8..10].try_into().unwrap()) as usize;
    let mut expected_sha = [0u8; 32];
    expected_sha.copy_from_slice(&inner[10..42]);

    if INNER_HEADER_SIZE + name_len > inner.len() {
        return Err(CoreError::Format(
            "Inner envelope truncated inside filename".to_string(),
        ));
    }
    let raw_name = String::from_utf8_lossy(&inner[INNER_HEADER_SIZE..INNER_HEADER_SIZE + name_len]);
    let safe_name = sanitize_output_filename(
        &raw_name,
        if is_text {
            "message.txt"
        } else {
            "extracted.bin"
        },
    );
    let stored_payload = &inner[INNER_HEADER_SIZE + name_len..];

    let comp_bits = flags & (FLAG_COMPRESSED_ZLIB | FLAG_COMPRESSED_LZMA);
    let (compression, payload) = if comp_bits == FLAG_COMPRESSED_ZLIB {
        let mut dec = ZlibDecoder::new(stored_payload);
        let mut out = Vec::new();
        dec.read_to_end(&mut out)
            .map_err(|e| CoreError::Format(format!("zlib decompression failed: {e}")))?;
        ("zlib".to_string(), out)
    } else if comp_bits == FLAG_COMPRESSED_LZMA {
        let stream = XzStream::new_auto_decoder(u64::MAX, 0)
            .map_err(|e| CoreError::Format(format!("lzma decoder init failed: {e}")))?;
        let mut dec = XzDecoder::new_stream(stored_payload, stream);
        let mut out = Vec::new();
        dec.read_to_end(&mut out)
            .map_err(|e| CoreError::Format(format!("lzma decompression failed: {e}")))?;
        ("lzma".to_string(), out)
    } else if comp_bits == 0 {
        ("none".to_string(), stored_payload.to_vec())
    } else {
        return Err(CoreError::Format(format!(
            "Invalid compression flags: {comp_bits:#x}"
        )));
    };

    if payload.len() as u64 != orig_size {
        return Err(CoreError::Format(format!(
            "Decompressed size mismatch: expected {orig_size} bytes, got {}",
            payload.len()
        )));
    }

    let actual_sha: [u8; 32] = Sha256::digest(&payload).into();
    if actual_sha != expected_sha {
        return Err(CoreError::Format(
            "SHA-256 verification failed after extracting payload".to_string(),
        ));
    }

    Ok(EnvelopeData {
        filename: safe_name,
        orig_size,
        stored_size: stored_payload.len() as u64,
        sha256: actual_sha,
        payload,
        is_encrypted,
        compression,
        is_text,
        flags,
        used_keyfile,
    })
}

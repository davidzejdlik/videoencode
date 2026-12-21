use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::progress::{check_cancel, CancelToken};

pub const MAGIC: &[u8; 8] = b"VENC0001";
pub const VERSION: u16 = 1;
pub const FIXED_HEADER_SIZE: usize = 70;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadHeader {
    pub version: u16,
    pub flags: u16,
    pub file_size: u64,
    pub v_frame_bytes: u64,
    pub a_frame_bytes: u64,
    pub sha256: [u8; 32],
    pub filename: String,
    pub header_len: usize,
}

impl PayloadHeader {
    pub fn sha256_hex(&self) -> String {
        hex::encode(self.sha256)
    }
}

pub fn pack_header(
    file_size: u64,
    v_frame_bytes: u64,
    a_frame_bytes: u64,
    sha256: &[u8; 32],
    filename: &str,
    flags: u16,
) -> Result<Vec<u8>> {
    if v_frame_bytes == 0 {
        return Err(CoreError::InvalidInput(format!(
            "Invalid frame sizes: v_frame_bytes={v_frame_bytes}, a_frame_bytes={a_frame_bytes}"
        )));
    }

    let basename = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let name_bytes = basename.as_bytes();
    if name_bytes.len() > usize::from(u16::MAX) {
        return Err(CoreError::InvalidInput(format!(
            "Encoded filename too long ({} bytes > 65535)",
            name_bytes.len()
        )));
    }
    let total_len = FIXED_HEADER_SIZE + name_bytes.len();
    if (total_len as u64) > v_frame_bytes {
        return Err(CoreError::InvalidInput(format!(
            "Header ({total_len} bytes) does not fit in a single video frame ({v_frame_bytes} bytes)"
        )));
    }

    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&v_frame_bytes.to_le_bytes());
    out.extend_from_slice(&a_frame_bytes.to_le_bytes());
    out.extend_from_slice(sha256);
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(name_bytes);
    Ok(out)
}

pub fn unpack_header(buf: &[u8]) -> Result<PayloadHeader> {
    if buf.len() < FIXED_HEADER_SIZE {
        return Err(CoreError::Format(format!(
            "Buffer too short for header: got {} bytes, need at least {FIXED_HEADER_SIZE}",
            buf.len()
        )));
    }

    let magic = &buf[0..8];
    if magic != MAGIC {
        return Err(CoreError::Format(format!(
            "Invalid header magic: {magic:?} (expected {MAGIC:?})"
        )));
    }

    let version = u16::from_le_bytes([buf[8], buf[9]]);
    if version != VERSION {
        return Err(CoreError::Format(format!(
            "Unsupported header version: {version} (expected {VERSION})"
        )));
    }

    let flags = u16::from_le_bytes([buf[10], buf[11]]);
    let file_size = u64::from_le_bytes(buf[12..20].try_into().unwrap());
    let v_frame_bytes = u64::from_le_bytes(buf[20..28].try_into().unwrap());
    let a_frame_bytes = u64::from_le_bytes(buf[28..36].try_into().unwrap());
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&buf[36..68]);
    let name_len = u16::from_le_bytes([buf[68], buf[69]]) as usize;

    let header_len = FIXED_HEADER_SIZE + name_len;
    if buf.len() < header_len {
        return Err(CoreError::Format(format!(
            "Buffer truncated in filename: got {} bytes, need {header_len}",
            buf.len()
        )));
    }
    if (header_len as u64) > v_frame_bytes {
        return Err(CoreError::Format(format!(
            "Corrupt header: header_len ({header_len}) > v_frame_bytes ({v_frame_bytes})"
        )));
    }

    let filename = std::str::from_utf8(&buf[FIXED_HEADER_SIZE..header_len])
        .map_err(|e| CoreError::Format(format!("Invalid UTF-8 filename in header: {e}")))?
        .to_string();

    Ok(PayloadHeader {
        version,
        flags,
        file_size,
        v_frame_bytes,
        a_frame_bytes,
        sha256,
        filename,
        header_len,
    })
}

pub fn compute_file_sha256(
    path: &Path,
    cancel: Option<&CancelToken>,
    mut progress_cb: Option<&mut dyn FnMut(u64, u64)>,
) -> Result<(u64, [u8; 32])> {
    let mut f = File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CoreError::NotFound(path.to_path_buf())
        } else {
            CoreError::Io(e)
        }
    })?;
    let total_size = f.metadata()?.len();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut total = 0u64;
    let mut last_emit = Instant::now();
    let mut first_emit = true;

    loop {
        check_cancel(cancel)?;
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
        if let Some(cb) = progress_cb.as_deref_mut() {
            if first_emit || last_emit.elapsed().as_millis() >= 100 || total >= total_size {
                cb(total, total_size);
                last_emit = Instant::now();
                first_emit = false;
            }
        }
    }

    if total == 0 {
        if let Some(cb) = progress_cb {
            cb(0, total_size);
        }
    }

    let digest: [u8; 32] = hasher.finalize().into();
    Ok((total, digest))
}

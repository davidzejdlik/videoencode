use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use crc32fast::Hasher as Crc32;
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::progress::{
    check_cancel, emit_progress, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    read_exact_or_eof, BasicProbeInfo, DecodeResult, HeaderInfo, InspectResult, StreamInfo,
};
use crate::rs_codec::{decode_soft_erasure_rs, encode_interleaved_rs};
use crate::stego_envelope::{atomic_write_bytes, sanitize_output_filename, unpack_envelope};
use crate::tools::{
    bt709_decode_color_args, build_hwaccel_decode_args, configure_hidden, require_tool,
};

pub(crate) const TV_MIN: i32 = 32;
pub(crate) const TV_MAX: i32 = 235;
pub(crate) const STD_HDR_SIZE: usize = 22;
pub(crate) const STD_CODEWORD_BITS: usize = 255 * 8; // 2040

pub(crate) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub(crate) fn from_seed(channel_seed: &[u8; 32], domain: &[u8], index: u32) -> Self {
        let mut h = Sha256::new();
        h.update(channel_seed);
        h.update(domain);
        h.update(index.to_le_bytes());
        let d = h.finalize();
        Self {
            state: u64::from_le_bytes(d[0..8].try_into().unwrap()),
        }
    }

    #[inline]
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }
}

#[inline]
pub(crate) fn splitmix_hash2(seed_key: u64, a: u64, b: u64) -> u64 {
    let mut z = seed_key
        .wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(b.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub(crate) fn splitmix_f64(seed_key: u64, a: u64, b: u64) -> f64 {
    let z = splitmix_hash2(seed_key, a, b);
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

/// 1-arg SplitMix64 float using the fixed domain constant (matches stego-stdm).
#[inline]
pub(crate) fn splitmix_f64_1(seed_key: u64, a: u64) -> f64 {
    splitmix_f64(seed_key, a, 0x517C_C1B7_2722_0A95)
}

/// 1-arg SplitMix64 float without the secondary mixer term (matches stego-jnd-wp).
#[inline]
pub(crate) fn splitmix_f64_single(seed_key: u64, a: u64) -> f64 {
    let mut z = seed_key.wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[inline]
pub(crate) fn quantize_dithered(x: f64, dither: f64, delta: f64, bit: u8) -> f64 {
    let shift = dither + if bit != 0 { delta * 0.5 } else { 0.0 };
    ((x - shift) / delta).round() * delta + shift
}

#[inline]
pub(crate) fn qim_soft_score(x: f64, dither: f64, delta: f64) -> f64 {
    let q0 = quantize_dithered(x, dither, delta, 0);
    let q1 = quantize_dithered(x, dither, delta, 1);
    (((x - q0).abs() - (x - q1).abs()) / (delta * 0.5)).clamp(-1.0, 1.0)
}

#[inline]
pub(crate) fn walsh_8_lr(c: usize) -> i32 {
    if c < 4 {
        1
    } else {
        -1
    }
}

#[inline]
pub(crate) fn walsh_8_diag(r: usize, c: usize) -> i32 {
    if (r < 4) == (c < 4) {
        1
    } else {
        -1
    }
}

/// Low-frequency 16x16 quadrant-Walsh basis sign (0: diag, 1: LR, 2: TB).
#[inline]
pub(crate) fn walsh_16_sign(r: usize, c: usize, mode: u8) -> i32 {
    match mode {
        0 => {
            if (r < 8) == (c < 8) {
                1
            } else {
                -1
            }
        }
        1 => {
            if c < 8 {
                1
            } else {
                -1
            }
        }
        _ => {
            if r < 8 {
                1
            } else {
                -1
            }
        }
    }
}

#[inline]
pub(crate) fn proj_walsh_16(y_plane: &[u8], base: usize, width: usize, mode: u8) -> f64 {
    let mut acc = 0i32;
    let mut ro = base;
    for r in 0..16 {
        let row = &y_plane[ro..ro + 16];
        for (c, &px) in row.iter().enumerate() {
            acc += i32::from(px) * walsh_16_sign(r, c, mode);
        }
        ro += width;
    }
    f64::from(acc) * (1.0 / 16.0)
}

/// Zero-DC balanced pixel-level error diffusion across the 128 (+1/16, -1/16) pairs.
pub(crate) fn apply_balanced_walsh_16(
    y_plane: &mut [u8],
    base: usize,
    width: usize,
    mode: u8,
    delta_proj: f64,
) {
    let pairs_signed = (delta_proj * 8.0).round() as i32;
    if pairs_signed == 0 {
        return;
    }
    let dir = if pairs_signed > 0 { 1i32 } else { -1i32 };
    let total_pairs = pairs_signed.unsigned_abs() as usize;
    let q = (total_pairs / 128) as i32;
    let rem = total_pairs % 128;

    for k in 0..128 {
        let steps = q + if k < rem { 1 } else { 0 };
        if steps == 0 {
            continue;
        }
        let idx = (k * 73) % 128;
        let r0 = idx / 16;
        let c0 = idx % 16;
        let (rp, cp, rn, cn) = match mode {
            0 => {
                if c0 < 8 {
                    (r0, c0, r0, c0 + 8)
                } else {
                    (r0 + 8, c0, r0 + 8, c0 - 8)
                }
            }
            1 => {
                let rr = idx / 8;
                let cc = idx % 8;
                (rr, cc, rr, cc + 8)
            }
            _ => (r0, c0, r0 + 8, c0),
        };
        let p_off = base + rp * width + cp;
        let n_off = base + rn * width + cn;
        let dp = dir * steps;
        y_plane[p_off] = (i32::from(y_plane[p_off]) + dp).clamp(TV_MIN, TV_MAX) as u8;
        y_plane[n_off] = (i32::from(y_plane[n_off]) - dp).clamp(TV_MIN, TV_MAX) as u8;
    }
}

#[inline]
pub(crate) fn block_coarse_stats_16(y_plane: &[u8], base: usize, width: usize) -> (u8, f64, f64) {
    let mut min_y = 255u8;
    let mut sum_y = 0u32;
    let mut cells = [0u32; 16];
    let mut ro = base;
    for r in 0..16 {
        let cr = (r / 4) * 4;
        let row = &y_plane[ro..ro + 16];
        for c in 0..16 {
            let px = row[c];
            if px < min_y {
                min_y = px;
            }
            sum_y += u32::from(px);
            cells[cr + c / 4] += u32::from(px);
        }
        ro += width;
    }
    let grid: [f64; 16] = std::array::from_fn(|i| f64::from(cells[i]) * (1.0 / 16.0));
    let mut grad = 0.0f64;
    for r in 0..4 {
        for c in 0..4 {
            let v = grid[r * 4 + c];
            if c > 0 {
                grad += (v - grid[r * 4 + c - 1]).abs();
            }
            if r > 0 {
                grad += (v - grid[(r - 1) * 4 + c]).abs();
            }
        }
    }
    (min_y, f64::from(sum_y) * (1.0 / 256.0), grad * (1.0 / 12.0))
}

#[inline]
pub(crate) fn block_stats_8x8(y_plane: &[u8], base: usize, width: usize) -> (u8, f64, f64) {
    let mut min_y = 255u8;
    let mut sum_y = 0u32;
    let mut grad_sum = 0u32;
    let mut ro = base;
    for r in 0..8 {
        let row = &y_plane[ro..ro + 8];
        for c in 0..8 {
            let px = row[c];
            if px < min_y {
                min_y = px;
            }
            sum_y += u32::from(px);
            if c > 0 {
                grad_sum += (i32::from(px) - i32::from(row[c - 1])).unsigned_abs();
            }
            if r > 0 {
                grad_sum += (i32::from(px) - i32::from(y_plane[ro - width + c])).unsigned_abs();
            }
        }
        ro += width;
    }
    (
        min_y,
        f64::from(sum_y) * (1.0 / 64.0),
        f64::from(grad_sum) * (1.0 / 56.0),
    )
}

pub(crate) struct DecodedPacket {
    pub(crate) pkt_idx: u32,
    pub(crate) total_pkts: u32,
    pub(crate) payload: Vec<u8>,
    pub(crate) rs_corrected: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct PacketSpec {
    pub(crate) magic: &'static [u8; 4],
    pub(crate) version: u8,
    pub(crate) profile_id: u8,
    pub(crate) rs_nsym: usize,
    pub(crate) rs_data_bytes: usize,
    pub(crate) payload_cap: usize,
    pub(crate) num_codewords: usize,
}

pub(crate) fn encode_rs_packet(
    payload: &[u8],
    pkt_idx: u32,
    total_pkts: u32,
    spec: &PacketSpec,
) -> Result<Vec<u8>> {
    if payload.len() > spec.payload_cap {
        return Err(CoreError::InvalidInput(format!(
            "Packet payload too large: {} > {}",
            payload.len(),
            spec.payload_cap
        )));
    }
    let mut hasher = Crc32::new();
    hasher.update(payload);
    let crc = hasher.finalize();

    let mut rs_data = vec![0u8; spec.rs_data_bytes];
    rs_data[0..4].copy_from_slice(spec.magic);
    rs_data[4] = spec.version;
    rs_data[5] = spec.profile_id;
    rs_data[6] = spec.rs_nsym as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, spec.num_codewords, spec.rs_nsym)
}

pub(crate) fn parse_rs_packet(
    rs_data: &[u8],
    fixed: usize,
    spec: &PacketSpec,
) -> Option<DecodedPacket> {
    if rs_data.len() < STD_HDR_SIZE || &rs_data[0..4] != spec.magic {
        return None;
    }
    if rs_data[4] != spec.version
        || rs_data[5] != spec.profile_id
        || rs_data[6] as usize != spec.rs_nsym
    {
        return None;
    }
    let pkt_idx = u32::from_le_bytes(rs_data[8..12].try_into().ok()?);
    let total_pkts = u32::from_le_bytes(rs_data[12..16].try_into().ok()?);
    let plen = u16::from_le_bytes(rs_data[16..18].try_into().ok()?) as usize;
    let stored_crc = u32::from_le_bytes(rs_data[18..22].try_into().ok()?);
    if total_pkts == 0 || pkt_idx >= total_pkts || plen > spec.payload_cap {
        return None;
    }
    let payload = &rs_data[22..22 + plen];
    let mut h = Crc32::new();
    h.update(payload);
    if h.finalize() != stored_crc {
        return None;
    }
    Some(DecodedPacket {
        pkt_idx,
        total_pkts,
        payload: payload.to_vec(),
        rs_corrected: fixed,
    })
}

pub(crate) fn try_decode_rs_packet_soft(
    bit_scores: &[f64; STD_CODEWORD_BITS],
    bit_weights: &[f64; STD_CODEWORD_BITS],
    spec: &PacketSpec,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(bit_scores, bit_weights, spec.rs_nsym, |rs_data, fixed| {
        parse_rs_packet(rs_data, fixed, spec)
    })
}

pub(crate) fn scan_yuv420p_video(
    video_path: &Path,
    info: &BasicProbeInfo,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
    progress_msg: Option<&str>,
    mut on_frame: impl FnMut(&[u8]) -> bool,
) -> Result<()> {
    let ffmpeg = require_tool("ffmpeg")?;
    let y_size = (info.width as usize) * (info.height as usize);
    let frame_size = y_size + ((info.width as usize) / 2) * ((info.height as usize) / 2) * 2;
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(video_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);
    let mut guard = ChildGuard::new(cmd.spawn()?, cancel);
    let mut stdout = guard.child.stdout.take().expect("yuv420p dec stdout");
    let mut stderr = guard.child.stderr.take().expect("yuv420p dec stderr");
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });
    let mut buf = vec![0u8; frame_size];
    let mut last_emit = Instant::now();
    loop {
        check_cancel(cancel)?;
        if read_exact_or_eof(&mut stdout, &mut buf)? < frame_size {
            break;
        }
        if on_frame(&buf) {
            break;
        }
        if let Some(msg) = progress_msg {
            if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
                emit_progress(progress_cb, ProgressEvent::simple("decoding", 50.0, msg));
                last_emit = Instant::now();
            }
        }
    }
    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    Ok(())
}

pub(crate) fn stream_info_stego(info: &BasicProbeInfo, v_frame_bytes: u64) -> StreamInfo {
    StreamInfo {
        video_path: info.video_path.clone(),
        container: Some(info.container.clone()),
        file_size_bytes: info.file_size_bytes,
        duration_sec: info.duration_sec,
        width: info.width,
        height: info.height,
        fps: info.fps.max(1),
        pix_fmt: info.pix_fmt.clone(),
        vcodec: Some(info.vcodec.clone()),
        sample_rate: info.sample_rate,
        channels: info.channels,
        pcm_fmt: "s16le".to_string(),
        acodec: if info.acodec.is_empty() {
            None
        } else {
            Some(info.acodec.clone())
        },
        v_frame_bytes,
        a_frame_bytes: 0,
    }
}

pub(crate) fn build_inspect_result(
    stego_mode: &str,
    stream: StreamInfo,
    blob: &[u8],
    password: Option<&str>,
    keyfile: Option<&Path>,
) -> Result<InspectResult> {
    let env = unpack_envelope(blob, password, keyfile)?;
    Ok(InspectResult {
        header: HeaderInfo {
            version: 1,
            flags: u16::from(env.flags),
            file_size: env.orig_size,
            v_frame_bytes: stream.v_frame_bytes,
            a_frame_bytes: stream.a_frame_bytes,
            sha256_hex: env.sha256_hex(),
            filename: env.filename,
            header_len: 0,
        },
        stream,
        stego_mode: Some(stego_mode.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_decode_result(
    stego_mode: &str,
    video_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream: StreamInfo,
    blob: &[u8],
    frames_read: usize,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
    elapsed_sec: f64,
    progress_cb: Option<&ProgressCb>,
    done_msg: &str,
) -> Result<DecodeResult> {
    let env = unpack_envelope(blob, password, keyfile)?;
    let safe_name = sanitize_output_filename(
        &env.filename,
        if env.is_text {
            "message.txt"
        } else {
            "extracted.bin"
        },
    );
    let dest = match output_path {
        Some(p) if p.is_dir() => p.join(&safe_name),
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?.join(&safe_name),
    };
    atomic_write_bytes(&dest, &env.payload, force)?;
    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, done_msg),
    );
    let text_preview = if env.is_text {
        Some(String::from_utf8_lossy(&env.payload[..env.payload.len().min(512)]).into_owned())
    } else {
        None
    };
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read,
        elapsed_sec,
        filename: safe_name,
        stream,
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some(stego_mode.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

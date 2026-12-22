use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::thread;
use std::time::Instant;

use crc32fast::Hasher as Crc32;
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::presets::EncodeConfig;
use crate::progress::{
    check_cancel, emit_progress, round1, round3, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::protocol::{compute_file_sha256, pack_header, unpack_header, PayloadHeader};
use crate::raw_codec::{
    probe_basic_video, read_exact_or_eof, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::rs_codec::{decode_interleaved_rs, encode_interleaved_rs};
use crate::tools::{
    build_hwaccel_decode_args, build_video_encode_args, configure_hidden, require_tool,
};

pub const YT_FRAME_MAGIC: &[u8; 4] = b"VYTB";
pub const YT_FRAME_VERSION: u8 = 1;
pub const YT_FRAME_HDR_SIZE: usize = 22;

const LUMA_LOW: u8 = 16;
const LUMA_HIGH: u8 = 235;
const CENTER_SUM_THRESHOLD: u16 = 502;

pub const YT_KNOWN_PROFILES: &[(u32, u32, u32, u32)] = &[
    (1920, 1080, 8, 32),  // youtube
    (3840, 2160, 8, 32),  // youtube-4k
    (1920, 1080, 16, 64), // youtube-safe
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YTProfile {
    pub width: u32,
    pub height: u32,
    pub block_size: u32,
    pub rs_nsym: u32,
}

impl YTProfile {
    pub fn cols(&self) -> usize {
        (self.width / self.block_size) as usize
    }

    pub fn rows(&self) -> usize {
        (self.height / self.block_size) as usize
    }

    pub fn total_bytes(&self) -> usize {
        (self.cols() * self.rows()) / 8
    }

    pub fn num_codewords(&self) -> usize {
        self.total_bytes() / 255
    }

    pub fn data_per_cw(&self) -> usize {
        255 - self.rs_nsym as usize
    }

    pub fn rs_data_bytes(&self) -> usize {
        self.num_codewords() * self.data_per_cw()
    }

    pub fn payload_cap(&self) -> usize {
        self.rs_data_bytes().saturating_sub(YT_FRAME_HDR_SIZE)
    }

    pub fn rs_total_bytes(&self) -> usize {
        self.num_codewords() * 255
    }
}

#[derive(Debug, Clone)]
pub struct YTFramePacket {
    pub block_size: u8,
    pub rs_nsym: u8,
    pub flags: u8,
    pub frame_idx: u32,
    pub total_frames: u32,
    pub payload: Vec<u8>,
    pub rs_corrected_bytes: usize,
}

pub fn bytes_to_yuv420_frame(data: &[u8], profile: &YTProfile) -> Vec<u8> {
    let width = profile.width as usize;
    let height = profile.height as usize;
    let bs = profile.block_size as usize;
    let cols = profile.cols();
    let rows = profile.rows();

    let y_size = width * height;
    let uv_size = (width / 2) * (height / 2) * 2;
    let mut frame = Vec::with_capacity(y_size + uv_size);
    frame.resize(y_size, LUMA_LOW);
    frame.resize(y_size + uv_size, 128u8);

    let y_plane = &mut frame[..y_size];
    let mut row_buf = vec![LUMA_LOW; width];

    let mut bit_idx = 0usize;
    for r in 0..rows {
        for c in 0..cols {
            let byte_val = data.get(bit_idx >> 3).copied().unwrap_or(0);
            let bit = (byte_val >> (7 - (bit_idx & 7))) & 1;
            let luma = if bit != 0 { LUMA_HIGH } else { LUMA_LOW };
            let x_start = c * bs;
            row_buf[x_start..x_start + bs].fill(luma);
            bit_idx += 1;
        }
        let y_base = r * bs * width;
        for dy in 0..bs {
            let dst_off = y_base + dy * width;
            y_plane[dst_off..dst_off + width].copy_from_slice(&row_buf);
        }
    }

    frame
}

pub fn y_plane_to_bytes(y_plane: &[u8], profile: &YTProfile) -> Vec<u8> {
    let width = profile.width as usize;
    let bs = profile.block_size as usize;
    let cols = profile.cols();
    let rows = profile.rows();
    let total_bytes = profile.total_bytes();
    let max_bits = total_bytes * 8;

    let half = bs / 2;
    let x_off = half - 1;
    let y_off0 = half - 1;

    let mut out = vec![0u8; total_bytes];
    let mut bit_pos = 0usize;

    for r in 0..rows {
        let base0 = (r * bs + y_off0) * width;
        let base1 = base0 + width;
        for c in 0..cols {
            if bit_pos >= max_bits {
                return out;
            }
            let x = c * bs + x_off;
            let sum = u16::from(y_plane[base0 + x])
                + u16::from(y_plane[base0 + x + 1])
                + u16::from(y_plane[base1 + x])
                + u16::from(y_plane[base1 + x + 1]);
            if sum >= CENTER_SUM_THRESHOLD {
                out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
            }
            bit_pos += 1;
        }
    }

    out
}

pub fn encode_frame_packet(
    payload: &[u8],
    frame_idx: u32,
    total_frames: u32,
    profile: &YTProfile,
) -> Result<Vec<u8>> {
    if payload.len() > profile.payload_cap() {
        return Err(CoreError::InvalidInput(format!(
            "Frame payload ({} B) exceeds capacity ({} B)",
            payload.len(),
            profile.payload_cap()
        )));
    }
    let mut crc = Crc32::new();
    crc.update(payload);
    let crc_val = crc.finalize();

    let mut rs_data = vec![0u8; profile.rs_data_bytes()];
    rs_data[0..4].copy_from_slice(YT_FRAME_MAGIC);
    rs_data[4] = YT_FRAME_VERSION;
    rs_data[5] = profile.block_size as u8;
    rs_data[6] = profile.rs_nsym as u8;
    rs_data[7] = 0; // flags
    rs_data[8..12].copy_from_slice(&frame_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_frames.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc_val.to_le_bytes());
    rs_data[YT_FRAME_HDR_SIZE..YT_FRAME_HDR_SIZE + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, profile.num_codewords(), profile.rs_nsym as usize)
}

pub fn decode_frame_packet(raw_bytes: &[u8], profile: &YTProfile) -> Result<YTFramePacket> {
    let (rs_data, total_corrected) =
        decode_interleaved_rs(raw_bytes, profile.num_codewords(), profile.rs_nsym as usize)?;

    if rs_data.len() < YT_FRAME_HDR_SIZE {
        return Err(CoreError::Format(
            "YouTube RS frame data too short".to_string(),
        ));
    }
    if &rs_data[0..4] != YT_FRAME_MAGIC {
        return Err(CoreError::Format(format!(
            "Bad YouTube frame magic: {:?}",
            &rs_data[0..4]
        )));
    }
    let version = rs_data[4];
    if version != YT_FRAME_VERSION {
        return Err(CoreError::Format(format!(
            "Unsupported YouTube frame version: {version}"
        )));
    }
    let block_size = rs_data[5];
    let hdr_nsym = rs_data[6];
    let flags = rs_data[7];
    if u32::from(block_size) != profile.block_size || u32::from(hdr_nsym) != profile.rs_nsym {
        return Err(CoreError::Format(format!(
            "Frame profile mismatch: block={block_size}, nsym={hdr_nsym}"
        )));
    }
    let frame_idx = u32::from_le_bytes(rs_data[8..12].try_into().unwrap());
    let total_frames = u32::from_le_bytes(rs_data[12..16].try_into().unwrap());
    let payload_len = u16::from_le_bytes(rs_data[16..18].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(rs_data[18..22].try_into().unwrap());

    if total_frames == 0 || frame_idx >= total_frames {
        return Err(CoreError::Format(format!(
            "Invalid frame index {frame_idx}/{total_frames}"
        )));
    }
    if payload_len > profile.payload_cap() {
        return Err(CoreError::Format(format!(
            "Frame payload_len ({payload_len}) exceeds capacity ({})",
            profile.payload_cap()
        )));
    }

    let payload = rs_data[YT_FRAME_HDR_SIZE..YT_FRAME_HDR_SIZE + payload_len].to_vec();
    let mut crc = Crc32::new();
    crc.update(&payload);
    let actual_crc = crc.finalize();
    if actual_crc != expected_crc {
        return Err(CoreError::Format(format!(
            "Frame {frame_idx} CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )));
    }

    Ok(YTFramePacket {
        block_size,
        rs_nsym: hdr_nsym,
        flags,
        frame_idx,
        total_frames,
        payload,
        rs_corrected_bytes: total_corrected,
    })
}

pub fn encode_youtube_file(
    input_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    config.validate()?;
    if config.mode != "youtube" {
        return Err(CoreError::InvalidInput(format!(
            "Expected youtube mode config, got {:?}",
            config.mode
        )));
    }
    let ffmpeg = require_tool("ffmpeg")?;
    if !input_path.is_file() {
        return Err(CoreError::NotFound(input_path.to_path_buf()));
    }
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let profile = YTProfile {
        width: config.width,
        height: config.height,
        block_size: config.block_size,
        rs_nsym: config.rs_nsym,
    };

    let t0 = Instant::now();
    let mut on_hash = |done: u64, total: u64| {
        let pct = if total > 0 {
            10.0 * (done as f64 / total as f64)
        } else {
            10.0
        };
        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "hashing".to_string(),
                message: "Hashing input (SHA-256)...".to_string(),
                percent: Some(round1(pct)),
                frame: None,
                total_frames: None,
                bytes_done: Some(done),
                total_bytes: Some(total),
                elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                throughput_bytes_per_sec: None,
            },
        );
    };
    let (file_size, sha256_digest) = compute_file_sha256(
        input_path,
        cancel,
        if progress_cb.is_some() {
            Some(&mut on_hash)
        } else {
            None
        },
    )?;

    let payload_cap = profile.payload_cap();
    let header = pack_header(
        file_size,
        payload_cap as u64,
        0,
        &sha256_digest,
        &input_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "payload.bin".to_string()),
        0,
    )?;

    let total_stream_bytes = header.len() as u64 + file_size;
    let unique_frames = (total_stream_bytes.div_ceil(payload_cap as u64)).max(1) as usize;
    let total_output_frames = unique_frames.max(config.min_frames as usize);

    let yt_crf = if config.crf == 0 { 18 } else { config.crf };
    let vcodec_args = build_video_encode_args(&ffmpeg, &config.vcodec, yt_crf);
    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
    ])
    .arg(format!("{}x{}", config.width, config.height))
    .args(["-r", &config.fps.to_string()])
    .args([
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-i",
        "pipe:0",
        "-f",
        "lavfi",
        "-i",
    ])
    .arg(format!(
        "anullsrc=channel_layout=stereo:sample_rate={}",
        config.sample_rate
    ))
    .arg("-shortest")
    .args(&vcodec_args)
    .args([
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-c:a",
        &config.acodec,
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-y",
    ])
    .arg(output_path)
    .stdin(Stdio::piped())
    .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdin = guard.child.stdin.take().expect("youtube stdin");
    let mut stderr = guard.child.stderr.take().expect("youtube stderr");
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let mut frames_written = 0usize;
    let mut bytes_read = 0u64;
    let t_enc = Instant::now();
    let mut last_emit = Instant::now();
    let cache_repeats = unique_frames < config.min_frames as usize;
    let mut cached_frames: Vec<Vec<u8>> = if cache_repeats {
        Vec::with_capacity(unique_frames)
    } else {
        Vec::new()
    };

    let emit_encode = |force: bool, fw: usize, bd: u64, last_emit_ref: &mut Instant| {
        if progress_cb.is_none() {
            return;
        }
        if !force && last_emit_ref.elapsed().as_millis() < 100 {
            return;
        }
        *last_emit_ref = Instant::now();
        let elapsed = t0.elapsed().as_secs_f64();
        let enc_elapsed = t_enc.elapsed().as_secs_f64().max(1e-6);
        let pct = 10.0 + 85.0 * (fw as f64 / total_output_frames as f64).min(1.0);
        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "encoding".to_string(),
                message: format!("Encoding YouTube frame {fw}/{total_output_frames}"),
                percent: Some(round1(pct)),
                frame: Some(fw),
                total_frames: Some(total_output_frames),
                bytes_done: Some(bd),
                total_bytes: Some(file_size),
                elapsed_sec: Some(round3(elapsed)),
                throughput_bytes_per_sec: Some(round1(bd as f64 / enc_elapsed)),
            },
        );
    };

    let stream_res: Result<()> = (|| {
        let mut src = File::open(input_path)?;
        for idx in 0..unique_frames {
            check_cancel(cancel)?;
            let payload = if idx == 0 {
                let take = payload_cap.saturating_sub(header.len());
                let mut chunk = vec![0u8; take];
                let n = read_exact_or_eof(&mut src, &mut chunk)?;
                chunk.truncate(n);
                bytes_read += n as u64;
                let mut p = Vec::with_capacity(header.len() + n);
                p.extend_from_slice(&header);
                p.extend_from_slice(&chunk);
                p
            } else {
                let mut chunk = vec![0u8; payload_cap];
                let n = read_exact_or_eof(&mut src, &mut chunk)?;
                chunk.truncate(n);
                bytes_read += n as u64;
                chunk
            };

            let interleaved =
                encode_frame_packet(&payload, idx as u32, unique_frames as u32, &profile)?;
            let yuv_frame = bytes_to_yuv420_frame(&interleaved, &profile);
            stdin.write_all(&yuv_frame)?;
            if cache_repeats {
                cached_frames.push(yuv_frame);
            }
            frames_written += 1;
            emit_encode(
                idx == 0 || frames_written >= total_output_frames,
                frames_written,
                bytes_read,
                &mut last_emit,
            );
        }

        if cache_repeats && !cached_frames.is_empty() {
            while frames_written < total_output_frames {
                check_cancel(cancel)?;
                let repeat = &cached_frames[frames_written % cached_frames.len()];
                stdin.write_all(repeat)?;
                frames_written += 1;
                emit_encode(
                    frames_written >= total_output_frames,
                    frames_written,
                    bytes_read,
                    &mut last_emit,
                );
            }
        }
        stdin.flush()?;
        Ok(())
    })();

    if stream_res.is_ok() {
        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "finalizing".to_string(),
                message: "Finalizing MP4 container...".to_string(),
                percent: Some(98.0),
                frame: Some(frames_written),
                total_frames: Some(total_output_frames),
                bytes_done: Some(bytes_read),
                total_bytes: Some(file_size),
                elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                throughput_bytes_per_sec: None,
            },
        );
    } else {
        guard.terminate_and_wait();
    }

    drop(stdin);
    let status = guard.wait()?;
    let stderr_bytes = err_thread.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    check_cancel(cancel)?;
    stream_res?;
    if !status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "ffmpeg YouTube encode exited with code {}: {stderr_text}",
            status.code().unwrap_or(-1)
        )));
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = frames_written as f64 / f64::from(config.fps);
    let total_bps = (config.total_bytes_per_sec() * 8) as f64;

    Ok(EncodeResult {
        input_path: input_path.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: None,
        input_size: file_size,
        output_size,
        sha256_hex: hex::encode(sha256_digest),
        header_bytes: header.len(),
        frames: frames_written as u64,
        duration_sec,
        video_payload_bytes: file_size,
        audio_payload_bytes: 0,
        video_bps: total_bps,
        audio_bps: 0.0,
        total_bps,
        elapsed_sec: elapsed,
        config: config.clone(),
        stego_mode: None,
        encrypted: None,
        compression: None,
        stored_size: None,
        envelope_size: None,
        is_text: None,
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: None,
        embedded_frames: None,
        repeats: None,
        crf: None,
    })
}

fn candidate_groups(src_w: u32, src_h: u32) -> Vec<((u32, u32), Vec<YTProfile>)> {
    let mut groups: Vec<((u32, u32), Vec<YTProfile>)> = Vec::new();
    for &(w, h, bs, nsym) in YT_KNOWN_PROFILES {
        let prof = YTProfile {
            width: w,
            height: h,
            block_size: bs,
            rs_nsym: nsym,
        };
        if let Some((_, list)) = groups.iter_mut().find(|(dim, _)| *dim == (w, h)) {
            list.push(prof);
        } else {
            groups.push(((w, h), vec![prof]));
        }
    }

    groups.sort_by_key(|((w, h), _)| {
        let exact = if (*w, *h) == (src_w, src_h) {
            0u64
        } else {
            1u64
        };
        (exact, u64::from(*w) * u64::from(*h))
    });
    groups
}

fn open_y_reader<'a>(
    ffmpeg: &Path,
    video_path: &Path,
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
    cancel: Option<&'a CancelToken>,
) -> Result<(ChildGuard<'a>, ChildStdout, thread::JoinHandle<()>)> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(ffmpeg))
        .arg("-i")
        .arg(video_path)
        .args(["-map", "0:v:0", "-vf"]);
    if src_w != target_w || src_h != target_h {
        cmd.arg(format!(
            "extractplanes=y,scale={target_w}:{target_h}:flags=bilinear"
        ));
    } else {
        cmd.arg("extractplanes=y");
    }
    cmd.args(["-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let stdout = guard.child.stdout.take().expect("y reader stdout");
    let mut stderr = guard.child.stderr.take().expect("y reader stderr");
    let err_t = thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink);
    });
    Ok((guard, stdout, err_t))
}

type DetectedYouTubeStream<'a> = (
    YTProfile,
    YTFramePacket,
    BasicProbeInfo,
    ChildGuard<'a>,
    ChildStdout,
    thread::JoinHandle<()>,
    usize,
);

fn detect_and_open_youtube<'a>(
    video_path: &Path,
    max_probe_frames: usize,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&'a CancelToken>,
) -> Result<DetectedYouTubeStream<'a>> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let src_w = info.width;
    let src_h = info.height;

    for ((target_w, target_h), candidates) in candidate_groups(src_w, src_h) {
        check_cancel(cancel)?;
        let y_size = (target_w as usize) * (target_h as usize);
        let (mut guard, mut stdout, err_t) = open_y_reader(
            &ffmpeg, video_path, src_w, src_h, target_w, target_h, cancel,
        )?;
        let mut y_plane = vec![0u8; y_size];
        for frame_idx in 0..max_probe_frames {
            check_cancel(cancel)?;
            let n = read_exact_or_eof(&mut stdout, &mut y_plane)?;
            if n < y_size {
                break;
            }
            for profile in &candidates {
                let raw_bytes = y_plane_to_bytes(&y_plane, profile);
                if let Ok(packet) = decode_frame_packet(&raw_bytes, profile) {
                    return Ok((*profile, packet, info, guard, stdout, err_t, frame_idx));
                }
            }
        }
        drop(stdout);
        guard.terminate_and_wait();
        let _ = err_t.join();
    }

    Err(CoreError::Format(format!(
        "No valid VideoEncode YouTube frame detected in {} (probed {src_w}x{src_h}, checked {max_probe_frames} frames per profile)",
        video_path.display()
    )))
}

pub fn detect_youtube_profile(
    video_path: &Path,
    max_probe_frames: usize,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(YTProfile, YTFramePacket, BasicProbeInfo)> {
    let (profile, packet, info, mut guard, stdout, err_t, _skipped) =
        detect_and_open_youtube(video_path, max_probe_frames, stream_info, cancel)?;
    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    Ok((profile, packet, info))
}

fn stream_info_for_response(info: &BasicProbeInfo, profile: &YTProfile) -> StreamInfo {
    StreamInfo {
        video_path: info.video_path.clone(),
        container: if info.container.is_empty() {
            None
        } else {
            Some(info.container.clone())
        },
        file_size_bytes: info.file_size_bytes,
        duration_sec: info.duration_sec,
        width: info.width,
        height: info.height,
        fps: info.fps,
        pix_fmt: info.pix_fmt.clone(),
        vcodec: if info.vcodec.is_empty() {
            None
        } else {
            Some(info.vcodec.clone())
        },
        sample_rate: info.sample_rate,
        channels: info.channels,
        pcm_fmt: format!("block{}/rs{}", profile.block_size, profile.rs_nsym),
        acodec: Some(info.acodec.clone()),
        v_frame_bytes: profile.payload_cap() as u64,
        a_frame_bytes: 0,
    }
}

pub fn inspect_youtube_video(
    video_path: &Path,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (profile, first_packet, info, mut guard, mut stdout, err_t, _skipped) =
        detect_and_open_youtube(video_path, 10, stream_info, cancel)?;

    let header_res: Result<PayloadHeader> = (|| {
        if first_packet.frame_idx == 0 {
            return unpack_header(&first_packet.payload);
        }
        let y_size = (profile.width as usize) * (profile.height as usize);
        let mut y_plane = vec![0u8; y_size];
        loop {
            check_cancel(cancel)?;
            let n = read_exact_or_eof(&mut stdout, &mut y_plane)?;
            if n < y_size {
                break;
            }
            let raw = y_plane_to_bytes(&y_plane, &profile);
            if let Ok(pkt) = decode_frame_packet(&raw, &profile) {
                if pkt.frame_idx == 0 {
                    return unpack_header(&pkt.payload);
                }
            }
        }
        Err(CoreError::Format(format!(
            "Could not locate Frame 0 payload header in {}",
            video_path.display()
        )))
    })();

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    let header = header_res?;
    Ok(InspectResult {
        stream: stream_info_for_response(&info, &profile),
        header: HeaderInfo::from(&header),
        stego_mode: None,
        encrypted: None,
        compression: None,
        stored_size: None,
        is_text: None,
    })
}

pub fn decode_youtube_file(
    video_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    check_cancel(cancel)?;
    let t0 = Instant::now();

    emit_progress(
        progress_cb,
        ProgressEvent::simple("probing", 2.0, "Detecting YouTube encoding profile..."),
    );

    let (profile, first_pkt, info, mut guard, mut stdout, err_t, probe_corrupt) =
        detect_and_open_youtube(video_path, 10, stream_info, cancel)?;

    let y_size = (profile.width as usize) * (profile.height as usize);
    let total_frames = first_pkt.total_frames as usize;
    let mut recovered: HashMap<u32, Vec<u8>> = HashMap::with_capacity(total_frames);
    recovered.insert(first_pkt.frame_idx, first_pkt.payload);

    let mut rs_corrected_bytes = first_pkt.rs_corrected_bytes;
    let mut duplicate_frames_skipped = 0usize;
    let mut corrupt_frames_skipped = probe_corrupt;
    let mut header: Option<PayloadHeader> = None;
    let t_dec = Instant::now();
    let mut last_emit = Instant::now();

    let emit_decode = |force_emit: bool,
                       recovered_len: usize,
                       rs_fixed: usize,
                       hdr: Option<&PayloadHeader>,
                       last_emit_ref: &mut Instant| {
        if progress_cb.is_none() || total_frames == 0 {
            return;
        }
        if !force_emit && last_emit_ref.elapsed().as_millis() < 100 {
            return;
        }
        *last_emit_ref = Instant::now();
        let pct = 5.0 + 85.0 * (recovered_len as f64 / total_frames as f64).min(1.0);
        let bytes_done = match hdr {
            Some(h) => h
                .file_size
                .min((recovered_len * profile.payload_cap()).saturating_sub(h.header_len) as u64),
            None => (recovered_len * profile.payload_cap()) as u64,
        };
        let total_bytes = hdr
            .map(|h| h.file_size)
            .unwrap_or((total_frames * profile.payload_cap()) as u64);
        let dec_elapsed = t_dec.elapsed().as_secs_f64().max(1e-6);
        let mut msg = format!("Decoding YouTube frame {recovered_len}/{total_frames}");
        if rs_fixed > 0 {
            msg.push_str(&format!(" (FEC fixed {rs_fixed} B)"));
        }
        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "decoding".to_string(),
                message: msg,
                percent: Some(round1(pct)),
                frame: Some(recovered_len),
                total_frames: Some(total_frames),
                bytes_done: Some(bytes_done),
                total_bytes: Some(total_bytes),
                elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                throughput_bytes_per_sec: Some(round1(bytes_done as f64 / dec_elapsed)),
            },
        );
    };

    let collect_res: Result<()> = (|| {
        if first_pkt.frame_idx == 0 {
            let h = unpack_header(&recovered[&0])?;
            if h.v_frame_bytes != profile.payload_cap() as u64 || h.a_frame_bytes != 0 {
                return Err(CoreError::Format(format!(
                    "Payload header frame size mismatch: header=({}, {}), profile=({}, 0)",
                    h.v_frame_bytes,
                    h.a_frame_bytes,
                    profile.payload_cap()
                )));
            }
            header = Some(h);
        }
        emit_decode(
            true,
            recovered.len(),
            rs_corrected_bytes,
            header.as_ref(),
            &mut last_emit,
        );

        let mut y_plane = vec![0u8; y_size];
        while recovered.len() < total_frames {
            check_cancel(cancel)?;
            let n = read_exact_or_eof(&mut stdout, &mut y_plane)?;
            if n < y_size {
                break;
            }
            let raw = y_plane_to_bytes(&y_plane, &profile);
            let pkt = match decode_frame_packet(&raw, &profile) {
                Ok(p) => p,
                Err(_) => {
                    corrupt_frames_skipped += 1;
                    continue;
                }
            };
            if pkt.total_frames as usize != total_frames {
                corrupt_frames_skipped += 1;
                continue;
            }
            if recovered.contains_key(&pkt.frame_idx) {
                duplicate_frames_skipped += 1;
                continue;
            }
            rs_corrected_bytes += pkt.rs_corrected_bytes;
            let idx = pkt.frame_idx;
            recovered.insert(idx, pkt.payload);

            if idx == 0 && header.is_none() {
                let h = unpack_header(&recovered[&0])?;
                if h.v_frame_bytes != profile.payload_cap() as u64 || h.a_frame_bytes != 0 {
                    return Err(CoreError::Format(format!(
                        "Payload header frame size mismatch: header=({}, {}), profile=({}, 0)",
                        h.v_frame_bytes,
                        h.a_frame_bytes,
                        profile.payload_cap()
                    )));
                }
                header = Some(h);
            }

            emit_decode(
                recovered.len() == total_frames,
                recovered.len(),
                rs_corrected_bytes,
                header.as_ref(),
                &mut last_emit,
            );
        }
        Ok(())
    })();

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    check_cancel(cancel)?;
    collect_res?;

    if recovered.len() < total_frames {
        return Err(CoreError::Format(format!(
            "Incomplete YouTube recovery: got {}/{total_frames} unique frames (corrupt={corrupt_frames_skipped}, dupes={duplicate_frames_skipped})",
            recovered.len()
        )));
    }
    let header =
        header.ok_or_else(|| CoreError::Format("Missing Frame 0 payload header".to_string()))?;

    let resolved_out = match output_path {
        None => PathBuf::from(&header.filename),
        Some(cand) => {
            if cand.exists() && cand.is_dir() {
                cand.join(&header.filename)
            } else {
                cand.to_path_buf()
            }
        }
    };

    if resolved_out.exists() && !force {
        return Err(CoreError::OverwriteRefused(resolved_out));
    }
    if let Some(parent) = resolved_out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    emit_progress(
        progress_cb,
        ProgressEvent {
            phase: "verifying".to_string(),
            message: "Writing & verifying SHA-256...".to_string(),
            percent: Some(96.0),
            frame: Some(total_frames),
            total_frames: Some(total_frames),
            bytes_done: Some(header.file_size),
            total_bytes: Some(header.file_size),
            elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
            throughput_bytes_per_sec: None,
        },
    );

    let write_res: Result<()> = (|| {
        let file = File::create(&resolved_out)?;
        let mut writer = BufWriter::new(file);
        let mut hasher = Sha256::new();
        let mut remaining = header.file_size;

        for idx in 0..total_frames {
            if remaining == 0 {
                break;
            }
            let chunk = &recovered[&(idx as u32)];
            let slice = if idx == 0 {
                &chunk[header.header_len..]
            } else {
                &chunk[..]
            };
            let take = (remaining as usize).min(slice.len());
            if take > 0 {
                writer.write_all(&slice[..take])?;
                hasher.update(&slice[..take]);
                remaining -= take as u64;
            }
        }

        if remaining != 0 {
            return Err(CoreError::Format(format!(
                "Truncated payload: missing {remaining} bytes"
            )));
        }
        writer.flush()?;
        let digest: [u8; 32] = hasher.finalize().into();
        if digest != header.sha256 {
            return Err(CoreError::Format(format!(
                "SHA-256 mismatch! expected {}, got {}",
                header.sha256_hex(),
                hex::encode(digest)
            )));
        }
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&resolved_out);
    }
    write_res?;

    let elapsed = t0.elapsed().as_secs_f64();
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: resolved_out.to_string_lossy().into_owned(),
        file_size: header.file_size,
        sha256_hex: header.sha256_hex(),
        frames_read: total_frames,
        elapsed_sec: elapsed,
        filename: header.filename,
        stream: stream_info_for_response(&info, &profile),
        rs_corrected_bytes: Some(rs_corrected_bytes),
        duplicate_frames_skipped: Some(duplicate_frames_skipped),
        corrupt_frames_skipped: Some(corrupt_frames_skipped),
        stego_mode: None,
        encrypted: None,
        compression: None,
        stored_size: None,
        is_text: None,
        text_preview: None,
    })
}

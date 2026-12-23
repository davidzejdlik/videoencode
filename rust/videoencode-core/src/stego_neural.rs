use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use crate::error::{CoreError, Result};
use crate::models::{get_model_spec, model_file_path, probe_python_runtime, WeightStatus};
use crate::presets::{preset_config, EncodeConfig};
use crate::progress::{
    check_cancel, emit_progress, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, read_exact_or_eof, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::rs_codec::{rs_32_20_decode, rs_32_20_encode};
use crate::stego_envelope::{
    atomic_write_bytes, pack_envelope, sanitize_output_filename, unpack_envelope,
};
use crate::tools::{
    bt709_color_args, bt709_decode_color_args, build_hwaccel_decode_args,
    build_video_encode_args_with_policy, configure_hidden, require_tool, EncodeMediaPolicy,
};

pub const VS256_MAGIC: &[u8; 2] = b"VN";
pub const VS256_VER_FLAGS: u8 = 1;
pub const VS256_PAYLOAD_PER_SEG: usize = 12;
pub const VS256_DATA_BYTES: usize = 20;
pub const VS256_SEG_BYTES: usize = 32; // 256 bits via shortened RS(32, 20)
pub const VS256_MAX_PAYLOAD_BYTES: usize = 255 * VS256_PAYLOAD_PER_SEG; // 3,060 B
pub const VS256_DEFAULT_SEG_FRAMES: usize = 12;
pub const VS256_DEFAULT_STEP_SIZE: usize = 2;
pub const VS256_DEFAULT_SCALING_W: f32 = 0.20;

const NEURAL_WORKER_PY: &str = include_str!("stego_neural_worker.py");

pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Encode a single VS256 segment (6 B header + 12 B payload + 2 B CRC-16 + 12 B RS(32,20) parity = 32 B).
pub fn vs256_encode_segment(payload: &[u8], pkt_idx: u8, total_pkts: u8) -> Result<[u8; 32]> {
    if payload.len() > VS256_PAYLOAD_PER_SEG {
        return Err(CoreError::InvalidInput(format!(
            "VS256 segment payload too large: {} > {VS256_PAYLOAD_PER_SEG}",
            payload.len()
        )));
    }
    let mut data = [0u8; VS256_DATA_BYTES];
    data[0..2].copy_from_slice(VS256_MAGIC);
    data[2] = VS256_VER_FLAGS;
    data[3] = pkt_idx;
    data[4] = total_pkts;
    data[5] = payload.len() as u8;
    data[6..6 + payload.len()].copy_from_slice(payload);
    let crc = crc16_ccitt(&data[0..18]);
    data[18..20].copy_from_slice(&crc.to_le_bytes());
    rs_32_20_encode(&data)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vs256Segment {
    pub pkt_idx: u8,
    pub total_pkts: u8,
    pub payload: Vec<u8>,
    pub rs_corrected: usize,
}

/// Decode a single 32-byte VS256 segment using shortened RS(32, 20) + CRC-16/CCITT.
pub fn vs256_decode_segment(raw32: &[u8; 32]) -> Option<Vs256Segment> {
    let (data, fixed) = rs_32_20_decode(raw32).ok()?;
    if &data[0..2] != VS256_MAGIC || data[2] != VS256_VER_FLAGS {
        return None;
    }
    let pkt_idx = data[3];
    let total_pkts = data[4];
    let plen = data[5] as usize;
    if total_pkts == 0 || pkt_idx >= total_pkts || plen > VS256_PAYLOAD_PER_SEG {
        return None;
    }
    let expected_crc = u16::from_le_bytes([data[18], data[19]]);
    if crc16_ccitt(&data[0..18]) != expected_crc {
        return None;
    }
    Some(Vs256Segment {
        pkt_idx,
        total_pkts,
        payload: data[6..6 + plen].to_vec(),
        rs_corrected: fixed,
    })
}

pub fn vs256_packetize(blob: &[u8]) -> Result<Vec<[u8; 32]>> {
    if blob.is_empty() {
        return Err(CoreError::InvalidInput(
            "Cannot packetize empty VS256 payload".to_string(),
        ));
    }
    if blob.len() > VS256_MAX_PAYLOAD_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "Payload ({} B) exceeds VS256 maximum ({VS256_MAX_PAYLOAD_BYTES} B). Use a Tier 1 preset for larger payloads.",
            blob.len()
        )));
    }
    let total = blob.len().div_ceil(VS256_PAYLOAD_PER_SEG);
    let mut segs = Vec::with_capacity(total);
    for i in 0..total {
        let s = i * VS256_PAYLOAD_PER_SEG;
        let e = (s + VS256_PAYLOAD_PER_SEG).min(blob.len());
        segs.push(vs256_encode_segment(&blob[s..e], i as u8, total as u8)?);
    }
    Ok(segs)
}

/// Host-side dark-flat luma safety gate:
/// Forces ΔY = 0 strictly on any 8×8 block with min_Y < 32, mean_Y <= 24, or (mean_Y <= 34 && E_intra < 4.0),
/// and smoothly tapers ΔY across mean_Y in [32, 48).
pub fn apply_dark_flat_luma_gate(y_orig: &[u8], y_nn: &mut [u8], width: usize, height: usize) {
    let cols = width / 8;
    let rows = height / 8;
    for br in 0..rows {
        for bc in 0..cols {
            let base = br * 8 * width + bc * 8;
            let mut min_y = 255u8;
            let mut sum_y = 0u32;
            let mut grad = 0u32;
            for r in 0..8 {
                let ro = base + r * width;
                for c in 0..8 {
                    let px = y_orig[ro + c];
                    if px < min_y {
                        min_y = px;
                    }
                    sum_y += u32::from(px);
                    if c > 0 {
                        grad += u32::from(px.abs_diff(y_orig[ro + c - 1]));
                    }
                    if r > 0 {
                        grad += u32::from(px.abs_diff(y_orig[ro - width + c]));
                    }
                }
            }
            let mean_y = f64::from(sum_y) * (1.0 / 64.0);
            let e_intra = f64::from(grad) * (1.0 / 56.0);
            let gain = if mean_y <= 24.0 || min_y < 32 || (mean_y <= 34.0 && e_intra < 4.0) {
                0.0
            } else if mean_y < 48.0 {
                (mean_y - 32.0) / 16.0
            } else {
                1.0
            };
            if gain == 0.0 {
                for r in 0..8 {
                    let ro = base + r * width;
                    y_nn[ro..ro + 8].copy_from_slice(&y_orig[ro..ro + 8]);
                }
            } else if gain < 1.0 {
                for r in 0..8 {
                    let ro = base + r * width;
                    for c in 0..8 {
                        let o = f64::from(y_orig[ro + c]);
                        let d = f64::from(y_nn[ro + c]) - o;
                        y_nn[ro + c] = (o + d * gain).round().clamp(16.0, 235.0) as u8;
                    }
                }
            }
        }
    }
}

fn model_id_for_mode(mode: &str) -> &'static str {
    if mode == "stego-pixelseal" {
        "pixelseal"
    } else {
        "videoseal-1.0"
    }
}

pub fn neural_ready_for_mode(mode: &str) -> bool {
    let model_id = model_id_for_mode(mode);
    let Ok(spec) = get_model_spec(model_id) else {
        return false;
    };
    let path = model_file_path(spec);
    if !path.is_file() {
        return false;
    }
    let Ok(meta) = fs::metadata(&path) else {
        return false;
    };
    if meta.len() != spec.size_bytes {
        return false;
    }
    let rt = probe_python_runtime();
    rt.ready && (!spec.requires_videoseal_pkg || rt.has_videoseal)
}

fn require_model_and_runtime(mode: &str) -> Result<(String, String, String)> {
    let model_id = model_id_for_mode(mode);
    let spec = get_model_spec(model_id)?;
    let path = model_file_path(spec);
    if !path.is_file() {
        return Err(CoreError::InvalidInput(format!(
            "Model {model_id:?} is not downloaded. Run `videoencode models download {model_id}` first."
        )));
    }
    let meta = fs::metadata(&path)?;
    if meta.len() != spec.size_bytes {
        return Err(CoreError::Format(format!(
            "Model {model_id:?} appears corrupt ({:?}). Re-run `videoencode models download {model_id} --force`.",
            WeightStatus::CorruptMismatch
        )));
    }
    let rt = probe_python_runtime();
    if !rt.ready {
        return Err(CoreError::InvalidInput(format!(
            "PyTorch runtime not found for {mode}. Setup command:\n{}",
            rt.setup_command
        )));
    }
    if spec.requires_videoseal_pkg && !rt.has_videoseal {
        return Err(CoreError::InvalidInput(
            "PixelSeal requires the `videoseal` Python package in your PyTorch environment."
                .to_string(),
        ));
    }
    let py = rt.python_path.unwrap();
    Ok((
        model_id.to_string(),
        path.to_string_lossy().into_owned(),
        py,
    ))
}

fn stream_info_neural(info: &BasicProbeInfo) -> StreamInfo {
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
        v_frame_bytes: (VS256_PAYLOAD_PER_SEG / VS256_DEFAULT_SEG_FRAMES) as u64,
        a_frame_bytes: 0,
    }
}

fn validate_cover_duration(
    total_frames: usize,
    fps: u32,
    seg_count: usize,
    seg_frames: usize,
) -> Result<()> {
    let needed = seg_count * seg_frames;
    if total_frames < needed {
        let min_sec = (needed as f64) / f64::from(fps.max(1));
        let have_sec = (total_frames as f64) / f64::from(fps.max(1));
        return Err(CoreError::InvalidInput(format!(
            "Cover video too short for VS256 neural embedding: need >= {needed} frames ({min_sec:.1}s @ {fps} fps) for {seg_count} segments, cover has {total_frames} frames ({have_sec:.1}s). Use Tier 1 `stego-iss` or `stego-sei` for shorter clips."
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn encode_neural_file(
    input_path: Option<&Path>,
    cover_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    text_data: Option<&str>,
    text_filename: Option<&str>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    crf: Option<u32>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    let t0 = Instant::now();
    check_cancel(cancel)?;
    let ffmpeg = require_tool("ffmpeg")?;
    let info = probe_basic_video(cover_path)?;
    let (width, height, fps) = (info.width, info.height, info.fps.max(1));
    let resolved_crf = crf.unwrap_or(config.crf);

    let (raw_bytes, in_name, is_text, in_display) = match text_data {
        Some(txt) => (
            txt.as_bytes().to_vec(),
            text_filename.unwrap_or("message.txt").to_string(),
            true,
            "<inline text>".to_string(),
        ),
        None => {
            let p = input_path.ok_or_else(|| {
                CoreError::InvalidInput("Provide input file or --text".to_string())
            })?;
            let data = fs::read(p)?;
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("payload.bin")
                .to_string();
            (data, name, false, p.to_string_lossy().into_owned())
        }
    };

    let (envelope_blob, env_meta) =
        pack_envelope(&raw_bytes, &in_name, is_text, password, keyfile)?;
    let segments = vs256_packetize(&envelope_blob)?;
    let est_frames = info
        .duration_sec
        .map(|d| (d * f64::from(fps)).floor() as usize)
        .unwrap_or(0);
    // Validate cover duration before probing/loading heavy neural weights
    validate_cover_duration(est_frames, fps, segments.len(), VS256_DEFAULT_SEG_FRAMES)?;

    let (model_id, model_path, python_exe) = require_model_and_runtime(&config.mode)?;

    let td = tempfile::Builder::new()
        .prefix("videoencode_neural_")
        .tempdir()?;
    let worker_py = td.path().join("stego_neural_worker.py");
    let in_yuv = td.path().join("in.yuv");
    let out_yuv = td.path().join("out.yuv");
    fs::write(&worker_py, NEURAL_WORKER_PY)?;

    let y_size = (width as usize) * (height as usize);
    let uv_size = ((width as usize) / 2) * ((height as usize) / 2);
    let frame_size = y_size + uv_size * 2;

    // Decode cover to temporary yuv420p chunk file
    let mut r_cmd = Command::new(&ffmpeg);
    r_cmd
        .args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(cover_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg(&in_yuv)
        .stderr(Stdio::piped());
    configure_hidden(&mut r_cmd);
    let mut r_guard = ChildGuard::new(r_cmd.spawn()?, cancel);
    if !r_guard.wait()?.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg decode failed during neural stego encode".to_string(),
        ));
    }

    let in_len = fs::metadata(&in_yuv)?.len() as usize;
    let total_frames = in_len / frame_size;
    validate_cover_duration(total_frames, fps, segments.len(), VS256_DEFAULT_SEG_FRAMES)?;

    let segs_hex = segments
        .iter()
        .map(hex::encode)
        .collect::<Vec<_>>()
        .join(",");

    let mut py_cmd = Command::new(&python_exe);
    py_cmd
        .arg(&worker_py)
        .args([
            "--mode",
            "embed",
            "--model-id",
            &model_id,
            "--model-path",
            &model_path,
        ])
        .arg("--input-yuv")
        .arg(&in_yuv)
        .arg("--output-yuv")
        .arg(&out_yuv)
        .args([
            "--width",
            &width.to_string(),
            "--height",
            &height.to_string(),
            "--frames",
            &total_frames.to_string(),
            "--seg-frames",
            &VS256_DEFAULT_SEG_FRAMES.to_string(),
            "--step-size",
            &VS256_DEFAULT_STEP_SIZE.to_string(),
            "--scaling-w",
            &VS256_DEFAULT_SCALING_W.to_string(),
            "--segments-hex",
            &segs_hex,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut py_cmd);

    let mut py_guard = ChildGuard::new(py_cmd.spawn()?, cancel);
    let py_stderr = py_guard.child.stderr.take().unwrap();
    let py_stdout = py_guard.child.stdout.take().unwrap();
    let err_t = thread::spawn(move || {
        let reader = BufReader::new(py_stderr);
        let mut lines = Vec::new();
        for l in reader.lines().map_while(|r| r.ok()) {
            lines.push(l);
        }
        lines.join("\n")
    });
    let mut out_s = String::new();
    let mut r_out = py_stdout;
    let _ = r_out.read_to_string(&mut out_s);
    let py_status = py_guard.wait()?;
    let py_err = err_t.join().unwrap_or_default();
    if !py_status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "Neural worker failed: {py_err}"
        )));
    }

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    // Apply host-side dark-flat luma safety gate and encode with BT.709 H.264
    let policy = EncodeMediaPolicy {
        disable_b_frames: false,
        gop_len: Some(fps.max(1)),
        prefer_sw: false,
    };
    let vcodec_args =
        build_video_encode_args_with_policy(&ffmpeg, &config.vcodec, resolved_crf, policy);
    let mut w_cmd = Command::new(&ffmpeg);
    w_cmd
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
        ])
        .arg(format!("{width}x{height}"))
        .args([
            "-r",
            &fps.to_string(),
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(cover_path)
        .args(["-map", "0:v:0", "-map", "1:a?"])
        .args(&vcodec_args)
        .args(bt709_color_args())
        .args(["-c:a", "copy", "-movflags", "+faststart", "-y"])
        .arg(output_path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut w_cmd);
    let mut w_guard = ChildGuard::new(w_cmd.spawn()?, cancel);
    let mut w_stdin = w_guard.child.stdin.take().unwrap();
    let mut f_orig = File::open(&in_yuv)?;
    let mut f_nn = File::open(&out_yuv)?;
    let mut orig_buf = vec![0u8; frame_size];
    let mut nn_buf = vec![0u8; frame_size];
    for _ in 0..total_frames {
        check_cancel(cancel)?;
        if read_exact_or_eof(&mut f_orig, &mut orig_buf)? < frame_size
            || read_exact_or_eof(&mut f_nn, &mut nn_buf)? < frame_size
        {
            break;
        }
        apply_dark_flat_luma_gate(
            &orig_buf[..y_size],
            &mut nn_buf[..y_size],
            width as usize,
            height as usize,
        );
        w_stdin.write_all(&nn_buf)?;
    }
    drop(w_stdin);
    if !w_guard.wait()?.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg encode failed during neural stego encode".to_string(),
        ));
    }

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Neural stego encode complete."),
    );

    let duration_sec = (total_frames as f64) / f64::from(fps);
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let mut out_cfg = preset_config(&config.mode).unwrap_or_else(|_| config.clone());
    out_cfg.width = width;
    out_cfg.height = height;
    out_cfg.fps = fps;
    out_cfg.crf = resolved_crf;
    Ok(EncodeResult {
        input_path: in_display,
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: Some(cover_path.to_string_lossy().into_owned()),
        input_size: env_meta.original_size,
        output_size: fs::metadata(output_path)?.len(),
        sha256_hex: env_meta.sha256_hex,
        header_bytes: (env_meta.envelope_size - env_meta.stored_size) as usize,
        frames: total_frames as u64,
        duration_sec,
        video_payload_bytes: env_meta.envelope_size,
        audio_payload_bytes: 0,
        video_bps: net_bps,
        audio_bps: 0.0,
        total_bps: net_bps,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        config: out_cfg,
        stego_mode: Some(config.mode.clone()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(segments.len()),
        embedded_frames: Some(segments.len() * VS256_DEFAULT_SEG_FRAMES),
        repeats: Some(1),
        crf: Some(resolved_crf),
    })
}

fn collect_neural_blob(
    video_path: &Path,
    mode: &str,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(Vec<u8>, BasicProbeInfo, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let (model_id, model_path, python_exe) = require_model_and_runtime(mode)?;
    let td = tempfile::Builder::new()
        .prefix("videoencode_neural_dec_")
        .tempdir()?;
    let worker_py = td.path().join("stego_neural_worker.py");
    let in_yuv = td.path().join("in.yuv");
    fs::write(&worker_py, NEURAL_WORKER_PY)?;

    let mut r_cmd = Command::new(&ffmpeg);
    r_cmd
        .args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(video_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg(&in_yuv)
        .stderr(Stdio::piped());
    configure_hidden(&mut r_cmd);
    let mut r_guard = ChildGuard::new(r_cmd.spawn()?, cancel);
    if !r_guard.wait()?.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg decode failed during neural stego detect".to_string(),
        ));
    }

    let y_size = (info.width as usize) * (info.height as usize);
    let uv_size = ((info.width as usize) / 2) * ((info.height as usize) / 2);
    let frame_size = y_size + uv_size * 2;
    let total_frames = (fs::metadata(&in_yuv)?.len() as usize) / frame_size.max(1);

    let mut py_cmd = Command::new(&python_exe);
    py_cmd
        .arg(&worker_py)
        .args([
            "--mode",
            "detect",
            "--model-id",
            &model_id,
            "--model-path",
            &model_path,
        ])
        .arg("--input-yuv")
        .arg(&in_yuv)
        .args([
            "--width",
            &info.width.to_string(),
            "--height",
            &info.height.to_string(),
            "--frames",
            &total_frames.to_string(),
            "--seg-frames",
            &VS256_DEFAULT_SEG_FRAMES.to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut py_cmd);

    let mut py_guard = ChildGuard::new(py_cmd.spawn()?, cancel);
    let mut stdout = py_guard.child.stdout.take().unwrap();
    let mut out_s = String::new();
    let _ = stdout.read_to_string(&mut out_s);
    if !py_guard.wait()?.success() {
        return Err(CoreError::ProcessFailed(
            "Neural detect worker failed".to_string(),
        ));
    }

    #[derive(serde::Deserialize)]
    struct DetectOut {
        candidates_hex: Vec<String>,
    }
    let last_line = out_s
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .ok_or_else(|| CoreError::Format("Empty neural detect output".to_string()))?;
    let parsed: DetectOut =
        serde_json::from_str(last_line).map_err(|e| CoreError::Format(e.to_string()))?;

    let mut found: HashMap<u8, Vs256Segment> = HashMap::new();
    let mut expected_total: Option<u8> = None;
    let mut rs_fixed = 0usize;
    for hex_s in parsed.candidates_hex {
        let Ok(raw) = hex::decode(hex_s.trim()) else {
            continue;
        };
        if raw.len() != 32 {
            continue;
        }
        let arr: [u8; 32] = raw.try_into().unwrap();
        if let Some(seg) = vs256_decode_segment(&arr) {
            expected_total = Some(seg.total_pkts);
            if let std::collections::hash_map::Entry::Vacant(e) = found.entry(seg.pkt_idx) {
                rs_fixed += seg.rs_corrected;
                e.insert(seg);
            }
        }
    }
    let tot = expected_total.ok_or_else(|| {
        CoreError::Format(format!("No valid {mode} VS256 payload found in video"))
    })?;
    if found.len() < tot as usize {
        return Err(CoreError::Format(format!(
            "Incomplete {mode} VS256 payload: recovered {}/{} segments",
            found.len(),
            tot
        )));
    }
    let mut blob = Vec::new();
    for i in 0..tot {
        blob.extend_from_slice(&found[&i].payload);
    }
    Ok((blob, info, total_frames, rs_fixed))
}

pub fn inspect_neural_video(
    video_path: &Path,
    mode: &str,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, info, _, _) = collect_neural_blob(video_path, mode, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_neural(&info),
        header: HeaderInfo {
            version: 1,
            flags: u16::from(env.flags),
            file_size: env.orig_size,
            v_frame_bytes: (VS256_PAYLOAD_PER_SEG / VS256_DEFAULT_SEG_FRAMES) as u64,
            a_frame_bytes: 0,
            sha256_hex: env.sha256_hex(),
            filename: env.filename,
            header_len: 0,
        },
        stego_mode: Some(mode.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_neural_video(
    video_path: &Path,
    mode: &str,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    let t0 = Instant::now();
    let (blob, info, frames_read, rs_fixed) =
        collect_neural_blob(video_path, mode, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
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
        ProgressEvent::simple("finalizing", 100.0, "Neural decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        filename: safe_name,
        stream: stream_info_neural(&info),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(0),
        corrupt_frames_skipped: Some(0),
        stego_mode: Some(mode.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview: if env.is_text {
            Some(String::from_utf8_lossy(&env.payload[..env.payload.len().min(512)]).into_owned())
        } else {
            None
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vs256_roundtrip_and_6_byte_error_recovery() {
        let payload = b"hello VS256 neural stego payload!!";
        let segs = vs256_packetize(payload).unwrap();
        assert_eq!(segs.len(), 3);
        let mut recovered = Vec::new();
        for (i, seg) in segs.iter().enumerate() {
            let mut corrupted = *seg;
            for b in 0..6 {
                corrupted[(i + b * 5) % 32] ^= 0xA5;
            }
            let dec = vs256_decode_segment(&corrupted).expect("should correct 6 byte errors");
            assert_eq!(dec.pkt_idx as usize, i);
            assert_eq!(dec.total_pkts as usize, segs.len());
            assert_eq!(dec.rs_corrected, 6);
            recovered.extend_from_slice(&dec.payload);
        }
        assert_eq!(&recovered[..payload.len()], payload);
    }

    #[test]
    fn vs256_rejects_short_cover_and_dark_gate_zeroes_delta() {
        let err = validate_cover_duration(60, 30, 11, VS256_DEFAULT_SEG_FRAMES).unwrap_err();
        assert!(matches!(err, CoreError::InvalidInput(_)));

        let (w, h) = (64usize, 64usize);
        let y_orig = vec![29u8; w * h];
        let mut y_nn = vec![35u8; w * h];
        apply_dark_flat_luma_gate(&y_orig, &mut y_nn, w, h);
        assert_eq!(y_nn, y_orig);
    }
}

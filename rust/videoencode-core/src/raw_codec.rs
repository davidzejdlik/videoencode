use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::presets::{pcm_fmt_bps, pix_fmt_bpp, EncodeConfig};
use crate::progress::{
    check_cancel, emit_progress, round1, round3, terminate_child, CancelToken, ChildGuard,
    ProgressCb, ProgressEvent,
};
use crate::protocol::{compute_file_sha256, pack_header, unpack_header, PayloadHeader};
use crate::tools::{configure_hidden, require_tool};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamInfo {
    pub video_path: String,
    pub container: Option<String>,
    pub file_size_bytes: u64,
    pub duration_sec: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pix_fmt: String,
    pub vcodec: Option<String>,
    pub sample_rate: u32,
    pub channels: u32,
    pub pcm_fmt: String,
    pub acodec: Option<String>,
    pub v_frame_bytes: u64,
    pub a_frame_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeaderInfo {
    pub version: u16,
    pub flags: u16,
    pub file_size: u64,
    pub v_frame_bytes: u64,
    pub a_frame_bytes: u64,
    pub sha256_hex: String,
    pub filename: String,
    pub header_len: usize,
}

impl From<&PayloadHeader> for HeaderInfo {
    fn from(h: &PayloadHeader) -> Self {
        Self {
            version: h.version,
            flags: h.flags,
            file_size: h.file_size,
            v_frame_bytes: h.v_frame_bytes,
            a_frame_bytes: h.a_frame_bytes,
            sha256_hex: h.sha256_hex(),
            filename: h.filename.clone(),
            header_len: h.header_len,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodeResult {
    pub input_path: String,
    pub output_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_path: Option<String>,
    pub input_size: u64,
    pub output_size: u64,
    pub sha256_hex: String,
    pub header_bytes: usize,
    pub frames: u64,
    pub duration_sec: f64,
    pub video_payload_bytes: u64,
    pub audio_payload_bytes: u64,
    pub video_bps: f64,
    pub audio_bps: f64,
    pub total_bps: f64,
    pub elapsed_sec: f64,
    pub config: EncodeConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stego_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub envelope_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sei_chunks: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sei_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique_payload_frames: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedded_frames: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeats: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crf: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodeResult {
    pub video_path: String,
    pub output_path: String,
    pub file_size: u64,
    pub sha256_hex: String,
    pub frames_read: usize,
    pub elapsed_sec: f64,
    pub filename: String,
    pub stream: StreamInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rs_corrected_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_frames_skipped: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corrupt_frames_skipped: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stego_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_text: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectResult {
    pub stream: StreamInfo,
    pub header: HeaderInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stego_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stored_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_text: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct BasicProbeInfo {
    pub video_path: String,
    pub container: String,
    pub file_size_bytes: u64,
    pub duration_sec: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pix_fmt: String,
    pub vcodec: String,
    pub nb_frames: Option<u64>,
    pub sample_rate: u32,
    pub channels: u32,
    pub acodec: String,
}

pub fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

pub fn parse_rate_fps(rate_str: Option<&str>) -> u32 {
    let Some(s) = rate_str else {
        return 30;
    };
    let s = s.trim();
    if let Some((num_s, den_s)) = s.split_once('/') {
        if let (Ok(num), Ok(den)) = (num_s.parse::<u64>(), den_s.parse::<u64>()) {
            if den > 0 && num > 0 {
                return ((num as f64) / (den as f64)).round().max(1.0) as u32;
            }
        }
        return 30;
    }
    if let Ok(v) = s.parse::<f64>() {
        if v > 0.0 {
            return v.round().max(1.0) as u32;
        }
    }
    30
}

pub fn get_tag_ci(tags: Option<&serde_json::Value>, key: &str) -> Option<String> {
    let map = tags?.as_object()?;
    let target = key.to_ascii_lowercase();
    for (k, v) in map {
        if k.to_ascii_lowercase() == target {
            if let Some(s) = v.as_str() {
                return Some(s.to_string());
            }
            if !v.is_null() {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn run_ffprobe_json(video_path: &Path) -> Result<serde_json::Value> {
    let ffprobe = require_tool("ffprobe")?;
    if !video_path.is_file() {
        return Err(CoreError::NotFound(video_path.to_path_buf()));
    }
    let mut cmd = Command::new(&ffprobe);
    cmd.args([
        "-v",
        "error",
        "-show_format",
        "-show_streams",
        "-of",
        "json",
    ])
    .arg(video_path);
    configure_hidden(&mut cmd);
    let out = cmd.output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(CoreError::ProcessFailed(format!(
            "ffprobe failed (exit {}): {stderr}",
            out.status.code().unwrap_or(-1)
        )));
    }
    let data: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| CoreError::Format(format!("Invalid ffprobe JSON output: {e}")))?;
    Ok(data)
}

pub fn is_raw_from_probe(data: &serde_json::Value) -> bool {
    if get_tag_ci(
        data.get("format").and_then(|f| f.get("tags")),
        "venc_pix_fmt",
    )
    .is_some()
    {
        return true;
    }
    if let Some(streams) = data.get("streams").and_then(|s| s.as_array()) {
        for s in streams {
            if s.get("codec_type").and_then(|t| t.as_str()) == Some("video") {
                if get_tag_ci(s.get("tags"), "venc_pix_fmt").is_some() {
                    return true;
                }
                let codec = s.get("codec_name").and_then(|c| c.as_str()).unwrap_or("");
                if codec == "rawvideo" || codec == "ffv1" {
                    return true;
                }
            }
        }
    }
    false
}

pub fn parse_basic_video_from_probe(
    video_path: &Path,
    data: &serde_json::Value,
) -> Result<BasicProbeInfo> {
    let streams = data
        .get("streams")
        .and_then(|s| s.as_array())
        .ok_or_else(|| {
            CoreError::Format(format!("No streams found in {}", video_path.display()))
        })?;
    let fmt = data.get("format");

    let v_stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .ok_or_else(|| {
            CoreError::Format(format!("No video stream found in {}", video_path.display()))
        })?;
    let a_stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("audio"));

    let width = v_stream
        .get("width")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| CoreError::Format("Missing video width in ffprobe output".to_string()))?
        as u32;
    let height = v_stream
        .get("height")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| CoreError::Format("Missing video height in ffprobe output".to_string()))?
        as u32;

    let rate_str = v_stream
        .get("r_frame_rate")
        .and_then(|v| v.as_str())
        .filter(|s| *s != "0/0")
        .or_else(|| v_stream.get("avg_frame_rate").and_then(|v| v.as_str()));
    let fps = parse_rate_fps(rate_str);

    let nb_frames = v_stream
        .get("nb_frames")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| v_stream.get("nb_frames").and_then(|v| v.as_u64()));

    let file_size_bytes = fmt
        .and_then(|f| f.get("size"))
        .and_then(|s| {
            s.as_str()
                .and_then(|v| v.parse::<u64>().ok())
                .or_else(|| s.as_u64())
        })
        .unwrap_or_else(|| fs::metadata(video_path).map(|m| m.len()).unwrap_or(0));

    let duration_sec = fmt.and_then(|f| f.get("duration")).and_then(|d| {
        d.as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .or_else(|| d.as_f64())
    });

    let sample_rate = a_stream
        .and_then(|a| a.get("sample_rate"))
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u32>().ok())
                .or_else(|| v.as_u64().map(|n| n as u32))
        })
        .unwrap_or(0);
    let channels = a_stream
        .and_then(|a| a.get("channels"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let acodec = a_stream
        .and_then(|a| a.get("codec_name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok(BasicProbeInfo {
        video_path: video_path.to_string_lossy().into_owned(),
        container: fmt
            .and_then(|f| f.get("format_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        file_size_bytes,
        duration_sec,
        width,
        height,
        fps,
        pix_fmt: v_stream
            .get("pix_fmt")
            .and_then(|v| v.as_str())
            .unwrap_or("yuv420p")
            .to_string(),
        vcodec: v_stream
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        nb_frames,
        sample_rate,
        channels,
        acodec,
    })
}

pub fn probe_basic_video(video_path: &Path) -> Result<BasicProbeInfo> {
    let data = run_ffprobe_json(video_path)?;
    parse_basic_video_from_probe(video_path, &data)
}

pub fn probe_video_from_data(video_path: &Path, data: &serde_json::Value) -> Result<StreamInfo> {
    let streams = data
        .get("streams")
        .and_then(|s| s.as_array())
        .ok_or_else(|| {
            CoreError::Format(format!("No streams found in {}", video_path.display()))
        })?;
    let fmt = data.get("format");
    let fmt_tags = fmt.and_then(|f| f.get("tags"));

    let v_stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("video"))
        .ok_or_else(|| {
            CoreError::Format(format!("No video stream found in {}", video_path.display()))
        })?;
    let a_stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("audio"))
        .ok_or_else(|| {
            CoreError::Format(format!("No audio stream found in {}", video_path.display()))
        })?;

    let v_tags = v_stream.get("tags");
    let a_tags = a_stream.get("tags");

    let width = v_stream
        .get("width")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| CoreError::Format("Missing video width".to_string()))?
        as u32;
    let height = v_stream
        .get("height")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| CoreError::Format("Missing video height".to_string()))?
        as u32;

    let pix_fmt = get_tag_ci(fmt_tags, "venc_pix_fmt")
        .or_else(|| get_tag_ci(v_tags, "venc_pix_fmt"))
        .or_else(|| {
            v_stream
                .get("pix_fmt")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    let bpp = pix_fmt_bpp(&pix_fmt).ok_or_else(|| {
        CoreError::Format(format!(
            "Unsupported or unrecognized pixel format {:?} in {}",
            pix_fmt,
            video_path.display()
        ))
    })?;

    let fps_tag = get_tag_ci(fmt_tags, "venc_fps").or_else(|| get_tag_ci(v_tags, "venc_fps"));
    let fps = if let Some(tag) = fps_tag {
        parse_rate_fps(Some(&tag))
    } else {
        let rate_str = v_stream
            .get("r_frame_rate")
            .and_then(|v| v.as_str())
            .filter(|s| *s != "0/0")
            .or_else(|| v_stream.get("avg_frame_rate").and_then(|v| v.as_str()));
        parse_rate_fps(rate_str)
    };

    let sample_rate = a_stream
        .get("sample_rate")
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<u32>().ok())
                .or_else(|| v.as_u64().map(|n| n as u32))
        })
        .ok_or_else(|| CoreError::Format("Missing audio sample_rate".to_string()))?;
    let channels = a_stream
        .get("channels")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| CoreError::Format("Missing audio channels".to_string()))?
        as u32;
    let acodec = a_stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let pcm_fmt = get_tag_ci(fmt_tags, "venc_pcm_fmt")
        .or_else(|| get_tag_ci(a_tags, "venc_pcm_fmt"))
        .or_else(|| acodec.strip_prefix("pcm_").map(ToString::to_string))
        .unwrap_or_default();
    let bps = pcm_fmt_bps(&pcm_fmt).ok_or_else(|| {
        CoreError::Format(format!(
            "Unsupported or unrecognized PCM format {:?} (codec={:?}) in {}",
            pcm_fmt,
            acodec,
            video_path.display()
        ))
    })?;

    let v_frame_bytes = u64::from(width) * u64::from(height) * bpp;
    let a_frame_bytes = u64::from(sample_rate / fps.max(1)) * u64::from(channels) * bps;

    let file_size_bytes = fmt
        .and_then(|f| f.get("size"))
        .and_then(|s| {
            s.as_str()
                .and_then(|v| v.parse::<u64>().ok())
                .or_else(|| s.as_u64())
        })
        .unwrap_or_else(|| fs::metadata(video_path).map(|m| m.len()).unwrap_or(0));

    let duration_sec = fmt.and_then(|f| f.get("duration")).and_then(|d| {
        d.as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .or_else(|| d.as_f64())
    });

    Ok(StreamInfo {
        video_path: video_path.to_string_lossy().into_owned(),
        container: fmt
            .and_then(|f| f.get("format_name"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        file_size_bytes,
        duration_sec,
        width,
        height,
        fps,
        pix_fmt,
        vcodec: v_stream
            .get("codec_name")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        sample_rate,
        channels,
        pcm_fmt,
        acodec: Some(acodec),
        v_frame_bytes,
        a_frame_bytes,
    })
}

pub fn probe_video(
    video_path: &Path,
    probe_data: Option<&serde_json::Value>,
) -> Result<StreamInfo> {
    if let Some(data) = probe_data {
        probe_video_from_data(video_path, data)
    } else {
        let data = run_ffprobe_json(video_path)?;
        probe_video_from_data(video_path, &data)
    }
}

fn calc_total_frames(
    file_size: u64,
    header_len: u64,
    v_frame_bytes: u64,
    a_frame_bytes: u64,
) -> u64 {
    let frame0_cap = a_frame_bytes + (v_frame_bytes - header_len);
    if file_size <= frame0_cap {
        return 1;
    }
    let frame_cap = a_frame_bytes + v_frame_bytes;
    1 + (file_size - frame0_cap).div_ceil(frame_cap)
}

fn read_first_video_frame(
    video_path: &Path,
    pix_fmt: &str,
    v_frame_bytes: usize,
    cancel: Option<&CancelToken>,
) -> Result<Vec<u8>> {
    let ffmpeg = require_tool("ffmpeg")?;
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pix_fmt,
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdout = guard.child.stdout.take().expect("piped stdout");
    let mut stderr = guard.child.stderr.take().expect("piped stderr");

    let err_handle = thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stderr.read_to_end(&mut s);
        s
    });

    let mut frame = vec![0u8; v_frame_bytes];
    let n = read_exact_or_eof(&mut stdout, &mut frame)?;
    drop(stdout);
    let status = guard.wait()?;
    let stderr_bytes = err_handle.join().unwrap_or_default();

    check_cancel(cancel)?;

    if !status.success() {
        let msg = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        return Err(CoreError::ProcessFailed(format!(
            "ffmpeg failed reading first frame (exit {}): {msg}",
            status.code().unwrap_or(-1)
        )));
    }
    if n < v_frame_bytes {
        return Err(CoreError::Format(format!(
            "Truncated first video frame: got {n} bytes, expected {v_frame_bytes}"
        )));
    }
    Ok(frame)
}

pub fn inspect_video(
    video_path: &Path,
    probe_data: Option<&serde_json::Value>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    check_cancel(cancel)?;
    let stream_info = probe_video(video_path, probe_data)?;
    check_cancel(cancel)?;
    let frame0 = read_first_video_frame(
        video_path,
        &stream_info.pix_fmt,
        stream_info.v_frame_bytes as usize,
        cancel,
    )?;
    let header = unpack_header(&frame0)?;
    Ok(InspectResult {
        stream: stream_info,
        header: HeaderInfo::from(&header),
        stego_mode: None,
        encrypted: None,
        compression: None,
        stored_size: None,
        is_text: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn stream_audio_frames<W: Write>(
    mut writer: W,
    input_path: &Path,
    file_size: u64,
    v_frame_bytes: usize,
    a_frame_bytes: usize,
    header_len: usize,
    total_frames: u64,
    abort: &AtomicBool,
    cancel: Option<&CancelToken>,
    bytes_done: &AtomicU64,
) -> Result<u64> {
    let first_v_payload_cap = v_frame_bytes - header_len;
    let frame_cap = (a_frame_bytes + v_frame_bytes) as u64;
    let frame0_cap = (a_frame_bytes + first_v_payload_cap) as u64;

    let mut src = File::open(input_path)?;
    let mut a_buf = vec![0u8; a_frame_bytes];
    let mut audio_payload_bytes = 0u64;

    for frame_idx in 0..total_frames {
        check_cancel(cancel)?;
        if abort.load(Ordering::Acquire) {
            return Err(CoreError::ProcessFailed(
                "Audio pipe writer aborted".to_string(),
            ));
        }

        let offset = if frame_idx == 0 {
            0
        } else {
            frame0_cap + (frame_idx - 1) * frame_cap
        };

        a_buf.fill(0);
        if offset < file_size {
            src.seek(SeekFrom::Start(offset))?;
            let to_read = ((file_size - offset) as usize).min(a_frame_bytes);
            let n = read_exact_or_eof(&mut src, &mut a_buf[..to_read])?;
            audio_payload_bytes += n as u64;
            bytes_done.fetch_add(n as u64, Ordering::Relaxed);
        }

        if let Err(e) = writer.write_all(&a_buf) {
            abort.store(true, Ordering::Release);
            return Err(CoreError::Io(e));
        }
    }

    if let Err(e) = writer.flush() {
        abort.store(true, Ordering::Release);
        return Err(CoreError::Io(e));
    }
    Ok(audio_payload_bytes)
}

#[allow(clippy::too_many_arguments)]
fn stream_video_frames<W: Write>(
    mut writer: W,
    input_path: &Path,
    file_size: u64,
    header: &[u8],
    v_frame_bytes: usize,
    a_frame_bytes: usize,
    total_frames: u64,
    abort: &AtomicBool,
    cancel: Option<&CancelToken>,
    bytes_done: &AtomicU64,
    t0: Instant,
    progress_cb: Option<&ProgressCb>,
) -> Result<u64> {
    let header_len = header.len();
    let first_v_payload_cap = v_frame_bytes - header_len;
    let frame_cap = (a_frame_bytes + v_frame_bytes) as u64;
    let frame0_cap = (a_frame_bytes + first_v_payload_cap) as u64;

    let mut src = File::open(input_path)?;
    let mut v_buf = vec![0u8; v_frame_bytes];
    let mut video_payload_bytes = 0u64;
    let t_enc = Instant::now();
    let mut last_emit = Instant::now();

    for frame_idx in 0..total_frames {
        check_cancel(cancel)?;
        if abort.load(Ordering::Acquire) {
            return Err(CoreError::ProcessFailed(
                "Video pipe writer aborted".to_string(),
            ));
        }

        v_buf.fill(0);
        if frame_idx == 0 {
            v_buf[..header_len].copy_from_slice(header);
            let offset = a_frame_bytes as u64;
            if offset < file_size {
                src.seek(SeekFrom::Start(offset))?;
                let to_read = ((file_size - offset) as usize).min(first_v_payload_cap);
                let n = read_exact_or_eof(&mut src, &mut v_buf[header_len..header_len + to_read])?;
                video_payload_bytes += n as u64;
                bytes_done.fetch_add(n as u64, Ordering::Relaxed);
            }
        } else {
            let offset = frame0_cap + (frame_idx - 1) * frame_cap + a_frame_bytes as u64;
            if offset < file_size {
                src.seek(SeekFrom::Start(offset))?;
                let to_read = ((file_size - offset) as usize).min(v_frame_bytes);
                let n = read_exact_or_eof(&mut src, &mut v_buf[..to_read])?;
                video_payload_bytes += n as u64;
                bytes_done.fetch_add(n as u64, Ordering::Relaxed);
            }
        }

        if let Err(e) = writer.write_all(&v_buf) {
            abort.store(true, Ordering::Release);
            return Err(CoreError::Io(e));
        }

        let frames_now = frame_idx + 1;
        if progress_cb.is_some()
            && (frame_idx == 0
                || frames_now >= total_frames
                || last_emit.elapsed().as_millis() >= 100)
        {
            last_emit = Instant::now();
            let done = bytes_done.load(Ordering::Relaxed).min(file_size);
            let elapsed = t0.elapsed().as_secs_f64();
            let enc_elapsed = t_enc.elapsed().as_secs_f64().max(1e-6);
            let frac = if file_size > 0 {
                (done as f64 / file_size as f64).min(1.0)
            } else {
                1.0
            };
            let pct = 10.0 + 85.0 * frac;
            emit_progress(
                progress_cb,
                ProgressEvent {
                    phase: "encoding".to_string(),
                    message: format!("Encoding frame {frames_now}/{total_frames}"),
                    percent: Some(round1(pct)),
                    frame: Some(frames_now as usize),
                    total_frames: Some(total_frames as usize),
                    bytes_done: Some(done),
                    total_bytes: Some(file_size),
                    elapsed_sec: Some(round3(elapsed)),
                    throughput_bytes_per_sec: Some(round1(done as f64 / enc_elapsed)),
                },
            );
        }
    }

    if let Err(e) = writer.flush() {
        abort.store(true, Ordering::Release);
        return Err(CoreError::Io(e));
    }
    Ok(video_payload_bytes)
}

#[cfg(unix)]
struct UnixPipePair {
    vr_file: File,
    vw_file: File,
    ar_file: File,
    aw_file: File,
    vr_fd: i32,
    ar_fd: i32,
}

#[cfg(unix)]
fn create_unix_pipes() -> std::io::Result<UnixPipePair> {
    use std::os::fd::FromRawFd;

    let mut vfds = [0i32; 2];
    if unsafe { libc::pipe(vfds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let vr_file = unsafe { File::from_raw_fd(vfds[0]) };
    let vw_file = unsafe { File::from_raw_fd(vfds[1]) };

    let mut afds = [0i32; 2];
    if unsafe { libc::pipe(afds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ar_file = unsafe { File::from_raw_fd(afds[0]) };
    let aw_file = unsafe { File::from_raw_fd(afds[1]) };

    for &fd in &[vfds[0], vfds[1], afds[0], afds[1]] {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }

    Ok(UnixPipePair {
        vr_file,
        vw_file,
        ar_file,
        aw_file,
        vr_fd: vfds[0],
        ar_fd: afds[0],
    })
}

#[cfg(windows)]
mod win_pipe {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED,
        HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        WriteFile, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_OUTBOUND, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, OpenProcess, ResetEvent, WaitForSingleObject,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    use crate::error::{CoreError, Result};
    use crate::progress::{check_cancel, CancelToken};

    static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

    unsafe fn cancel_and_wait_overlapped(handle: HANDLE, ov: &OVERLAPPED) {
        CancelIoEx(handle, ov);
        let mut transferred = 0u32;
        let _ = GetOverlappedResult(handle, ov, &mut transferred, 1);
    }

    pub struct WinNamedPipeServer {
        pub pipe_name: String,
        handle: HANDLE,
        event: HANDLE,
    }

    unsafe impl Send for WinNamedPipeServer {}

    impl WinNamedPipeServer {
        pub fn create() -> io::Result<Self> {
            let pid = std::process::id();
            let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
            let pipe_name = format!(r"\\.\pipe\videoencode_audio_{pid}_{seq}");
            let wide: Vec<u16> = OsStr::new(&pipe_name)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_OUTBOUND | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    1024 * 1024,
                    1024 * 1024,
                    0,
                    ptr::null(),
                )
            };
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return Err(io::Error::last_os_error());
            }

            let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if event.is_null() {
                let err = io::Error::last_os_error();
                unsafe { CloseHandle(handle) };
                return Err(err);
            }

            Ok(Self {
                pipe_name,
                handle,
                event,
            })
        }

        pub fn wait_for_client(
            &self,
            ffmpeg_pid: u32,
            abort: &AtomicBool,
            cancel: Option<&CancelToken>,
        ) -> Result<()> {
            unsafe {
                ResetEvent(self.event);
            }
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.event;

            let ok = unsafe { ConnectNamedPipe(self.handle, &mut ov) };
            if ok != 0 {
                return Ok(());
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_CONNECTED {
                return Ok(());
            }
            if err != ERROR_IO_PENDING {
                return Err(CoreError::Io(io::Error::from_raw_os_error(err as i32)));
            }

            let proc_handle = if ffmpeg_pid != 0 {
                unsafe { OpenProcess(SYNCHRONIZE, 0, ffmpeg_pid) }
            } else {
                ptr::null_mut()
            };

            let res = loop {
                if let Err(e) = check_cancel(cancel) {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    break Err(e);
                }
                if abort.load(Ordering::Acquire) {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    break Err(CoreError::ProcessFailed(
                        "Audio pipe connection aborted".to_string(),
                    ));
                }
                if !proc_handle.is_null()
                    && unsafe { WaitForSingleObject(proc_handle, 0) } == WAIT_OBJECT_0
                {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    break Err(CoreError::ProcessFailed(
                        "ffmpeg exited early before opening audio pipe".to_string(),
                    ));
                }

                let wait_res = unsafe { WaitForSingleObject(self.event, 50) };
                if wait_res == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    let ok = unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, 0) };
                    if ok != 0 {
                        break Ok(());
                    }
                    break Err(CoreError::Io(io::Error::last_os_error()));
                } else if wait_res != WAIT_TIMEOUT {
                    let io_err = io::Error::last_os_error();
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    break Err(CoreError::Io(io_err));
                }
            };

            if !proc_handle.is_null() {
                unsafe { CloseHandle(proc_handle) };
            }
            res
        }

        pub fn into_writer(
            self,
            abort: Arc<AtomicBool>,
            cancel: Option<CancelToken>,
        ) -> WinNamedPipeWriter {
            let writer = WinNamedPipeWriter {
                handle: self.handle,
                event: self.event,
                abort,
                cancel,
            };
            std::mem::forget(self);
            writer
        }
    }

    impl Drop for WinNamedPipeServer {
        fn drop(&mut self) {
            unsafe {
                if !self.event.is_null() {
                    CloseHandle(self.event);
                }
                if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    pub struct WinNamedPipeWriter {
        handle: HANDLE,
        event: HANDLE,
        abort: Arc<AtomicBool>,
        cancel: Option<CancelToken>,
    }

    unsafe impl Send for WinNamedPipeWriter {}

    impl io::Write for WinNamedPipeWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            unsafe {
                ResetEvent(self.event);
            }
            let to_write = buf.len().min(u32::MAX as usize) as u32;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = self.event;
            let mut written = 0u32;
            let ok =
                unsafe { WriteFile(self.handle, buf.as_ptr(), to_write, &mut written, &mut ov) };
            if ok != 0 {
                return Ok(written as usize);
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let mut transferred = 0u32;
                let res = unsafe { GetOverlappedResult(self.handle, &ov, &mut transferred, 0) };
                if res != 0 {
                    return Ok(transferred as usize);
                }
                let g_err = unsafe { GetLastError() };
                if g_err != ERROR_IO_INCOMPLETE {
                    return Err(io::Error::from_raw_os_error(g_err as i32));
                }
                if self.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Named pipe write cancelled",
                    ));
                }
                if self.abort.load(Ordering::Acquire) {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "Named pipe write aborted",
                    ));
                }
                if Instant::now() >= deadline {
                    unsafe { cancel_and_wait_overlapped(self.handle, &ov) };
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Timed out writing to Windows named pipe",
                    ));
                }
                unsafe { WaitForSingleObject(self.event, 50) };
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for WinNamedPipeWriter {
        fn drop(&mut self) {
            unsafe {
                if !self.event.is_null() {
                    CloseHandle(self.event);
                }
                if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
                    CloseHandle(self.handle);
                }
            }
        }
    }
}

pub fn encode_file(
    input_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    config.validate()?;
    let ffmpeg = require_tool("ffmpeg")?;
    if !input_path.is_file() {
        return Err(CoreError::NotFound(input_path.to_path_buf()));
    }
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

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

    let v_frame_bytes = config.v_frame_bytes() as usize;
    let a_frame_bytes = config.a_frame_bytes() as usize;
    let header = pack_header(
        file_size,
        v_frame_bytes as u64,
        a_frame_bytes as u64,
        &sha256_digest,
        &input_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "payload.bin".to_string()),
        0,
    )?;
    let header_len = header.len();

    let total_frames = calc_total_frames(
        file_size,
        header_len as u64,
        v_frame_bytes as u64,
        a_frame_bytes as u64,
    );
    let abort_flag = Arc::new(AtomicBool::new(false));
    let bytes_done = AtomicU64::new(0);

    #[cfg(unix)]
    let (mut child_guard, stderr, vw_file, aw_file) = {
        use std::os::unix::process::CommandExt;

        let pipes = create_unix_pipes()?;
        let vr_fd = pipes.vr_fd;
        let ar_fd = pipes.ar_fd;

        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pix_fmt", &config.pix_fmt])
            .args(["-s", &format!("{}x{}", config.width, config.height)])
            .args(["-r", &config.fps.to_string()])
            .args(["-i", &format!("pipe:{vr_fd}")])
            .args(["-f", &config.pcm_fmt])
            .args(["-ar", &config.sample_rate.to_string()])
            .args(["-ac", &config.channels.to_string()])
            .args(["-i", &format!("pipe:{ar_fd}")])
            .args(["-c:v", &config.vcodec]);

        if config.vcodec == "ffv1" {
            cmd.args(["-level", "3", "-threads", "0", "-slices", "16"]);
        } else if config.vcodec == "rawvideo" && config.container == "matroska" {
            cmd.args(["-allow_raw_vfw", "1"]);
        }

        cmd.args(["-c:a", &config.acodec])
            .args(["-metadata", &format!("venc_pix_fmt={}", config.pix_fmt)])
            .args(["-metadata", &format!("venc_pcm_fmt={}", config.pcm_fmt)])
            .args(["-metadata", &format!("venc_fps={}", config.fps)])
            .args(["-f", &config.container, "-y"])
            .arg(output_path)
            .stderr(Stdio::piped());

        unsafe {
            cmd.pre_exec(move || {
                for &fd in &[vr_fd, ar_fd] {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        drop(pipes.vr_file);
        drop(pipes.ar_file);

        let mut guard = ChildGuard::new(child, cancel);
        let stderr = guard.child.stderr.take().expect("piped stderr");
        (guard, stderr, pipes.vw_file, pipes.aw_file)
    };

    #[cfg(windows)]
    let (mut child_guard, stderr, stdin, audio_pipe, ffmpeg_pid) = {
        let audio_pipe = win_pipe::WinNamedPipeServer::create()?;
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pix_fmt", &config.pix_fmt])
            .args(["-s", &format!("{}x{}", config.width, config.height)])
            .args(["-r", &config.fps.to_string()])
            .args(["-i", "pipe:0"])
            .args(["-f", &config.pcm_fmt])
            .args(["-ar", &config.sample_rate.to_string()])
            .args(["-ac", &config.channels.to_string()])
            .args(["-i", &audio_pipe.pipe_name])
            .args(["-c:v", &config.vcodec]);

        if config.vcodec == "ffv1" {
            cmd.args(["-level", "3", "-threads", "0", "-slices", "16"]);
        } else if config.vcodec == "rawvideo" && config.container == "matroska" {
            cmd.args(["-allow_raw_vfw", "1"]);
        }

        cmd.args(["-c:a", &config.acodec])
            .args(["-metadata", &format!("venc_pix_fmt={}", config.pix_fmt)])
            .args(["-metadata", &format!("venc_pcm_fmt={}", config.pcm_fmt)])
            .args(["-metadata", &format!("venc_fps={}", config.fps)])
            .args(["-f", &config.container, "-y"])
            .arg(output_path)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped());
        configure_hidden(&mut cmd);

        let child = cmd.spawn()?;
        let ffmpeg_pid = child.id();
        let mut guard = ChildGuard::new(child, cancel);
        let stdin = guard.child.stdin.take().expect("piped stdin");
        let stderr = guard.child.stderr.take().expect("piped stderr");
        (guard, stderr, stdin, audio_pipe, ffmpeg_pid)
    };

    let t_err = thread::spawn(move || {
        let mut stderr = stderr;
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let (a_res, v_res) = thread::scope(|s| {
        #[cfg(unix)]
        let h_a = s.spawn(|| {
            stream_audio_frames(
                aw_file,
                input_path,
                file_size,
                v_frame_bytes,
                a_frame_bytes,
                header_len,
                total_frames,
                &abort_flag,
                cancel,
                &bytes_done,
            )
        });

        #[cfg(windows)]
        let h_a = {
            let abort_a = Arc::clone(&abort_flag);
            let cancel_a = cancel.cloned();
            let bytes_ref = &bytes_done;
            s.spawn(move || {
                audio_pipe
                    .wait_for_client(ffmpeg_pid, &abort_a, cancel_a.as_ref())
                    .map_err(|e| {
                        abort_a.store(true, Ordering::Release);
                        e
                    })?;
                let writer = audio_pipe.into_writer(Arc::clone(&abort_a), cancel_a.clone());
                stream_audio_frames(
                    writer,
                    input_path,
                    file_size,
                    v_frame_bytes,
                    a_frame_bytes,
                    header_len,
                    total_frames,
                    &abort_a,
                    cancel_a.as_ref(),
                    bytes_ref,
                )
            })
        };

        #[cfg(unix)]
        let v_writer = vw_file;
        #[cfg(windows)]
        let v_writer = stdin;

        let h_v = s.spawn(|| {
            stream_video_frames(
                v_writer,
                input_path,
                file_size,
                &header,
                v_frame_bytes,
                a_frame_bytes,
                total_frames,
                &abort_flag,
                cancel,
                &bytes_done,
                t0,
                progress_cb,
            )
        });

        let a_res = h_a.join().unwrap_or_else(|_| {
            Err(CoreError::ProcessFailed(
                "Audio stream thread panicked".to_string(),
            ))
        });
        let v_res = h_v.join().unwrap_or_else(|_| {
            Err(CoreError::ProcessFailed(
                "Video stream thread panicked".to_string(),
            ))
        });
        (a_res, v_res)
    });

    if a_res.is_ok() && v_res.is_ok() {
        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "finalizing".to_string(),
                message: "Finalizing container...".to_string(),
                percent: Some(98.0),
                frame: Some(total_frames as usize),
                total_frames: Some(total_frames as usize),
                bytes_done: Some(file_size),
                total_bytes: Some(file_size),
                elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                throughput_bytes_per_sec: None,
            },
        );
    } else {
        abort_flag.store(true, Ordering::Release);
        child_guard.terminate_and_wait();
    }

    let status = child_guard.wait()?;
    let stderr_bytes = t_err.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    check_cancel(cancel)?;
    let audio_payload_bytes = a_res.map_err(|e| {
        if stderr_text.is_empty() {
            e
        } else {
            CoreError::ProcessFailed(format!(
                "Audio stream error during encode: {e}\n{stderr_text}"
            ))
        }
    })?;
    let video_payload_bytes = v_res.map_err(|e| {
        if stderr_text.is_empty() {
            e
        } else {
            CoreError::ProcessFailed(format!(
                "Video stream error during encode: {e}\n{stderr_text}"
            ))
        }
    })?;
    if !status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "ffmpeg encode exited with code {}: {stderr_text}",
            status.code().unwrap_or(-1)
        )));
    }

    let frames = total_frames;
    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = frames as f64 / f64::from(config.fps);

    Ok(EncodeResult {
        input_path: input_path.to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: None,
        input_size: file_size,
        output_size,
        sha256_hex: hex::encode(sha256_digest),
        header_bytes: header_len,
        frames,
        duration_sec,
        video_payload_bytes,
        audio_payload_bytes,
        video_bps: (config.video_bytes_per_sec() * 8) as f64,
        audio_bps: (config.audio_bytes_per_sec() * 8) as f64,
        total_bps: (config.total_bytes_per_sec() * 8) as f64,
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

pub fn decode_file(
    video_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    probe_data: Option<&serde_json::Value>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    check_cancel(cancel)?;
    let ffmpeg = require_tool("ffmpeg")?;

    emit_progress(
        progress_cb,
        ProgressEvent::simple("probing", 2.0, "Probing container streams..."),
    );

    let stream_info = probe_video(video_path, probe_data)?;
    check_cancel(cancel)?;

    let v_frame_bytes = stream_info.v_frame_bytes as usize;
    let a_frame_bytes = stream_info.a_frame_bytes as usize;

    let mut v_cmd = Command::new(&ffmpeg);
    v_cmd
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map",
            "0:v:0",
            "-f",
            "rawvideo",
            "-pix_fmt",
            &stream_info.pix_fmt,
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut v_cmd);

    let mut a_cmd = Command::new(&ffmpeg);
    a_cmd
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map",
            "0:a:0",
            "-f",
            &stream_info.pcm_fmt,
            "-ar",
            &stream_info.sample_rate.to_string(),
            "-ac",
            &stream_info.channels.to_string(),
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut a_cmd);

    let t0 = Instant::now();
    let v_child = v_cmd.spawn()?;
    let mut v_guard = ChildGuard::new(v_child, cancel);
    let a_child = a_cmd.spawn()?;
    let mut a_guard = ChildGuard::new(a_child, cancel);

    let mut v_stdout = v_guard.child.stdout.take().expect("v stdout");
    let mut v_stderr = v_guard.child.stderr.take().expect("v stderr");
    let mut a_stdout = a_guard.child.stdout.take().expect("a stdout");
    let mut a_stderr = a_guard.child.stderr.take().expect("a stderr");

    let v_err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = v_stderr.read_to_end(&mut b);
        b
    });
    let a_err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = a_stderr.read_to_end(&mut b);
        b
    });

    let mut v_buf = vec![0u8; v_frame_bytes];
    let v0_n = read_exact_or_eof(&mut v_stdout, &mut v_buf)?;
    if v0_n < v_frame_bytes {
        drop(v_stdout);
        drop(a_stdout);
        v_guard.terminate_and_wait();
        a_guard.terminate_and_wait();
        let v_err = String::from_utf8_lossy(&v_err_t.join().unwrap_or_default())
            .trim()
            .to_string();
        check_cancel(cancel)?;
        return Err(CoreError::Format(format!(
            "Truncated Frame 0 video: got {v0_n} bytes, expected {v_frame_bytes}. {v_err}"
        )));
    }

    let header = match unpack_header(&v_buf) {
        Ok(h) => h,
        Err(e) => {
            drop(v_stdout);
            drop(a_stdout);
            v_guard.terminate_and_wait();
            a_guard.terminate_and_wait();
            return Err(e);
        }
    };

    if header.v_frame_bytes != v_frame_bytes as u64 {
        drop(v_stdout);
        drop(a_stdout);
        v_guard.terminate_and_wait();
        a_guard.terminate_and_wait();
        return Err(CoreError::Format(format!(
            "Video frame size mismatch: header expects {}, stream provides {v_frame_bytes}",
            header.v_frame_bytes
        )));
    }
    if header.a_frame_bytes != a_frame_bytes as u64 {
        drop(v_stdout);
        drop(a_stdout);
        v_guard.terminate_and_wait();
        a_guard.terminate_and_wait();
        return Err(CoreError::Format(format!(
            "Audio frame size mismatch: header expects {}, stream provides {a_frame_bytes}",
            header.a_frame_bytes
        )));
    }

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
        drop(v_stdout);
        drop(a_stdout);
        v_guard.terminate_and_wait();
        a_guard.terminate_and_wait();
        return Err(CoreError::OverwriteRefused(resolved_out));
    }
    if let Some(parent) = resolved_out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut a_buf = vec![0u8; a_frame_bytes];
    let a0_n = read_exact_or_eof(&mut a_stdout, &mut a_buf)?;
    if a0_n < a_frame_bytes {
        drop(v_stdout);
        drop(a_stdout);
        v_guard.terminate_and_wait();
        a_guard.terminate_and_wait();
        let a_err = String::from_utf8_lossy(&a_err_t.join().unwrap_or_default())
            .trim()
            .to_string();
        check_cancel(cancel)?;
        return Err(CoreError::Format(format!(
            "Truncated Frame 0 audio: got {a0_n} bytes, expected {a_frame_bytes}. {a_err}"
        )));
    }

    let mut hasher = Sha256::new();
    let mut remaining = header.file_size;
    let mut frames_read = 1usize;
    let total_frames = calc_total_frames(
        header.file_size,
        header.header_len as u64,
        v_frame_bytes as u64,
        a_frame_bytes as u64,
    );
    let t_dec = Instant::now();
    let mut last_emit = Instant::now();

    let emit_decode =
        |force_emit: bool, frames_now: usize, rem: u64, last_emit_ref: &mut Instant| {
            if progress_cb.is_none() {
                return;
            }
            if !force_emit && last_emit_ref.elapsed().as_millis() < 100 {
                return;
            }
            *last_emit_ref = Instant::now();
            let bytes_done = header.file_size - rem;
            let elapsed = t0.elapsed().as_secs_f64();
            let dec_elapsed = t_dec.elapsed().as_secs_f64().max(1e-6);
            let frac = if header.file_size > 0 {
                (bytes_done as f64 / header.file_size as f64).min(1.0)
            } else {
                1.0
            };
            let pct = 5.0 + 90.0 * frac;
            emit_progress(
                progress_cb,
                ProgressEvent {
                    phase: "decoding".to_string(),
                    message: format!("Decoding frame {frames_now}/{total_frames}"),
                    percent: Some(round1(pct)),
                    frame: Some(frames_now),
                    total_frames: Some(total_frames as usize),
                    bytes_done: Some(bytes_done),
                    total_bytes: Some(header.file_size),
                    elapsed_sec: Some(round3(elapsed)),
                    throughput_bytes_per_sec: Some(round1(bytes_done as f64 / dec_elapsed)),
                },
            );
        };

    let decode_res: Result<()> = (|| {
        let file = File::create(&resolved_out)?;
        let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);

        if remaining > 0 {
            let take_a = (remaining as usize).min(a_frame_bytes);
            writer.write_all(&a_buf[..take_a])?;
            hasher.update(&a_buf[..take_a]);
            remaining -= take_a as u64;
        }

        if remaining > 0 {
            let v_payload_cap = v_frame_bytes - header.header_len;
            let take_v = (remaining as usize).min(v_payload_cap);
            let slice = &v_buf[header.header_len..header.header_len + take_v];
            writer.write_all(slice)?;
            hasher.update(slice);
            remaining -= take_v as u64;
        }

        emit_decode(true, frames_read, remaining, &mut last_emit);

        while remaining > 0 {
            check_cancel(cancel)?;
            let a_n = read_exact_or_eof(&mut a_stdout, &mut a_buf)?;
            if a_n < a_frame_bytes {
                check_cancel(cancel)?;
                return Err(CoreError::Format(format!(
                    "Unexpected EOF in audio stream at frame {frames_read}: got {a_n} bytes, expected {a_frame_bytes}"
                )));
            }
            let v_n = read_exact_or_eof(&mut v_stdout, &mut v_buf)?;
            if v_n < v_frame_bytes {
                check_cancel(cancel)?;
                return Err(CoreError::Format(format!(
                    "Unexpected EOF in video stream at frame {frames_read}: got {v_n} bytes, expected {v_frame_bytes}"
                )));
            }
            frames_read += 1;

            let take_a = (remaining as usize).min(a_frame_bytes);
            writer.write_all(&a_buf[..take_a])?;
            hasher.update(&a_buf[..take_a]);
            remaining -= take_a as u64;

            if remaining > 0 {
                let take_v = (remaining as usize).min(v_frame_bytes);
                writer.write_all(&v_buf[..take_v])?;
                hasher.update(&v_buf[..take_v]);
                remaining -= take_v as u64;
            }

            emit_decode(remaining == 0, frames_read, remaining, &mut last_emit);
        }

        writer.flush()?;
        drop(writer);

        emit_progress(
            progress_cb,
            ProgressEvent {
                phase: "verifying".to_string(),
                message: "Verifying SHA-256...".to_string(),
                percent: Some(98.0),
                frame: Some(frames_read),
                total_frames: Some(total_frames as usize),
                bytes_done: Some(header.file_size),
                total_bytes: Some(header.file_size),
                elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                throughput_bytes_per_sec: None,
            },
        );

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

    drop(v_stdout);
    drop(a_stdout);
    v_guard.terminate_and_wait();
    a_guard.terminate_and_wait();
    let _ = v_err_t.join();
    let _ = a_err_t.join();

    if decode_res.is_err() {
        let _ = fs::remove_file(&resolved_out);
    }
    decode_res?;

    let elapsed = t0.elapsed().as_secs_f64();
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: resolved_out.to_string_lossy().into_owned(),
        file_size: header.file_size,
        sha256_hex: header.sha256_hex(),
        frames_read,
        elapsed_sec: elapsed,
        filename: header.filename,
        stream: stream_info,
        rs_corrected_bytes: None,
        duplicate_frames_skipped: None,
        corrupt_frames_skipped: None,
        stego_mode: None,
        encrypted: None,
        compression: None,
        stored_size: None,
        is_text: None,
        text_preview: None,
    })
}

pub fn terminate_raw_child(child: &mut Child) {
    terminate_child(child);
}

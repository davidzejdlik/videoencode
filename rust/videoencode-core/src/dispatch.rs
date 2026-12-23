use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::presets::{calculate_capacity, CapacityResult, EncodeConfig};
use crate::progress::{check_cancel, CancelToken, ChildGuard, ProgressCb};
use crate::raw_codec::{
    decode_file, encode_file, inspect_video, is_raw_from_probe, parse_basic_video_from_probe,
    read_exact_or_eof, run_ffprobe_json, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::stego_audio::{decode_audio_video, encode_audio_file, inspect_audio_video};
use crate::stego_chroma::{
    decode_chroma_video, encode_chroma_file, inspect_chroma_video, stream_info_chroma,
    ChromaStreamAccumulator,
};
use crate::stego_dsss::{
    decode_dsss_video, encode_dsss_file, inspect_dsss_video, stream_info_dsss,
    DsssStreamAccumulator,
};
use crate::stego_dwt_svd::{
    decode_dwt_svd_video, encode_dwt_svd_file, inspect_dwt_svd_video, stream_info_dwt_svd,
    DwtSvdStreamAccumulator,
};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, generate_keyfile, sanitize_output_filename,
    unpack_envelope,
};
use crate::stego_iss::{
    decode_iss_video, encode_iss_file, inspect_iss_video, stream_info_iss, IssStreamAccumulator,
};
use crate::stego_jnd::{
    decode_jnd_video, encode_jnd_file, inspect_jnd_video, stream_info_jnd, JndStreamAccumulator,
};
use crate::stego_jnd_wp::{
    decode_jnd_wp_video, encode_jnd_wp_file, inspect_jnd_wp_video, stream_info_jnd_wp,
    JndWpStreamAccumulator,
};
use crate::stego_neural::{
    decode_neural_video, encode_neural_file, inspect_neural_video, neural_ready_for_mode,
};
use crate::stego_qim::{decode_perceptual_video, encode_perceptual_file, inspect_perceptual_video};
use crate::stego_sei::{
    decode_sei_video, encode_sei_file, has_sei_payload, inspect_sei_video, DEFAULT_CHUNK_SIZE,
};
use crate::stego_stdm::{
    decode_stdm_video, encode_stdm_file, inspect_stdm_video, stream_info_stdm,
    StdmStreamAccumulator,
};
use crate::stego_temporal::{
    decode_temporal_video, encode_temporal_file, inspect_temporal_video, stream_info_temporal,
    TemporalStreamAccumulator,
};
use crate::tools::{
    bt709_decode_color_args, build_hwaccel_decode_args, configure_hidden, require_tool,
};
use crate::youtube_codec::{
    decode_youtube_file, detect_youtube_profile, encode_youtube_file, inspect_youtube_video,
};
use crate::youtube_dl::{download_youtube_video, is_url};

#[derive(Debug, Clone)]
pub struct EncodeRequest {
    pub preset: String,
    pub config: EncodeConfig,
    pub input_path: Option<PathBuf>,
    pub output_path: Option<PathBuf>,
    pub cover_path: Option<PathBuf>,
    pub text_data: Option<String>,
    pub password: Option<String>,
    pub keyfile: Option<PathBuf>,
    pub repeats: usize,
    pub crf: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct DecodeRequest {
    pub source: String,
    pub output_path: Option<PathBuf>,
    pub force: bool,
    pub password: Option<String>,
    pub keyfile: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeygenResult {
    pub keyfile_path: String,
}

fn normalize_secret(
    password: Option<&str>,
    keyfile: Option<&Path>,
) -> Result<(Option<String>, Option<PathBuf>)> {
    let pw = password.filter(|p| !p.is_empty()).map(ToString::to_string);
    let kf = keyfile.map(Path::to_path_buf);
    if pw.is_some() && kf.is_some() {
        return Err(CoreError::InvalidInput(
            "Specify either --password or --keyfile, not both".to_string(),
        ));
    }
    Ok((pw, kf))
}

pub fn default_encode_output_path(
    config: &EncodeConfig,
    input_path: Option<&Path>,
    cover_path: Option<&Path>,
) -> Result<PathBuf> {
    if config.is_stego() {
        let cover = cover_path.ok_or_else(|| {
            CoreError::InvalidInput("Cover video path is required for stego presets".to_string())
        })?;
        let stem = cover
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("cover");
        let name = format!("{stem}_stego.mp4");
        Ok(match cover.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(name),
            _ => PathBuf::from(name),
        })
    } else {
        let in_p = input_path
            .ok_or_else(|| CoreError::InvalidInput("Missing input file path".to_string()))?;
        let fname = in_p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("output");
        let out_name = format!("{fname}{}", config.extension());
        Ok(match in_p.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(out_name),
            _ => PathBuf::from(out_name),
        })
    }
}

pub fn encode(
    req: EncodeRequest,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    check_cancel(cancel)?;
    req.config.validate()?;

    if req.config.is_stego() {
        let cover = req.cover_path.as_deref().ok_or_else(|| {
            CoreError::InvalidInput(format!(
                "Preset {:?} requires --cover <video_file>",
                req.preset
            ))
        })?;
        if req.text_data.is_none() && req.input_path.is_none() {
            return Err(CoreError::InvalidInput(
                "Provide either an input file path or --text <message>".to_string(),
            ));
        }
        if req.text_data.is_some() && req.input_path.is_some() {
            return Err(CoreError::InvalidInput(
                "Specify either an input file path or --text, not both".to_string(),
            ));
        }
        let (pw, kf) = normalize_secret(req.password.as_deref(), req.keyfile.as_deref())?;
        let out_path = match req.output_path {
            Some(p) => p,
            None => {
                default_encode_output_path(&req.config, req.input_path.as_deref(), Some(cover))?
            }
        };

        match req.config.mode.as_str() {
            "stego-sei" => encode_sei_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                DEFAULT_CHUNK_SIZE,
                cancel,
                progress_cb,
            ),
            "stego-dsss" => encode_dsss_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-jnd" => encode_jnd_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-chroma" => encode_chroma_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-temporal" => encode_temporal_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-stdm" => encode_stdm_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-jnd-wp" => encode_jnd_wp_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-dwt-svd" => encode_dwt_svd_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-iss" => encode_iss_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-videoseal" | "stego-pixelseal" => encode_neural_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.crf,
                cancel,
                progress_cb,
            ),
            "stego-audio" => encode_audio_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                cancel,
                progress_cb,
            ),
            _ => encode_perceptual_file(
                req.input_path.as_deref(),
                cover,
                &out_path,
                &req.config,
                req.text_data.as_deref(),
                None,
                pw.as_deref(),
                kf.as_deref(),
                req.repeats,
                req.crf,
                cancel,
                progress_cb,
            ),
        }
    } else {
        let in_path = req
            .input_path
            .as_deref()
            .ok_or_else(|| CoreError::InvalidInput("Missing input file path".to_string()))?;
        let out_path = match req.output_path {
            Some(p) => p,
            None => default_encode_output_path(&req.config, Some(in_path), None)?,
        };
        if req.config.mode == "youtube" {
            encode_youtube_file(in_path, &out_path, &req.config, cancel, progress_cb)
        } else {
            encode_file(in_path, &out_path, &req.config, cancel, progress_cb)
        }
    }
}

struct StreamingHit {
    mode: &'static str,
    blob: Vec<u8>,
    stream: StreamInfo,
    v_frame_bytes: u64,
    frames_read: usize,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

/// Single-pass streaming fan-out across all 8 Tier 1 pooled DSP decoders using O(1) frame RAM.
fn scan_dsp_streaming_single_pass(
    local_path: &Path,
    info: &BasicProbeInfo,
    password: Option<&str>,
    keyfile: Option<&Path>,
    cancel: Option<&CancelToken>,
) -> Result<Option<StreamingHit>> {
    let ffmpeg = require_tool("ffmpeg")?;
    let seed = derive_channel_seed(password, keyfile)?;
    let (w, h) = (info.width, info.height);
    let y_size = (w as usize) * (h as usize);
    let uv_plane_size = ((w as usize) / 2) * ((h as usize) / 2);
    let frame_size = y_size + uv_plane_size * 2;

    let mut dsss = DsssStreamAccumulator::new(w, h, &seed);
    let mut jnd = JndStreamAccumulator::new(w, h, &seed);
    let mut chroma = ChromaStreamAccumulator::new(w, h, &seed);
    let mut temporal = TemporalStreamAccumulator::new(w, h, &seed);
    let mut stdm = StdmStreamAccumulator::new(w, h, &seed);
    let mut jnd_wp = JndWpStreamAccumulator::new(w, h, &seed);
    let mut dwt_svd = DwtSvdStreamAccumulator::new(w, h, &seed);
    let mut iss = IssStreamAccumulator::new(w, h, &seed);

    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(local_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let mut guard = ChildGuard::new(cmd.spawn()?, cancel);
    let mut stdout = guard.child.stdout.take().expect("fanout stdout");
    let mut stderr = guard.child.stderr.take().expect("fanout stderr");
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });

    let mut buf = vec![0u8; frame_size];
    let mut frames_read = 0usize;
    let mut hit: Option<StreamingHit> = None;

    loop {
        check_cancel(cancel)?;
        if read_exact_or_eof(&mut stdout, &mut buf)? < frame_size {
            break;
        }
        frames_read += 1;
        let y = &buf[..y_size];
        let cb = &buf[y_size..y_size + uv_plane_size];
        let cr = &buf[y_size + uv_plane_size..];

        if let Some(ref mut a) = jnd {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_jnd(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-jnd",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = chroma {
            a.push_yuv(y, cb, cr);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_chroma(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-chroma",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = dsss {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_dsss(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-dsss",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = temporal {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_temporal(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-temporal",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = stdm {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_stdm(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-stdm",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = jnd_wp {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_jnd_wp(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-jnd-wp",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = dwt_svd {
            a.push_yuv(y, cb, cr);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_dwt_svd(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-dwt-svd",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
        if let Some(ref mut a) = iss {
            a.push_y(y);
            if a.is_complete() {
                if let Some((blob, geom, fx, dp, cp)) = a.finalize_blob() {
                    let si = stream_info_iss(info, &geom);
                    hit = Some(StreamingHit {
                        mode: "stego-iss",
                        blob,
                        v_frame_bytes: si.v_frame_bytes,
                        stream: si,
                        frames_read,
                        rs_fixed: fx,
                        dupes: dp,
                        corrupt: cp,
                    });
                    break;
                }
            }
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    Ok(hit)
}

#[allow(clippy::too_many_arguments)]
fn decode_with_preset_hint(
    hint: &str,
    local_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    info: BasicProbeInfo,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    match hint {
        "stego-sei" => decode_sei_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-high" | "stego-balanced" | "stego-robust" | "stego-stealth" | "stego-perceptual" => {
            decode_perceptual_video(
                local_path,
                output_path,
                force,
                password,
                keyfile,
                Some(info),
                cancel,
                progress_cb,
            )
        }
        "stego-dsss" => decode_dsss_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-jnd" => decode_jnd_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-chroma" => decode_chroma_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-temporal" => decode_temporal_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-stdm" => decode_stdm_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-jnd-wp" => decode_jnd_wp_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-dwt-svd" => decode_dwt_svd_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-iss" => decode_iss_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-videoseal" | "stego-pixelseal" => decode_neural_video(
            local_path,
            hint,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "stego-audio" => decode_audio_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        ),
        "youtube" | "youtube-4k" | "youtube-safe" => decode_youtube_file(
            local_path,
            output_path,
            force,
            Some(info),
            cancel,
            progress_cb,
        ),
        _ => decode_any_local(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            None,
            cancel,
            progress_cb,
        ),
    }
}

fn inspect_with_preset_hint(
    hint: &str,
    local_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    info: BasicProbeInfo,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    match hint {
        "stego-sei" => inspect_sei_video(local_path, password, keyfile, Some(info), cancel),
        "stego-high" | "stego-balanced" | "stego-robust" | "stego-stealth" | "stego-perceptual" => {
            inspect_perceptual_video(local_path, password, keyfile, Some(info), cancel)
        }
        "stego-dsss" => inspect_dsss_video(local_path, password, keyfile, Some(info), cancel),
        "stego-jnd" => inspect_jnd_video(local_path, password, keyfile, Some(info), cancel),
        "stego-chroma" => inspect_chroma_video(local_path, password, keyfile, Some(info), cancel),
        "stego-temporal" => {
            inspect_temporal_video(local_path, password, keyfile, Some(info), cancel)
        }
        "stego-stdm" => inspect_stdm_video(local_path, password, keyfile, Some(info), cancel),
        "stego-jnd-wp" => inspect_jnd_wp_video(local_path, password, keyfile, Some(info), cancel),
        "stego-dwt-svd" => inspect_dwt_svd_video(local_path, password, keyfile, Some(info), cancel),
        "stego-iss" => inspect_iss_video(local_path, password, keyfile, Some(info), cancel),
        "stego-videoseal" | "stego-pixelseal" => {
            inspect_neural_video(local_path, hint, password, keyfile, Some(info), cancel)
        }
        "stego-audio" => inspect_audio_video(local_path, password, keyfile, Some(info), cancel),
        "youtube" | "youtube-4k" | "youtube-safe" => {
            inspect_youtube_video(local_path, Some(info), cancel)
        }
        _ => inspect_any_local(local_path, password, keyfile, None, cancel),
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_any_local(
    local_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    preset_hint: Option<&str>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    let t0 = Instant::now();
    check_cancel(cancel)?;
    let probe_json = run_ffprobe_json(local_path)?;
    let info = parse_basic_video_from_probe(local_path, &probe_json)?;

    if let Some(hint) = preset_hint {
        return decode_with_preset_hint(
            hint,
            local_path,
            output_path,
            force,
            password,
            keyfile,
            info,
            cancel,
            progress_cb,
        );
    }

    // 1. Raw / FFV1 container
    if is_raw_from_probe(&probe_json) {
        return decode_file(
            local_path,
            output_path,
            force,
            Some(&probe_json),
            cancel,
            progress_cb,
        );
    }

    // 2. SEI bitstream stego
    if (info.vcodec == "h264" || info.vcodec == "hevc")
        && has_sei_payload(local_path, Some(info.clone()))
    {
        return decode_sei_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info),
            cancel,
            progress_cb,
        );
    }

    // 3. Fast 1-frame check for unencrypted YouTube luma-block videos
    if password.is_none()
        && keyfile.is_none()
        && detect_youtube_profile(local_path, 1, Some(info.clone()), cancel).is_ok()
    {
        return decode_youtube_file(
            local_path,
            output_path,
            force,
            Some(info),
            cancel,
            progress_cb,
        );
    }

    // 4. Perceptual QIM stego (fail fast on AuthError / Cancelled / OverwriteRefused)
    let first_err = match decode_perceptual_video(
        local_path,
        output_path,
        force,
        password,
        keyfile,
        Some(info.clone()),
        cancel,
        progress_cb,
    ) {
        Ok(res) => return Ok(res),
        Err(e) if !e.is_decode_probe_miss() => return Err(e),
        Err(e) => e,
    };

    // 5. Single-pass streaming fan-out across all 8 Tier 1 DSP modes
    if let Some(hit) = scan_dsp_streaming_single_pass(local_path, &info, password, keyfile, cancel)?
    {
        let env = unpack_envelope(&hit.blob, password, keyfile)?;
        let default_name = if env.is_text {
            "message.txt"
        } else {
            "extracted.bin"
        };
        let safe_name = sanitize_output_filename(&env.filename, default_name);
        let dest = match output_path {
            Some(p) if p.is_dir() => p.join(&safe_name),
            Some(p) => p.to_path_buf(),
            None => std::env::current_dir()?.join(&safe_name),
        };
        atomic_write_bytes(&dest, &env.payload, force)?;
        let text_preview = if env.is_text {
            Some(String::from_utf8_lossy(&env.payload[..env.payload.len().min(512)]).into_owned())
        } else {
            None
        };
        return Ok(DecodeResult {
            video_path: local_path.to_string_lossy().into_owned(),
            output_path: dest.to_string_lossy().into_owned(),
            file_size: env.orig_size,
            sha256_hex: env.sha256_hex(),
            frames_read: hit.frames_read,
            elapsed_sec: t0.elapsed().as_secs_f64(),
            filename: safe_name,
            stream: hit.stream,
            rs_corrected_bytes: Some(hit.rs_fixed),
            duplicate_frames_skipped: Some(hit.dupes),
            corrupt_frames_skipped: Some(hit.corrupt),
            stego_mode: Some(hit.mode.to_string()),
            encrypted: Some(env.is_encrypted),
            compression: Some(env.compression),
            stored_size: Some(env.stored_size),
            is_text: Some(env.is_text),
            text_preview,
        });
    }

    // 6. Audio-track FFT steganography
    if !info.acodec.is_empty() {
        match decode_audio_video(
            local_path,
            output_path,
            force,
            password,
            keyfile,
            Some(info.clone()),
            cancel,
            progress_cb,
        ) {
            Ok(res) => return Ok(res),
            Err(e) if !e.is_decode_probe_miss() => return Err(e),
            Err(_) => {}
        }
    }

    // 7. Tier 2 neural fallback (only when weights + PyTorch runtime are locally present)
    for mode in ["stego-videoseal", "stego-pixelseal"] {
        if neural_ready_for_mode(mode) {
            match decode_neural_video(
                local_path,
                mode,
                output_path,
                force,
                password,
                keyfile,
                Some(info.clone()),
                cancel,
                progress_cb,
            ) {
                Ok(res) => return Ok(res),
                Err(e) if !e.is_decode_probe_miss() => return Err(e),
                Err(_) => {}
            }
        }
    }

    // 8. Synthetic YouTube fallback
    match decode_youtube_file(
        local_path,
        output_path,
        force,
        Some(info),
        cancel,
        progress_cb,
    ) {
        Ok(res) => Ok(res),
        Err(yt_err) if !yt_err.is_decode_probe_miss() => Err(yt_err),
        Err(_) => Err(first_err),
    }
}

fn inspect_any_local(
    local_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    preset_hint: Option<&str>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    check_cancel(cancel)?;
    let probe_json = run_ffprobe_json(local_path)?;
    let info = parse_basic_video_from_probe(local_path, &probe_json)?;

    if let Some(hint) = preset_hint {
        return inspect_with_preset_hint(hint, local_path, password, keyfile, info, cancel);
    }

    if is_raw_from_probe(&probe_json) {
        return inspect_video(local_path, Some(&probe_json), cancel);
    }
    if (info.vcodec == "h264" || info.vcodec == "hevc")
        && has_sei_payload(local_path, Some(info.clone()))
    {
        return inspect_sei_video(local_path, password, keyfile, Some(info), cancel);
    }
    if password.is_none()
        && keyfile.is_none()
        && detect_youtube_profile(local_path, 1, Some(info.clone()), cancel).is_ok()
    {
        return inspect_youtube_video(local_path, Some(info), cancel);
    }

    let first_err =
        match inspect_perceptual_video(local_path, password, keyfile, Some(info.clone()), cancel) {
            Ok(res) => return Ok(res),
            Err(e) if !e.is_decode_probe_miss() => return Err(e),
            Err(e) => e,
        };

    if let Some(hit) = scan_dsp_streaming_single_pass(local_path, &info, password, keyfile, cancel)?
    {
        let env = unpack_envelope(&hit.blob, password, keyfile)?;
        return Ok(InspectResult {
            stream: hit.stream,
            header: HeaderInfo {
                version: 1,
                flags: u16::from(env.flags),
                file_size: env.orig_size,
                v_frame_bytes: hit.v_frame_bytes,
                a_frame_bytes: 0,
                sha256_hex: env.sha256_hex(),
                filename: env.filename,
                header_len: 0,
            },
            stego_mode: Some(hit.mode.to_string()),
            encrypted: Some(env.is_encrypted),
            compression: Some(env.compression),
            stored_size: Some(env.stored_size),
            is_text: Some(env.is_text),
        });
    }

    if !info.acodec.is_empty() {
        match inspect_audio_video(local_path, password, keyfile, Some(info.clone()), cancel) {
            Ok(res) => return Ok(res),
            Err(e) if !e.is_decode_probe_miss() => return Err(e),
            Err(_) => {}
        }
    }

    for mode in ["stego-videoseal", "stego-pixelseal"] {
        if neural_ready_for_mode(mode) {
            match inspect_neural_video(
                local_path,
                mode,
                password,
                keyfile,
                Some(info.clone()),
                cancel,
            ) {
                Ok(res) => return Ok(res),
                Err(e) if !e.is_decode_probe_miss() => return Err(e),
                Err(_) => {}
            }
        }
    }

    match inspect_youtube_video(local_path, Some(info), cancel) {
        Ok(res) => Ok(res),
        Err(yt_err) if !yt_err.is_decode_probe_miss() => Err(yt_err),
        Err(_) => Err(first_err),
    }
}

pub fn decode(
    req: DecodeRequest,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    decode_with_hint(req, None, cancel, progress_cb)
}

pub fn decode_with_hint(
    req: DecodeRequest,
    preset_hint: Option<&str>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    check_cancel(cancel)?;
    let (pw, kf) = normalize_secret(req.password.as_deref(), req.keyfile.as_deref())?;
    if is_url(&req.source) {
        let td = tempfile::Builder::new()
            .prefix("videoencode_yt_")
            .tempdir()?;
        let (downloaded, _) = download_youtube_video(&req.source, td.path(), cancel, progress_cb)?;
        let mut res = decode_any_local(
            &downloaded,
            req.output_path.as_deref(),
            req.force,
            pw.as_deref(),
            kf.as_deref(),
            preset_hint,
            cancel,
            progress_cb,
        )?;
        res.video_path = req.source.clone();
        res.stream.video_path = req.source;
        Ok(res)
    } else {
        decode_any_local(
            Path::new(&req.source),
            req.output_path.as_deref(),
            req.force,
            pw.as_deref(),
            kf.as_deref(),
            preset_hint,
            cancel,
            progress_cb,
        )
    }
}

pub fn inspect(
    source: &str,
    password: Option<&str>,
    keyfile: Option<&Path>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    inspect_with_hint(source, password, keyfile, None, cancel)
}

pub fn inspect_with_hint(
    source: &str,
    password: Option<&str>,
    keyfile: Option<&Path>,
    preset_hint: Option<&str>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    check_cancel(cancel)?;
    let (pw, kf) = normalize_secret(password, keyfile)?;
    if is_url(source) {
        let td = tempfile::Builder::new()
            .prefix("videoencode_yt_")
            .tempdir()?;
        let (downloaded, _) = download_youtube_video(source, td.path(), cancel, None)?;
        let mut res = inspect_any_local(
            &downloaded,
            pw.as_deref(),
            kf.as_deref(),
            preset_hint,
            cancel,
        )?;
        res.stream.video_path = source.to_string();
        Ok(res)
    } else {
        inspect_any_local(
            Path::new(source),
            pw.as_deref(),
            kf.as_deref(),
            preset_hint,
            cancel,
        )
    }
}

pub fn keygen(output_path: &Path, force: bool) -> Result<KeygenResult> {
    let out = generate_keyfile(output_path, force)?;
    Ok(KeygenResult {
        keyfile_path: out.to_string_lossy().into_owned(),
    })
}

pub fn capacity(preset: &str, cfg: &EncodeConfig, duration_sec: f64) -> CapacityResult {
    calculate_capacity(preset, cfg, duration_sec)
}

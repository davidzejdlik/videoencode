use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::presets::{calculate_capacity, CapacityResult, EncodeConfig};
use crate::progress::{check_cancel, CancelToken, ProgressCb};
use crate::raw_codec::{
    decode_file, encode_file, inspect_video, is_raw_from_probe, parse_basic_video_from_probe,
    run_ffprobe_json, DecodeResult, EncodeResult, InspectResult,
};
use crate::stego_envelope::generate_keyfile;
use crate::stego_qim::{decode_perceptual_video, encode_perceptual_file, inspect_perceptual_video};
use crate::stego_sei::{
    decode_sei_video, encode_sei_file, has_sei_payload, inspect_sei_video, DEFAULT_CHUNK_SIZE,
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

        if req.config.mode == "stego-sei" {
            encode_sei_file(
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
            )
        } else {
            encode_perceptual_file(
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
            )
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

fn decode_any_local(
    local_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    check_cancel(cancel)?;
    let probe_json = run_ffprobe_json(local_path)?;
    let info = parse_basic_video_from_probe(local_path, &probe_json)?;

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

    // 2. SEI bitstream stego (fast stream-copy probe)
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

    // 4. Perceptual QIM stego (fail fast on AuthError / Cancelled / MissingTool / OverwriteRefused)
    match decode_perceptual_video(
        local_path,
        output_path,
        force,
        password,
        keyfile,
        Some(info.clone()),
        cancel,
        progress_cb,
    ) {
        Ok(res) => Ok(res),
        Err(qim_err) => {
            if !qim_err.is_decode_probe_miss() {
                return Err(qim_err);
            }
            // 5. Synthetic YouTube luma-block fallback (10 frames for leading black frames)
            match decode_youtube_file(
                local_path,
                output_path,
                force,
                Some(info),
                cancel,
                progress_cb,
            ) {
                Ok(res) => Ok(res),
                Err(yt_err) => {
                    if !yt_err.is_decode_probe_miss() {
                        Err(yt_err)
                    } else {
                        Err(qim_err)
                    }
                }
            }
        }
    }
}

fn inspect_any_local(
    local_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    check_cancel(cancel)?;
    let probe_json = run_ffprobe_json(local_path)?;
    let info = parse_basic_video_from_probe(local_path, &probe_json)?;

    // 1. Raw / FFV1
    if is_raw_from_probe(&probe_json) {
        return inspect_video(local_path, Some(&probe_json), cancel);
    }

    // 2. Stego SEI
    if (info.vcodec == "h264" || info.vcodec == "hevc")
        && has_sei_payload(local_path, Some(info.clone()))
    {
        return inspect_sei_video(local_path, password, keyfile, Some(info), cancel);
    }

    // 3. Fast 1-frame YouTube probe when no secret
    if password.is_none()
        && keyfile.is_none()
        && detect_youtube_profile(local_path, 1, Some(info.clone()), cancel).is_ok()
    {
        return inspect_youtube_video(local_path, Some(info), cancel);
    }

    // 4. Perceptual QIM
    match inspect_perceptual_video(local_path, password, keyfile, Some(info.clone()), cancel) {
        Ok(res) => Ok(res),
        Err(qim_err) => {
            if !qim_err.is_decode_probe_miss() {
                return Err(qim_err);
            }
            // 5. YouTube fallback
            match inspect_youtube_video(local_path, Some(info), cancel) {
                Ok(res) => Ok(res),
                Err(yt_err) => {
                    if !yt_err.is_decode_probe_miss() {
                        Err(yt_err)
                    } else {
                        Err(qim_err)
                    }
                }
            }
        }
    }
}

pub fn decode(
    req: DecodeRequest,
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
    check_cancel(cancel)?;
    let (pw, kf) = normalize_secret(password, keyfile)?;
    if is_url(source) {
        let td = tempfile::Builder::new()
            .prefix("videoencode_yt_")
            .tempdir()?;
        let (downloaded, _) = download_youtube_video(source, td.path(), cancel, None)?;
        let mut res = inspect_any_local(&downloaded, pw.as_deref(), kf.as_deref(), cancel)?;
        res.stream.video_path = source.to_string();
        Ok(res)
    } else {
        inspect_any_local(Path::new(source), pw.as_deref(), kf.as_deref(), cancel)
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

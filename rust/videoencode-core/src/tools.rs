use std::ffi::OsStr;
use std::io;
#[cfg(not(target_os = "macos"))]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "macos"))]
use std::process::Stdio;
use std::process::{Child, Command};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolStatus {
    pub name: String,
    pub available: bool,
    pub path: Option<PathBuf>,
    pub version: Option<String>,
    pub install_hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolsReport {
    pub ffmpeg: ToolStatus,
    pub ffprobe: ToolStatus,
    pub yt_dlp: ToolStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hw_encoder: Option<String>,
}

impl ToolsReport {
    pub fn all_required_available(&self) -> bool {
        self.ffmpeg.available && self.ffprobe.available
    }

    pub fn missing_required_summary(&self) -> Option<String> {
        let mut missing = Vec::new();
        if !self.ffmpeg.available {
            missing.push(format!("ffmpeg ({})", self.ffmpeg.install_hint));
        }
        if !self.ffprobe.available {
            missing.push(format!("ffprobe ({})", self.ffprobe.install_hint));
        }
        if missing.is_empty() {
            None
        } else {
            Some(format!(
                "Missing required tools on PATH: {}",
                missing.join("; ")
            ))
        }
    }
}

pub fn install_hint_for(tool: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        match tool {
            "ffmpeg" | "ffprobe" => {
                "Install FFmpeg via: winget install Gyan.FFmpeg (or choco install ffmpeg) and ensure it is on PATH.".to_string()
            }
            "yt-dlp" => {
                "Install yt-dlp via: winget install yt-dlp.yt-dlp (or choco install yt-dlp) and ensure it is on PATH.".to_string()
            }
            _ => format!("Install '{tool}' and ensure it is on PATH."),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match tool {
            "ffmpeg" | "ffprobe" => "Install FFmpeg via: brew install ffmpeg".to_string(),
            "yt-dlp" => "Install yt-dlp via: brew install yt-dlp".to_string(),
            _ => format!("Install '{tool}' and ensure it is on PATH."),
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        match tool {
            "ffmpeg" | "ffprobe" => {
                "Install FFmpeg via your package manager: sudo apt install ffmpeg (Debian/Ubuntu), sudo dnf install ffmpeg (Fedora), or sudo pacman -S ffmpeg (Arch).".to_string()
            }
            "yt-dlp" => {
                "Install yt-dlp via: sudo apt install yt-dlp, pipx install yt-dlp, or your distribution package manager.".to_string()
            }
            _ => format!("Install '{tool}' and ensure it is on PATH."),
        }
    }
}

pub fn command_hidden(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    configure_hidden(&mut cmd);
    cmd
}

pub fn configure_hidden(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

pub fn spawn_command_hidden(cmd: &mut Command) -> io::Result<Child> {
    configure_hidden(cmd);
    cmd.spawn()
}

pub fn require_tool(name: &str) -> Result<PathBuf> {
    which::which(name).map_err(|_| CoreError::MissingTool {
        tool: name.to_string(),
        install_hint: install_hint_for(name),
    })
}

fn probe_single_tool(name: &str, version_arg: &str) -> ToolStatus {
    let install_hint = install_hint_for(name);
    match which::which(name) {
        Ok(path) => {
            let mut cmd = command_hidden(&path);
            cmd.arg(version_arg);
            let version = cmd.output().ok().and_then(|out| {
                if out.status.success() {
                    String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .next()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            });
            ToolStatus {
                name: name.to_string(),
                available: true,
                path: Some(path),
                version,
                install_hint,
            }
        }
        Err(_) => ToolStatus {
            name: name.to_string(),
            available: false,
            path: None,
            version: None,
            install_hint,
        },
    }
}

pub fn hwaccel_disabled() -> bool {
    match std::env::var("VIDEOENCODE_NO_HWACCEL") {
        Ok(val) => {
            let trimmed = val.trim();
            !trimmed.is_empty() && trimmed != "0" && !trimmed.eq_ignore_ascii_case("false")
        }
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwBackend {
    VideoToolbox,
    Nvenc,
    Amf,
    Qsv,
}

impl HwBackend {
    pub fn h264_encoder(self) -> &'static str {
        match self {
            Self::VideoToolbox => "h264_videotoolbox",
            Self::Nvenc => "h264_nvenc",
            Self::Amf => "h264_amf",
            Self::Qsv => "h264_qsv",
        }
    }

    pub fn hevc_encoder(self) -> &'static str {
        match self {
            Self::VideoToolbox => "hevc_videotoolbox",
            Self::Nvenc => "hevc_nvenc",
            Self::Amf => "hevc_amf",
            Self::Qsv => "hevc_qsv",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::VideoToolbox => "VideoToolbox",
            Self::Nvenc => "NVENC",
            Self::Amf => "AMF",
            Self::Qsv => "QuickSync",
        }
    }

    pub fn encode_args(self, is_hevc: bool, crf: u32) -> Vec<String> {
        let codec = if is_hevc {
            self.hevc_encoder()
        } else {
            self.h264_encoder()
        };
        match self {
            Self::VideoToolbox => {
                let mut v = vec![
                    "-c:v".to_string(),
                    codec.to_string(),
                    "-q:v".to_string(),
                    crf_to_vt_quality(crf).to_string(),
                ];
                if is_hevc {
                    v.push("-tag:v".to_string());
                    v.push("hvc1".to_string());
                }
                v.push("-allow_sw".to_string());
                v.push("1".to_string());
                v
            }
            Self::Nvenc => {
                let cq = crf.clamp(1, 51).to_string();
                let mut v = vec![
                    "-c:v".to_string(),
                    codec.to_string(),
                    "-preset".to_string(),
                    "p4".to_string(),
                    "-rc".to_string(),
                    "vbr".to_string(),
                    "-cq".to_string(),
                    cq,
                    "-b:v".to_string(),
                    "0".to_string(),
                ];
                if is_hevc {
                    v.push("-tag:v".to_string());
                    v.push("hvc1".to_string());
                }
                v
            }
            Self::Amf => {
                let qp = crf.clamp(1, 51).to_string();
                let mut v = vec![
                    "-c:v".to_string(),
                    codec.to_string(),
                    "-quality".to_string(),
                    "balanced".to_string(),
                    "-rc".to_string(),
                    "cqp".to_string(),
                    "-qp_i".to_string(),
                    qp.clone(),
                    "-qp_p".to_string(),
                    qp,
                ];
                if is_hevc {
                    v.push("-tag:v".to_string());
                    v.push("hvc1".to_string());
                }
                v
            }
            Self::Qsv => {
                let q = crf.clamp(1, 51).to_string();
                let mut v = vec![
                    "-c:v".to_string(),
                    codec.to_string(),
                    "-preset".to_string(),
                    "veryfast".to_string(),
                    "-global_quality".to_string(),
                    q,
                ];
                if is_hevc {
                    v.push("-tag:v".to_string());
                    v.push("hvc1".to_string());
                }
                v
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HwEncoders {
    pub h264: Option<HwBackend>,
    pub hevc: Option<HwBackend>,
}

pub fn hw_encoder_display_name(encoder: &str) -> &str {
    match encoder {
        "h264_videotoolbox" | "hevc_videotoolbox" => "VideoToolbox",
        "h264_nvenc" | "hevc_nvenc" => "NVENC",
        "h264_amf" | "hevc_amf" => "AMF",
        "h264_qsv" | "hevc_qsv" => "QuickSync",
        other => other,
    }
}

fn list_ffmpeg_encoders(ffmpeg: &Path) -> Vec<String> {
    let mut cmd = command_hidden(ffmpeg);
    cmd.args(["-hide_banner", "-encoders"]);
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let _flags = parts.next()?;
                parts.next().map(|s| s.to_string())
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn list_ffmpeg_hwaccels(ffmpeg: &Path) -> Vec<String> {
    let mut cmd = command_hidden(ffmpeg);
    cmd.args(["-hide_banner", "-hwaccels"]);
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|s| !s.is_empty() && s != "Hardware acceleration methods:")
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(not(target_os = "macos"))]
fn probe_encoder_runtime(ffmpeg: &Path, encoder_args: &[String]) -> bool {
    let mut cmd = command_hidden(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
        "256x256",
        "-r",
        "30",
        "-i",
        "pipe:0",
        "-frames:v",
        "1",
    ])
    .args(encoder_args)
    .args(["-pix_fmt", "yuv420p", "-f", "null", "-"])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let frame = vec![0u8; 256 * 256 * 3 / 2];
        if let Err(err) = stdin.write_all(&frame) {
            if err.kind() != io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

pub fn detect_hw_encoders(ffmpeg: &Path) -> HwEncoders {
    static CACHE: OnceLock<HwEncoders> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let encoders = list_ffmpeg_encoders(ffmpeg);

        #[cfg(target_os = "macos")]
        {
            let h264 = encoders
                .iter()
                .any(|e| e == HwBackend::VideoToolbox.h264_encoder())
                .then_some(HwBackend::VideoToolbox);
            let hevc = encoders
                .iter()
                .any(|e| e == HwBackend::VideoToolbox.hevc_encoder())
                .then_some(HwBackend::VideoToolbox);
            HwEncoders { h264, hevc }
        }

        #[cfg(not(target_os = "macos"))]
        {
            #[cfg(target_os = "windows")]
            let candidates = [HwBackend::Nvenc, HwBackend::Amf, HwBackend::Qsv];
            #[cfg(not(target_os = "windows"))]
            let candidates = [HwBackend::Nvenc, HwBackend::Qsv];

            let h264 = candidates.into_iter().find(|&backend| {
                encoders.iter().any(|e| e == backend.h264_encoder())
                    && probe_encoder_runtime(ffmpeg, &backend.encode_args(false, 23))
            });

            let hevc_order: Vec<HwBackend> = match h264 {
                Some(first) => std::iter::once(first)
                    .chain(candidates.into_iter().filter(|&b| b != first))
                    .collect(),
                None => candidates.to_vec(),
            };
            let hevc = hevc_order.into_iter().find(|&backend| {
                encoders.iter().any(|e| e == backend.hevc_encoder())
                    && probe_encoder_runtime(ffmpeg, &backend.encode_args(true, 23))
            });

            HwEncoders { h264, hevc }
        }
    })
}

pub fn detect_hwaccel_decoder(ffmpeg: &Path) -> Option<&'static str> {
    static CACHE: OnceLock<Option<&'static str>> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let hwaccels = list_ffmpeg_hwaccels(ffmpeg);

        #[cfg(target_os = "macos")]
        {
            let _ = ffmpeg;
            hwaccels
                .iter()
                .any(|h| h == "videotoolbox")
                .then_some("videotoolbox")
        }

        #[cfg(target_os = "windows")]
        {
            let hw = detect_hw_encoders(ffmpeg);
            if hw.h264 == Some(HwBackend::Nvenc) || hw.hevc == Some(HwBackend::Nvenc) {
                if hwaccels.iter().any(|h| h == "cuda") {
                    Some("cuda")
                } else if hwaccels.iter().any(|h| h == "d3d11va") {
                    Some("d3d11va")
                } else {
                    None
                }
            } else if hw.h264.is_some() || hw.hevc.is_some() {
                if hwaccels.iter().any(|h| h == "d3d11va") {
                    Some("d3d11va")
                } else if hwaccels.iter().any(|h| h == "dxva2") {
                    Some("dxva2")
                } else {
                    None
                }
            } else {
                None
            }
        }

        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            let hw = detect_hw_encoders(ffmpeg);
            if (hw.h264 == Some(HwBackend::Nvenc) || hw.hevc == Some(HwBackend::Nvenc))
                && hwaccels.iter().any(|h| h == "cuda")
            {
                Some("cuda")
            } else {
                None
            }
        }
    })
}

pub fn detect_videotoolbox_encoders(ffmpeg: &Path) -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        let hw = detect_hw_encoders(ffmpeg);
        (
            hw.h264 == Some(HwBackend::VideoToolbox),
            hw.hevc == Some(HwBackend::VideoToolbox),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ffmpeg;
        (false, false)
    }
}

pub fn detect_videotoolbox_hwaccel(ffmpeg: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        detect_hwaccel_decoder(ffmpeg) == Some("videotoolbox")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ffmpeg;
        false
    }
}

pub fn crf_to_vt_quality(crf: u32) -> u32 {
    ((100.0 - (crf as f64) * 1.4).round() as i32).clamp(1, 100) as u32
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeMediaPolicy {
    pub disable_b_frames: bool,
    pub gop_len: Option<u32>,
    pub prefer_sw: bool,
}

pub fn bt709_color_args() -> &'static [&'static str] {
    &[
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
    ]
}

pub fn bt709_decode_color_args() -> &'static [&'static str] {
    &["-color_range", "tv", "-colorspace", "bt709"]
}

pub fn build_video_encode_args(ffmpeg: &Path, requested_vcodec: &str, crf: u32) -> Vec<String> {
    build_video_encode_args_with_policy(ffmpeg, requested_vcodec, crf, EncodeMediaPolicy::default())
}

pub fn build_video_encode_args_with_policy(
    ffmpeg: &Path,
    requested_vcodec: &str,
    crf: u32,
    policy: EncodeMediaPolicy,
) -> Vec<String> {
    let disabled = hwaccel_disabled() || policy.prefer_sw;
    let hw = if disabled {
        HwEncoders::default()
    } else {
        detect_hw_encoders(ffmpeg)
    };

    let is_h264_family = matches!(
        requested_vcodec,
        "libx264" | "h264_videotoolbox" | "h264_nvenc" | "h264_amf" | "h264_qsv"
    );
    let is_hevc_family = matches!(
        requested_vcodec,
        "hevc" | "libx265" | "hevc_videotoolbox" | "hevc_nvenc" | "hevc_amf" | "hevc_qsv"
    );

    let mut args = if is_h264_family {
        if let Some(backend) = hw.h264 {
            backend.encode_args(false, crf)
        } else {
            vec![
                "-c:v".to_string(),
                "libx264".to_string(),
                "-crf".to_string(),
                crf.to_string(),
                "-preset".to_string(),
                "veryfast".to_string(),
            ]
        }
    } else if is_hevc_family {
        if let Some(backend) = hw.hevc {
            backend.encode_args(true, crf)
        } else {
            vec![
                "-c:v".to_string(),
                "libx265".to_string(),
                "-crf".to_string(),
                crf.to_string(),
                "-preset".to_string(),
                "veryfast".to_string(),
                "-tag:v".to_string(),
                "hvc1".to_string(),
            ]
        }
    } else {
        vec![
            "-c:v".to_string(),
            requested_vcodec.to_string(),
            "-crf".to_string(),
            crf.to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
        ]
    };

    if policy.disable_b_frames {
        args.push("-bf".to_string());
        args.push("0".to_string());
    }
    if let Some(gop) = policy.gop_len {
        args.push("-g".to_string());
        args.push(gop.to_string());
    }
    args
}

pub fn build_hwaccel_decode_args(ffmpeg: &Path) -> Vec<String> {
    if hwaccel_disabled() {
        return Vec::new();
    }
    match detect_hwaccel_decoder(ffmpeg) {
        Some(hw) => vec!["-hwaccel".to_string(), hw.to_string()],
        None => Vec::new(),
    }
}

pub fn probe_tools() -> ToolsReport {
    let ffmpeg = probe_single_tool("ffmpeg", "-version");
    let hw_encoder = match ffmpeg.path.as_deref() {
        Some(p) if !hwaccel_disabled() => {
            let hw = detect_hw_encoders(p);
            hw.h264
                .map(|b| b.h264_encoder().to_string())
                .or_else(|| hw.hevc.map(|b| b.hevc_encoder().to_string()))
        }
        _ => None,
    };
    ToolsReport {
        ffmpeg,
        ffprobe: probe_single_tool("ffprobe", "-version"),
        yt_dlp: probe_single_tool("yt-dlp", "--version"),
        hw_encoder,
    }
}

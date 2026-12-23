use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
#[cfg(target_os = "macos")]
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

pub fn detect_videotoolbox_encoders(ffmpeg: &Path) -> (bool, bool) {
    #[cfg(target_os = "macos")]
    {
        static CACHE: OnceLock<(bool, bool)> = OnceLock::new();
        *CACHE.get_or_init(|| {
            let mut cmd = command_hidden(ffmpeg);
            cmd.args(["-hide_banner", "-encoders"]);
            match cmd.output() {
                Ok(out) if out.status.success() => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let mut has_h264 = false;
                    let mut has_hevc = false;
                    for line in stdout.lines() {
                        let mut parts = line.split_whitespace();
                        let _flags = parts.next();
                        if let Some(name) = parts.next() {
                            if name == "h264_videotoolbox" {
                                has_h264 = true;
                            } else if name == "hevc_videotoolbox" {
                                has_hevc = true;
                            }
                        }
                    }
                    (has_h264, has_hevc)
                }
                _ => (false, false),
            }
        })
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
        static CACHE: OnceLock<bool> = OnceLock::new();
        *CACHE.get_or_init(|| {
            let mut cmd = command_hidden(ffmpeg);
            cmd.args(["-hide_banner", "-hwaccels"]);
            match cmd.output() {
                Ok(out) if out.status.success() => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    stdout.lines().any(|line| line.trim() == "videotoolbox")
                }
                _ => false,
            }
        })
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
    let (has_h264_vt, has_hevc_vt) = if disabled {
        (false, false)
    } else {
        detect_videotoolbox_encoders(ffmpeg)
    };

    let mut args = if (requested_vcodec == "libx264" || requested_vcodec == "h264_videotoolbox")
        && has_h264_vt
        && !disabled
    {
        vec![
            "-c:v".to_string(),
            "h264_videotoolbox".to_string(),
            "-q:v".to_string(),
            crf_to_vt_quality(crf).to_string(),
            "-allow_sw".to_string(),
            "1".to_string(),
        ]
    } else if (requested_vcodec == "hevc" || requested_vcodec == "hevc_videotoolbox")
        && has_hevc_vt
        && !disabled
    {
        vec![
            "-c:v".to_string(),
            "hevc_videotoolbox".to_string(),
            "-q:v".to_string(),
            crf_to_vt_quality(crf).to_string(),
            "-tag:v".to_string(),
            "hvc1".to_string(),
            "-allow_sw".to_string(),
            "1".to_string(),
        ]
    } else if requested_vcodec == "hevc" || requested_vcodec == "hevc_videotoolbox" {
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
    } else {
        let codec = if requested_vcodec == "h264_videotoolbox" {
            "libx264"
        } else {
            requested_vcodec
        };
        vec![
            "-c:v".to_string(),
            codec.to_string(),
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
    if !hwaccel_disabled() && detect_videotoolbox_hwaccel(ffmpeg) {
        vec!["-hwaccel".to_string(), "videotoolbox".to_string()]
    } else {
        Vec::new()
    }
}

pub fn probe_tools() -> ToolsReport {
    let ffmpeg = probe_single_tool("ffmpeg", "-version");
    let hw_encoder = match ffmpeg.path.as_deref() {
        Some(p) if !hwaccel_disabled() && detect_videotoolbox_encoders(p).0 => {
            Some("h264_videotoolbox".to_string())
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

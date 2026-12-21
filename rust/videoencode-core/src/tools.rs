use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};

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

pub fn probe_tools() -> ToolsReport {
    ToolsReport {
        ffmpeg: probe_single_tool("ffmpeg", "-version"),
        ffprobe: probe_single_tool("ffprobe", "-version"),
        yt_dlp: probe_single_tool("yt-dlp", "--version"),
    }
}

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppMode {
    Encode,
    Decode,
    Inspect,
}

impl AppMode {
    pub const ALL: [Self; 3] = [Self::Encode, Self::Decode, Self::Inspect];

    pub fn label(self) -> &'static str {
        match self {
            Self::Encode => "Encode",
            Self::Decode => "Decode",
            Self::Inspect => "Inspect",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StegoPayloadSource {
    File,
    SecretText,
}

impl StegoPayloadSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::SecretText => "Secret Text",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetOption {
    Max,
    EightKMax,
    P1080Raw,
    MkvLossless,
    Playable,
    Youtube,
    Youtube4k,
    YoutubeSafe,
    StegoSei,
    StegoHigh,
    StegoBalanced,
    StegoRobust,
    StegoStealth,
}

impl PresetOption {
    pub const RAW_GROUP: [Self; 5] = [
        Self::Max,
        Self::EightKMax,
        Self::P1080Raw,
        Self::MkvLossless,
        Self::Playable,
    ];

    pub const YOUTUBE_GROUP: [Self; 3] = [Self::Youtube, Self::Youtube4k, Self::YoutubeSafe];

    pub const STEGO_GROUP: [Self; 5] = [
        Self::StegoSei,
        Self::StegoStealth,
        Self::StegoHigh,
        Self::StegoBalanced,
        Self::StegoRobust,
    ];

    #[cfg(test)]
    pub const ALL: [Self; 13] = [
        Self::Max,
        Self::EightKMax,
        Self::P1080Raw,
        Self::MkvLossless,
        Self::Playable,
        Self::Youtube,
        Self::Youtube4k,
        Self::YoutubeSafe,
        Self::StegoSei,
        Self::StegoStealth,
        Self::StegoHigh,
        Self::StegoBalanced,
        Self::StegoRobust,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::EightKMax => "8k-max",
            Self::P1080Raw => "1080p-raw",
            Self::MkvLossless => "mkv-lossless",
            Self::Playable => "playable",
            Self::Youtube => "youtube",
            Self::Youtube4k => "youtube-4k",
            Self::YoutubeSafe => "youtube-safe",
            Self::StegoSei => "stego-sei",
            Self::StegoHigh => "stego-high",
            Self::StegoBalanced => "stego-balanced",
            Self::StegoRobust => "stego-robust",
            Self::StegoStealth => "stego-stealth",
        }
    }

    pub fn is_stego(self) -> bool {
        matches!(
            self,
            Self::StegoSei
                | Self::StegoStealth
                | Self::StegoHigh
                | Self::StegoBalanced
                | Self::StegoRobust
        )
    }

    pub fn is_stego_sei(self) -> bool {
        self == Self::StegoSei
    }

    pub fn category(self) -> &'static str {
        match self {
            Self::Max | Self::EightKMax | Self::P1080Raw | Self::MkvLossless | Self::Playable => {
                "Raw Lossless (Local Storage)"
            }
            Self::Youtube | Self::Youtube4k | Self::YoutubeSafe => {
                "YouTube Synthetic (Survives Upload)"
            }
            Self::StegoSei
            | Self::StegoStealth
            | Self::StegoHigh
            | Self::StegoBalanced
            | Self::StegoRobust => "Cover Video Steganography",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Max => "Max 4K60 (.nut)",
            Self::EightKMax => "8K60 Max (.nut)",
            Self::P1080Raw => "1080p60 Raw (.nut)",
            Self::MkvLossless => "4K60 FFV1 (.mkv)",
            Self::Playable => "1080p60 Playable (.mkv)",
            Self::Youtube => "YouTube 1080p30 (.mp4)",
            Self::Youtube4k => "YouTube 4K30 (.mp4)",
            Self::YoutubeSafe => "YouTube Safe 1080p (.mp4)",
            Self::StegoSei => "Stego SEI — Zero Re-encode (.mp4)",
            Self::StegoHigh => "Stego High — QIM 8×8 (.mp4)",
            Self::StegoBalanced => "Stego Balanced — QIM 16×16 3b (.mp4)",
            Self::StegoRobust => "Stego Robust — QIM 16×16 2b (.mp4)",
            Self::StegoStealth => "Stego Stealth — Smooth QIM 16×16 (.mp4)",
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Max | Self::EightKMax | Self::P1080Raw => ".nut",
            Self::MkvLossless | Self::Playable => ".mkv",
            Self::Youtube
            | Self::Youtube4k
            | Self::YoutubeSafe
            | Self::StegoSei
            | Self::StegoHigh
            | Self::StegoBalanced
            | Self::StegoStealth
            | Self::StegoRobust => ".mp4",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Self::Max => "4K60 rgba64le raw + 192 kHz 8ch s32le PCM (~31.9 Gbps)",
            Self::EightKMax => "8K60 rgba64le raw + 192 kHz 8ch s32le PCM (~127.5 Gbps)",
            Self::P1080Raw => "1080p60 rgba64le raw + 192 kHz 8ch s32le PCM (~8.0 Gbps)",
            Self::MkvLossless => "4K60 rgba64le FFV1 lossless + 192 kHz 8ch s32le PCM",
            Self::Playable => "1080p60 rgb24 FFV1 lossless + 48 kHz 2ch s16le PCM (~3.0 Gbps)",
            Self::Youtube => "1080p30 luma 8×8 blocks + RS(255,223) + H.264/AAC (~99.7 KB/s)",
            Self::Youtube4k => "4K30 luma 8×8 blocks + RS(255,223) + H.264/AAC (~420.8 KB/s)",
            Self::YoutubeSafe => {
                "1080p30 luma 16×16 blocks + RS(255,191) — survives 360p downscale (~16.5 KB/s)"
            }
            Self::StegoSei => {
                "Zero re-encoding H.264/HEVC SEI NALUs — 100% identical video (1–10+ MB/s)"
            }
            Self::StegoHigh => {
                "8×8 luma QIM (3 bits/blk, Δ=22, RS 207) — max perceptual density (~291 KB/s @ 1080p)"
            }
            Self::StegoBalanced => {
                "16×16 luma QIM (3 bits/blk, Δ=24, RS 191) — survives CRF 25 re-encoding (~62 KB/s @ 1080p)"
            }
            Self::StegoRobust => {
                "16×16 luma QIM (2 bits/blk, Δ=30, RS 163) — survives CRF 28 / harsh transcodes (~34 KB/s @ 1080p)"
            }
            Self::StegoStealth => {
                "Zero-seam 16×16 smooth sine QIM (2 bits/blk, Δ=12, RS 159) — near-invisible (~40 dB PSNR, ~32.7 KB/s @ 1080p)"
            }
        }
    }

    pub fn how_it_works(self) -> &'static str {
        match self {
            Self::Max | Self::EightKMax | Self::P1080Raw => {
                "Packs raw file bytes directly into uncompressed RGBA pixels and PCM audio samples. Creates a noisy-looking file for bit-exact local storage at multi-gigabit rates."
            }
            Self::MkvLossless | Self::Playable => {
                "Packs bytes into FFV1 lossless Matroska video plus uncompressed PCM audio for exact local archiving with smaller container sizes."
            }
            Self::Youtube | Self::Youtube4k => {
                "Generates a synthetic black-and-white grid of 8×8 luma blocks with Reed-Solomon FEC so the payload survives YouTube's lossy H.264/VP9/AV1 re-encoding."
            }
            Self::YoutubeSafe => {
                "Same synthetic luma-block method as YouTube mode, but uses larger 16×16 blocks and stronger RS(255,191) parity to survive 360p/480p downscaling."
            }
            Self::StegoSei => {
                "Injects compressed/encrypted chunks into standard H.264/HEVC 'user_data_unregistered' SEI metadata packets right inside the existing video bitstream. Zero transcoding happens, so playback is instant and pixels are 100% unchanged."
            }
            Self::StegoHigh => {
                "Adjusts subtle quadrant brightness patterns (Walsh-Hadamard QIM, 3 bits per 8×8 block, Δ=22) in the cover video's luma channel with key-seeded scrambling and RS(255,207) FEC. Highest hidden data density for light re-encoding (~291 KB/s @ 1080p30)."
            }
            Self::StegoBalanced => {
                "Spreads 3 bits per 16×16 block (Δ=24) with RS(255,191) error correction and repeated payload frames. Best everyday balance between hidden capacity (~62 KB/s @ 1080p30), visual quality, and survival through social-media/CRF 25 re-encoding."
            }
            Self::StegoRobust => {
                "Spreads 2 bits per 16×16 block with wide QIM spacing (Δ=30), RS(255,163) parity, and repeated payload frames. Designed to survive harsh CRF 28 transcodes and aggressive compression (~34 KB/s @ 1080p30)."
            }
            Self::StegoStealth => {
                "Embeds 2 bits per 16×16 block using a zero-seam 2D sine window (Δ=12, RS 159) with anti-flicker consecutive packet cadence and circular-mean multi-frame soft-combining on decode. Near-invisible (~40 dB PSNR) while surviving light-to-medium H.264 re-encoding (~32.7 KB/s @ 1080p30)."
            }
        }
    }

    pub fn survives_reencode(self) -> &'static str {
        match self {
            Self::Max | Self::EightKMax | Self::P1080Raw | Self::MkvLossless | Self::Playable => {
                "No (local exact copy)"
            }
            Self::StegoSei => "No — survives MP4/MKV remuxing only",
            Self::StegoHigh => "Light (H.264 CRF ≤ 22)",
            Self::StegoBalanced => "Medium (H.264 CRF ≤ 25)",
            Self::StegoRobust => "Harsh (H.264 CRF ≤ 28)",
            Self::StegoStealth => "Light–Medium (H.264 CRF ≤ 24, best with repeats ≥ 3)",
            Self::Youtube | Self::Youtube4k => "Yes (YouTube 1080p/4K)",
            Self::YoutubeSafe => "Yes (even 360p downscale)",
        }
    }

    pub fn best_for(self) -> &'static str {
        match self {
            Self::Max | Self::EightKMax | Self::P1080Raw | Self::MkvLossless | Self::Playable => {
                "Fast, bit-exact local packing of large files"
            }
            Self::StegoSei => {
                "Hiding large photos/files inside a video for direct sharing (Drive/AirDrop/USB)"
            }
            Self::StegoHigh => {
                "Hiding medium files inside an existing clip with minimal re-compression"
            }
            Self::StegoBalanced => {
                "Hiding a small photo or secret text inside a normal watchable clip"
            }
            Self::StegoRobust => {
                "Hiding text or tiny images in videos uploaded to messaging apps or YouTube"
            }
            Self::StegoStealth => {
                "Near-invisible steganography in clean videos with smooth skies, skin tones, or walls"
            }
            Self::Youtube | Self::Youtube4k => "Dedicated data-storage videos on YouTube",
            Self::YoutubeSafe => "Maximum durability on platforms that aggressively downscale",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Progress,
    Success,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub time_string: String,
    pub level: LogLevel,
    pub message: String,
}

impl LogEntry {
    pub fn new(level: LogLevel, message: impl Into<String>) -> Self {
        Self {
            time_string: current_hms_utc(),
            level,
            message: message.into(),
        }
    }
}

pub fn current_hms_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let day_secs = secs % 86_400;
    let h = day_secs / 3600;
    let m = (day_secs % 3600) / 60;
    let s = day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub struct Formatters;

impl Formatters {
    pub fn bytes(count: u64) -> String {
        const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
        if count < 1024 {
            return format!("{count} B");
        }
        let mut val = count as f64;
        for (i, unit) in UNITS.iter().enumerate() {
            if val < 1024.0 || i == UNITS.len() - 1 {
                return format!("{val:.2} {unit}");
            }
            val /= 1024.0;
        }
        format!("{count} B")
    }

    pub fn comma_u64(n: u64) -> String {
        let s = n.to_string();
        let mut out = String::with_capacity(s.len() + s.len() / 3);
        for (idx, ch) in s.chars().rev().enumerate() {
            if idx > 0 && idx % 3 == 0 {
                out.push(',');
            }
            out.push(ch);
        }
        out.chars().rev().collect()
    }

    pub fn bytes_with_exact(count: u64) -> String {
        format!("{} ({} B)", Self::bytes(count), Self::comma_u64(count))
    }

    pub fn bps(bps: f64) -> String {
        if bps >= 1e9 {
            format!("{:.3} Gbps", bps / 1e9)
        } else if bps >= 1e6 {
            format!("{:.2} Mbps", bps / 1e6)
        } else if bps >= 1e3 {
            format!("{:.2} kbps", bps / 1e3)
        } else {
            format!("{bps:.0} bps")
        }
    }

    pub fn rate_bytes_per_sec(bytes_per_sec: f64) -> String {
        if bytes_per_sec >= 1e9 {
            format!("{:.2} GB/s", bytes_per_sec / 1e9)
        } else if bytes_per_sec >= 1e6 {
            format!("{:.2} MB/s", bytes_per_sec / 1e6)
        } else if bytes_per_sec >= 1e3 {
            format!("{:.1} KB/s", bytes_per_sec / 1e3)
        } else {
            format!("{bytes_per_sec:.0} B/s")
        }
    }

    pub fn seconds(sec: f64) -> String {
        if sec < 1.0 {
            format!("{:.0} ms", sec * 1000.0)
        } else {
            format!("{sec:.2} s")
        }
    }

    pub fn clock(sec: f64) -> String {
        let total = sec.max(0.0).floor() as u64;
        let h = total / 3600;
        let m = (total % 3600) / 60;
        let s = total % 60;
        if h > 0 {
            format!("{h}:{m:02}:{s:02}")
        } else {
            format!("{m:02}:{s:02}")
        }
    }
}

pub fn is_valid_url(input: &str) -> bool {
    let trimmed = input.trim();
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")) && trimmed.len() > 8
}

pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

pub fn user_downloads_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Some(home) = user_home_dir() {
        let dl = home.join("Downloads");
        if dl.is_dir() {
            return Some(dl);
        }
        if home.is_dir() {
            return Some(home);
        }
    }
    None
}

/// Resolves the output path for Decode mode:
/// - If the user explicitly picked a folder/file, keep it.
/// - For local files with an unset output path, resolve to `selected_file.parent()`
///   (falling back to `downloads_dir`) so desktop launches from `/` or `System32` do not fail.
/// - For URLs with an unset output path, fall back to `downloads_dir`.
pub fn resolve_decode_output_path(
    explicit_output: Option<&Path>,
    selected_file: Option<&Path>,
    is_url: bool,
    downloads_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(out) = explicit_output {
        return Some(out.to_path_buf());
    }
    if let Some(file) = selected_file {
        if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
            return Some(parent.to_path_buf());
        }
        return downloads_dir.map(Path::to_path_buf);
    }
    if is_url {
        return downloads_dir.map(Path::to_path_buf);
    }
    None
}

pub fn file_name_str(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| path.display().to_string())
}

pub fn default_stego_output_path(cover: &Path) -> PathBuf {
    let stem = cover
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("cover");
    let name = format!("{stem}_stego.mp4");
    match cover.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

pub fn default_raw_output_path(input: &Path, preset: PresetOption) -> PathBuf {
    let fname = file_name_str(input);
    let name = format!("{fname}{}", preset.file_extension());
    match input.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

pub fn reveal_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg("-R").arg(path).spawn()?;
        Ok(())
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(path)
        };
        Command::new("xdg-open").arg(target).spawn()?;
        Ok(())
    }
}

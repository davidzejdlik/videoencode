use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

pub const YT_FRAME_HEADER_SIZE: u64 = 22;
pub const STG_FRAME_HEADER_SIZE: u64 = 22;
pub const SEI_NOMINAL_BYTES_PER_SEC: u64 = 1_000_000;

pub const PRESET_NAMES: &[&str] = &[
    "max",
    "8k-max",
    "1080p-raw",
    "mkv-lossless",
    "playable",
    "youtube",
    "youtube-4k",
    "youtube-safe",
    "stego-sei",
    "stego-high",
    "stego-balanced",
    "stego-robust",
    "stego-stealth",
    "stego-dsss",
    "stego-jnd",
    "stego-chroma",
    "stego-temporal",
    "stego-audio",
    "stego-stdm",
    "stego-jnd-wp",
    "stego-dwt-svd",
    "stego-iss",
    "stego-videoseal",
    "stego-pixelseal",
];

pub const SUPPORTED_PIX_FMTS: &[&str] = &["rgb24", "bgr24", "rgba", "rgb48le", "rgba64le"];
pub const SUPPORTED_PCM_FMTS: &[&str] = &["s16le", "s24le", "s32le"];
pub const SUPPORTED_CONTAINERS: &[&str] = &["nut", "matroska", "mp4"];
pub const SUPPORTED_VCODECS: &[&str] = &[
    "rawvideo",
    "ffv1",
    "libx264",
    "hevc",
    "h264_videotoolbox",
    "hevc_videotoolbox",
    "h264_nvenc",
    "hevc_nvenc",
    "h264_amf",
    "hevc_amf",
    "h264_qsv",
    "hevc_qsv",
];
pub const SUPPORTED_MODES: &[&str] = &[
    "raw",
    "youtube",
    "stego-sei",
    "stego-perceptual",
    "stego-dsss",
    "stego-jnd",
    "stego-chroma",
    "stego-temporal",
    "stego-audio",
    "stego-stdm",
    "stego-jnd-wp",
    "stego-dwt-svd",
    "stego-iss",
    "stego-videoseal",
    "stego-pixelseal",
];

pub fn pix_fmt_bpp(pix_fmt: &str) -> Option<u64> {
    match pix_fmt {
        "rgb24" | "bgr24" => Some(3),
        "rgba" => Some(4),
        "rgb48le" => Some(6),
        "rgba64le" => Some(8),
        _ => None,
    }
}

pub fn pcm_fmt_bps(pcm_fmt: &str) -> Option<u64> {
    match pcm_fmt {
        "s16le" => Some(2),
        "s24le" => Some(3),
        "s32le" => Some(4),
        _ => None,
    }
}

pub fn pcm_fmt_to_acodec(pcm_fmt: &str) -> Option<&'static str> {
    match pcm_fmt {
        "s16le" => Some("pcm_s16le"),
        "s24le" => Some("pcm_s24le"),
        "s32le" => Some("pcm_s32le"),
        _ => None,
    }
}

pub fn container_ext(container: &str) -> Option<&'static str> {
    match container {
        "nut" => Some(".nut"),
        "matroska" => Some(".mkv"),
        "mp4" => Some(".mp4"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EncodeConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pix_fmt: String,
    pub vcodec: String,
    pub container: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub pcm_fmt: String,
    pub acodec: String,
    pub mode: String,
    pub block_size: u32,
    pub rs_nsym: u32,
    pub min_frames: u32,
    pub bits_per_block: u32,
    pub qim_delta: u32,
    pub crf: u32,
    #[serde(default)]
    pub smooth: bool,
}

impl EncodeConfig {
    pub fn validate(&self) -> Result<()> {
        if !SUPPORTED_MODES.contains(&self.mode.as_str()) {
            return Err(CoreError::InvalidInput(format!(
                "Unsupported mode {:?}. Supported: {:?}",
                self.mode, SUPPORTED_MODES
            )));
        }
        if self.width == 0 || self.height == 0 {
            return Err(CoreError::InvalidInput(format!(
                "Dimensions must be positive, got {}x{}",
                self.width, self.height
            )));
        }
        if self.fps == 0 {
            return Err(CoreError::InvalidInput(format!(
                "FPS must be positive, got {}",
                self.fps
            )));
        }
        if self.channels == 0 {
            return Err(CoreError::InvalidInput(format!(
                "Audio channels must be positive, got {}",
                self.channels
            )));
        }
        if self.sample_rate == 0 {
            return Err(CoreError::InvalidInput(format!(
                "Sample rate must be positive, got {}",
                self.sample_rate
            )));
        }
        if !SUPPORTED_VCODECS.contains(&self.vcodec.as_str()) {
            return Err(CoreError::InvalidInput(format!(
                "Unsupported vcodec {:?}. Supported: {:?}",
                self.vcodec, SUPPORTED_VCODECS
            )));
        }
        if container_ext(&self.container).is_none() {
            return Err(CoreError::InvalidInput(format!(
                "Unsupported container {:?}. Supported: {:?}",
                self.container, SUPPORTED_CONTAINERS
            )));
        }

        match self.mode.as_str() {
            "youtube" => {
                if self.pix_fmt != "yuv420p" {
                    return Err(CoreError::InvalidInput(format!(
                        "YouTube mode requires pix_fmt='yuv420p', got {:?}",
                        self.pix_fmt
                    )));
                }
                if self.acodec != "aac" {
                    return Err(CoreError::InvalidInput(format!(
                        "YouTube mode requires acodec='aac', got {:?}",
                        self.acodec
                    )));
                }
                if self.block_size < 4 {
                    return Err(CoreError::InvalidInput(format!(
                        "YouTube block_size must be >= 4, got {}",
                        self.block_size
                    )));
                }
                if self.rs_nsym == 0 || self.rs_nsym >= 255 {
                    return Err(CoreError::InvalidInput(format!(
                        "YouTube rs_nsym must be in 1..254, got {}",
                        self.rs_nsym
                    )));
                }
                if self.min_frames < 1 {
                    return Err(CoreError::InvalidInput(format!(
                        "min_frames must be >= 1, got {}",
                        self.min_frames
                    )));
                }
                if self.rs_codewords_per_frame() < 1 {
                    return Err(CoreError::InvalidInput(format!(
                        "Frame grid ({}x{}) is too small for one RS(255) codeword",
                        self.grid_cols(),
                        self.grid_rows()
                    )));
                }
                if self.v_frame_bytes() == 0 {
                    return Err(CoreError::InvalidInput(
                        "YouTube mode frame payload capacity must be positive".to_string(),
                    ));
                }
                Ok(())
            }
            "stego-sei" | "stego-dsss" | "stego-jnd" | "stego-chroma" | "stego-temporal"
            | "stego-audio" | "stego-stdm" | "stego-jnd-wp" | "stego-dwt-svd" | "stego-iss"
            | "stego-videoseal" | "stego-pixelseal" => Ok(()),
            "stego-perceptual" => {
                if self.block_size < 4 || !self.block_size.is_multiple_of(2) {
                    return Err(CoreError::InvalidInput(format!(
                        "Perceptual block_size must be an even integer >= 4, got {}",
                        self.block_size
                    )));
                }
                if self.bits_per_block != 2 && self.bits_per_block != 3 {
                    return Err(CoreError::InvalidInput(format!(
                        "Perceptual bits_per_block must be 2 or 3, got {}",
                        self.bits_per_block
                    )));
                }
                if self.qim_delta < 4 {
                    return Err(CoreError::InvalidInput(format!(
                        "Perceptual qim_delta must be >= 4, got {}",
                        self.qim_delta
                    )));
                }
                if self.rs_nsym == 0 || self.rs_nsym >= 255 {
                    return Err(CoreError::InvalidInput(format!(
                        "Perceptual rs_nsym must be in 1..254, got {}",
                        self.rs_nsym
                    )));
                }
                if self.rs_codewords_per_frame() < 1 {
                    return Err(CoreError::InvalidInput(format!(
                        "Frame grid ({}x{}) is too small for one RS(255) codeword",
                        self.grid_cols(),
                        self.grid_rows()
                    )));
                }
                if self.v_frame_bytes() == 0 {
                    return Err(CoreError::InvalidInput(
                        "Perceptual stego frame payload capacity must be positive".to_string(),
                    ));
                }
                Ok(())
            }
            _ => {
                if pix_fmt_bpp(&self.pix_fmt).is_none() {
                    return Err(CoreError::InvalidInput(format!(
                        "Unsupported pix_fmt {:?}. Supported: {:?}",
                        self.pix_fmt, SUPPORTED_PIX_FMTS
                    )));
                }
                let expected_acodec = pcm_fmt_to_acodec(&self.pcm_fmt).ok_or_else(|| {
                    CoreError::InvalidInput(format!(
                        "Unsupported pcm_fmt {:?}. Supported: {:?}",
                        self.pcm_fmt, SUPPORTED_PCM_FMTS
                    ))
                })?;
                if self.acodec != expected_acodec {
                    return Err(CoreError::InvalidInput(format!(
                        "acodec {:?} does not match pcm_fmt {:?} (expected {:?})",
                        self.acodec, self.pcm_fmt, expected_acodec
                    )));
                }
                if !self.sample_rate.is_multiple_of(self.fps) {
                    return Err(CoreError::InvalidInput(format!(
                        "sample_rate ({}) must be evenly divisible by fps ({}) for exact integer samples per video frame",
                        self.sample_rate, self.fps
                    )));
                }
                Ok(())
            }
        }
    }

    pub fn bpp(&self) -> u64 {
        if matches!(
            self.mode.as_str(),
            "youtube"
                | "stego-sei"
                | "stego-perceptual"
                | "stego-dsss"
                | "stego-jnd"
                | "stego-chroma"
                | "stego-temporal"
                | "stego-audio"
                | "stego-stdm"
                | "stego-jnd-wp"
                | "stego-dwt-svd"
                | "stego-iss"
                | "stego-videoseal"
                | "stego-pixelseal"
        ) {
            return 0;
        }
        pix_fmt_bpp(&self.pix_fmt).unwrap_or(0)
    }

    pub fn bps(&self) -> u64 {
        pcm_fmt_bps(&self.pcm_fmt).unwrap_or(0)
    }

    pub fn grid_cols(&self) -> u64 {
        u64::from(self.width.checked_div(self.block_size).unwrap_or(0))
    }

    pub fn grid_rows(&self) -> u64 {
        u64::from(self.height.checked_div(self.block_size).unwrap_or(0))
    }

    pub fn rs_codewords_per_frame(&self) -> u64 {
        match self.mode.as_str() {
            "youtube" => ((self.grid_cols() * self.grid_rows()) / 8) / 255,
            "stego-perceptual" => {
                ((self.grid_cols() * self.grid_rows() * u64::from(self.bits_per_block)) / 8) / 255
            }
            "stego-dsss" => {
                let nb = self.grid_cols() * self.grid_rows();
                if nb < 2040 {
                    0
                } else {
                    ((nb / 3) / 2040).max(1)
                }
            }
            "stego-jnd" => {
                let buckets = (self.grid_cols() * self.grid_rows()) / 5;
                ((buckets * 2) / 8) / 255
            }
            "stego-chroma" => {
                let cw = u64::from(self.width / 2);
                let ch = u64::from(self.height / 2);
                let bs = u64::from(self.block_size.max(1));
                let total_blocks = (cw / bs) * (ch / bs) * 2;
                ((total_blocks * u64::from(self.bits_per_block.max(2))) / 8) / 255
            }
            "stego-temporal" => ((self.grid_cols() * self.grid_rows()) / 8) / 255,
            _ => 0,
        }
    }

    pub fn samples_per_frame(&self) -> u64 {
        u64::from(self.sample_rate.checked_div(self.fps).unwrap_or(0))
    }

    pub fn frames_per_packet(&self) -> u64 {
        match self.mode.as_str() {
            "stego-dsss" | "stego-temporal" | "stego-iss" => {
                let nb = u64::from(self.width / 8) * u64::from(self.height / 8);
                if nb >= 24_000 {
                    48
                } else {
                    60
                }
            }
            "stego-jnd" | "stego-stdm" => {
                let nb = u64::from(self.width / 16) * u64::from(self.height / 16);
                if nb >= 6_000 {
                    48
                } else {
                    60
                }
            }
            "stego-jnd-wp" => 60,
            "stego-chroma" => {
                let nb = u64::from((self.width / 2) / 8) * u64::from((self.height / 2) / 8) * 2;
                if nb >= 12_000 {
                    32
                } else {
                    60
                }
            }
            "stego-dwt-svd" => {
                let np = u64::from((self.width / 2) / 16) * u64::from((self.height / 2) / 8) * 2;
                if np >= 6_000 {
                    48
                } else {
                    60
                }
            }
            "stego-videoseal" | "stego-pixelseal" => 12,
            _ => 1,
        }
    }

    pub fn packet_payload_bytes(&self) -> u64 {
        match self.mode.as_str() {
            "stego-dsss" | "stego-jnd" | "stego-chroma" | "stego-temporal" | "stego-stdm"
            | "stego-jnd-wp" | "stego-dwt-svd" | "stego-iss" => (255u64
                .saturating_sub(u64::from(self.rs_nsym)))
            .saturating_sub(STG_FRAME_HEADER_SIZE),
            "stego-videoseal" | "stego-pixelseal" => 12,
            _ => self.v_frame_bytes(),
        }
    }

    pub fn v_frame_bytes(&self) -> u64 {
        match self.mode.as_str() {
            "youtube" => {
                let rs_data = self.rs_codewords_per_frame() * (255 - u64::from(self.rs_nsym));
                rs_data.saturating_sub(YT_FRAME_HEADER_SIZE)
            }
            "stego-perceptual" => {
                let rs_data = self.rs_codewords_per_frame() * (255 - u64::from(self.rs_nsym));
                rs_data.saturating_sub(STG_FRAME_HEADER_SIZE)
            }
            "stego-dsss" | "stego-jnd" | "stego-chroma" | "stego-temporal" | "stego-stdm"
            | "stego-jnd-wp" | "stego-dwt-svd" | "stego-iss" | "stego-videoseal"
            | "stego-pixelseal" => self.packet_payload_bytes() / self.frames_per_packet().max(1),
            "stego-sei" => SEI_NOMINAL_BYTES_PER_SEC / u64::from(self.fps.max(1)),
            "stego-audio" => 0,
            _ => u64::from(self.width) * u64::from(self.height) * self.bpp(),
        }
    }

    pub fn a_frame_bytes(&self) -> u64 {
        match self.mode.as_str() {
            "youtube" | "stego-sei" | "stego-perceptual" | "stego-dsss" | "stego-jnd"
            | "stego-chroma" | "stego-temporal" | "stego-stdm" | "stego-jnd-wp"
            | "stego-dwt-svd" | "stego-iss" | "stego-videoseal" | "stego-pixelseal" => 0,
            "stego-audio" => {
                // 74 payload bytes per 174 * 256 / 48000s (~79.7 B/s)
                let bytes_per_sec = (74.0_f64 * 48_000.0 / (174.0 * 256.0)).round() as u64;
                (bytes_per_sec / u64::from(self.fps.max(1))).max(1)
            }
            _ => self.samples_per_frame() * u64::from(self.channels) * self.bps(),
        }
    }

    pub fn frame_capacity_bytes(&self) -> u64 {
        self.v_frame_bytes() + self.a_frame_bytes()
    }

    pub fn video_bytes_per_sec(&self) -> u64 {
        match self.mode.as_str() {
            "stego-dsss" | "stego-jnd" | "stego-chroma" | "stego-temporal" | "stego-stdm"
            | "stego-jnd-wp" | "stego-dwt-svd" | "stego-iss" | "stego-videoseal"
            | "stego-pixelseal" => {
                (self.packet_payload_bytes() * u64::from(self.fps))
                    / self.frames_per_packet().max(1)
            }
            _ => self.v_frame_bytes() * u64::from(self.fps),
        }
    }

    pub fn audio_bytes_per_sec(&self) -> u64 {
        self.a_frame_bytes() * u64::from(self.fps)
    }

    pub fn total_bytes_per_sec(&self) -> u64 {
        self.video_bytes_per_sec() + self.audio_bytes_per_sec()
    }

    pub fn extension(&self) -> &'static str {
        container_ext(&self.container).unwrap_or(".mp4")
    }

    pub fn is_stego(&self) -> bool {
        matches!(
            self.mode.as_str(),
            "stego-sei"
                | "stego-perceptual"
                | "stego-dsss"
                | "stego-jnd"
                | "stego-chroma"
                | "stego-temporal"
                | "stego-audio"
                | "stego-stdm"
                | "stego-jnd-wp"
                | "stego-dwt-svd"
                | "stego-iss"
                | "stego-videoseal"
                | "stego-pixelseal"
        )
    }
}

pub fn preset_config(name: &str) -> Result<EncodeConfig> {
    let cfg = match name {
        "max" => EncodeConfig {
            width: 3840,
            height: 2160,
            fps: 60,
            pix_fmt: "rgba64le".into(),
            vcodec: "rawvideo".into(),
            container: "nut".into(),
            sample_rate: 192000,
            channels: 8,
            pcm_fmt: "s32le".into(),
            acodec: "pcm_s32le".into(),
            mode: "raw".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "8k-max" => EncodeConfig {
            width: 7680,
            height: 4320,
            fps: 60,
            pix_fmt: "rgba64le".into(),
            vcodec: "rawvideo".into(),
            container: "nut".into(),
            sample_rate: 192000,
            channels: 8,
            pcm_fmt: "s32le".into(),
            acodec: "pcm_s32le".into(),
            mode: "raw".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "1080p-raw" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            pix_fmt: "rgba64le".into(),
            vcodec: "rawvideo".into(),
            container: "nut".into(),
            sample_rate: 192000,
            channels: 8,
            pcm_fmt: "s32le".into(),
            acodec: "pcm_s32le".into(),
            mode: "raw".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "mkv-lossless" => EncodeConfig {
            width: 3840,
            height: 2160,
            fps: 60,
            pix_fmt: "rgba64le".into(),
            vcodec: "ffv1".into(),
            container: "matroska".into(),
            sample_rate: 192000,
            channels: 8,
            pcm_fmt: "s32le".into(),
            acodec: "pcm_s32le".into(),
            mode: "raw".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "playable" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            pix_fmt: "rgb24".into(),
            vcodec: "ffv1".into(),
            container: "matroska".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "pcm_s16le".into(),
            mode: "raw".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "youtube" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "aac".into(),
            mode: "youtube".into(),
            block_size: 8,
            rs_nsym: 32,
            min_frames: 30,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "youtube-4k" => EncodeConfig {
            width: 3840,
            height: 2160,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "aac".into(),
            mode: "youtube".into(),
            block_size: 8,
            rs_nsym: 32,
            min_frames: 30,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "youtube-safe" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "aac".into(),
            mode: "youtube".into(),
            block_size: 16,
            rs_nsym: 64,
            min_frames: 30,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "stego-sei" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-sei".into(),
            block_size: 1,
            rs_nsym: 0,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        "stego-high" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-perceptual".into(),
            block_size: 8,
            rs_nsym: 48,
            min_frames: 1,
            bits_per_block: 3,
            qim_delta: 22,
            crf: 17,
            smooth: false,
        },
        "stego-balanced" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-perceptual".into(),
            block_size: 16,
            rs_nsym: 64,
            min_frames: 1,
            bits_per_block: 3,
            qim_delta: 24,
            crf: 18,
            smooth: false,
        },
        "stego-robust" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-perceptual".into(),
            block_size: 16,
            rs_nsym: 92,
            min_frames: 1,
            bits_per_block: 2,
            qim_delta: 30,
            crf: 18,
            smooth: false,
        },
        "stego-stealth" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-perceptual".into(),
            block_size: 16,
            rs_nsym: 96,
            min_frames: 1,
            bits_per_block: 2,
            qim_delta: 12,
            crf: 16,
            smooth: true,
        },
        "stego-dsss" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-dsss".into(),
            block_size: 8,
            rs_nsym: 96,
            min_frames: 48,
            bits_per_block: 1,
            qim_delta: 0,
            crf: 18,
            smooth: true,
        },
        "stego-jnd" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-jnd".into(),
            block_size: 16,
            rs_nsym: 96,
            min_frames: 48,
            bits_per_block: 1,
            qim_delta: 160,
            crf: 17,
            smooth: true,
        },
        "stego-chroma" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-chroma".into(),
            block_size: 8,
            rs_nsym: 96,
            min_frames: 32,
            bits_per_block: 1,
            qim_delta: 112,
            crf: 17,
            smooth: true,
        },
        "stego-temporal" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-temporal".into(),
            block_size: 8,
            rs_nsym: 96,
            min_frames: 48,
            bits_per_block: 2,
            qim_delta: 4,
            crf: 17,
            smooth: true,
        },
        "stego-stdm" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-stdm".into(),
            block_size: 16,
            rs_nsym: 96,
            min_frames: 48,
            bits_per_block: 1,
            qim_delta: 128,
            crf: 17,
            smooth: true,
        },
        "stego-jnd-wp" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-jnd-wp".into(),
            block_size: 16,
            rs_nsym: 116,
            min_frames: 60,
            bits_per_block: 1,
            qim_delta: 128,
            crf: 17,
            smooth: true,
        },
        "stego-dwt-svd" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-dwt-svd".into(),
            block_size: 8,
            rs_nsym: 116,
            min_frames: 48,
            bits_per_block: 1,
            qim_delta: 64,
            crf: 17,
            smooth: true,
        },
        "stego-iss" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-iss".into(),
            block_size: 8,
            rs_nsym: 112,
            min_frames: 48,
            bits_per_block: 1,
            qim_delta: 0,
            crf: 17,
            smooth: true,
        },
        "stego-videoseal" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-videoseal".into(),
            block_size: 16,
            rs_nsym: 12,
            min_frames: 132,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: true,
        },
        "stego-pixelseal" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "s16le".into(),
            acodec: "copy".into(),
            mode: "stego-pixelseal".into(),
            block_size: 16,
            rs_nsym: 12,
            min_frames: 132,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: true,
        },
        "stego-audio" => EncodeConfig {
            width: 1920,
            height: 1080,
            fps: 30,
            pix_fmt: "yuv420p".into(),
            vcodec: "libx264".into(),
            container: "mp4".into(),
            sample_rate: 48000,
            channels: 2,
            pcm_fmt: "f32le".into(),
            acodec: "aac".into(),
            mode: "stego-audio".into(),
            block_size: 1,
            rs_nsym: 32,
            min_frames: 1,
            bits_per_block: 0,
            qim_delta: 0,
            crf: 18,
            smooth: false,
        },
        _ => {
            return Err(CoreError::InvalidInput(format!(
                "Unknown preset {:?}. Available: {:?}",
                name, PRESET_NAMES
            )))
        }
    };
    Ok(cfg)
}

#[derive(Debug, Clone, Default)]
pub struct ConfigOverrides {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub pix_fmt: Option<String>,
    pub vcodec: Option<String>,
    pub container: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
    pub pcm_fmt: Option<String>,
    pub mode: Option<String>,
    pub block_size: Option<u32>,
    pub rs_nsym: Option<u32>,
    pub min_frames: Option<u32>,
    pub bits_per_block: Option<u32>,
    pub qim_delta: Option<u32>,
    pub crf: Option<u32>,
    pub smooth: Option<bool>,
}

pub fn build_config(preset: &str, ov: ConfigOverrides) -> Result<EncodeConfig> {
    let base = preset_config(preset)?;
    let resolved_mode = ov.mode.unwrap_or(base.mode);
    let resolved_pcm = ov.pcm_fmt.unwrap_or(base.pcm_fmt);
    let resolved_acodec = if matches!(
        resolved_mode.as_str(),
        "youtube"
            | "stego-sei"
            | "stego-perceptual"
            | "stego-dsss"
            | "stego-jnd"
            | "stego-chroma"
            | "stego-temporal"
            | "stego-audio"
            | "stego-stdm"
            | "stego-jnd-wp"
            | "stego-dwt-svd"
            | "stego-iss"
            | "stego-videoseal"
            | "stego-pixelseal"
    ) {
        base.acodec
    } else {
        pcm_fmt_to_acodec(&resolved_pcm)
            .ok_or_else(|| {
                CoreError::InvalidInput(format!(
                    "Unsupported pcm_fmt {:?}. Supported: {:?}",
                    resolved_pcm, SUPPORTED_PCM_FMTS
                ))
            })?
            .to_string()
    };

    let cfg = EncodeConfig {
        width: ov.width.unwrap_or(base.width),
        height: ov.height.unwrap_or(base.height),
        fps: ov.fps.unwrap_or(base.fps),
        pix_fmt: ov.pix_fmt.unwrap_or(base.pix_fmt),
        vcodec: ov.vcodec.unwrap_or(base.vcodec),
        container: ov.container.unwrap_or(base.container),
        sample_rate: ov.sample_rate.unwrap_or(base.sample_rate),
        channels: ov.channels.unwrap_or(base.channels),
        pcm_fmt: resolved_pcm,
        acodec: resolved_acodec,
        mode: resolved_mode,
        block_size: ov.block_size.unwrap_or(base.block_size),
        rs_nsym: ov.rs_nsym.unwrap_or(base.rs_nsym),
        min_frames: ov.min_frames.unwrap_or(base.min_frames),
        bits_per_block: ov.bits_per_block.unwrap_or(base.bits_per_block),
        qim_delta: ov.qim_delta.unwrap_or(base.qim_delta),
        crf: ov.crf.unwrap_or(base.crf),
        smooth: ov.smooth.unwrap_or(base.smooth),
    };
    cfg.validate()?;
    Ok(cfg)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapacityResult {
    pub preset: String,
    pub duration_sec: f64,
    pub v_frame_bytes: u64,
    pub a_frame_bytes: u64,
    pub frame_capacity_bytes: u64,
    pub video_bytes_per_sec: u64,
    pub audio_bytes_per_sec: u64,
    pub total_bytes_per_sec: u64,
    pub video_bps: f64,
    pub audio_bps: f64,
    pub total_bps: f64,
    pub total_bytes: u64,
    pub config: EncodeConfig,
}

pub fn calculate_capacity(preset: &str, cfg: &EncodeConfig, duration_sec: f64) -> CapacityResult {
    let v_bps = if matches!(
        cfg.mode.as_str(),
        "stego-dsss"
            | "stego-jnd"
            | "stego-chroma"
            | "stego-temporal"
            | "stego-stdm"
            | "stego-jnd-wp"
            | "stego-dwt-svd"
            | "stego-iss"
            | "stego-videoseal"
            | "stego-pixelseal"
    ) {
        (cfg.packet_payload_bytes() as f64 * f64::from(cfg.fps) * 8.0)
            / (cfg.frames_per_packet().max(1) as f64)
    } else {
        (cfg.video_bytes_per_sec() * 8) as f64
    };
    let a_bps = (cfg.audio_bytes_per_sec() * 8) as f64;
    let total_bps = v_bps + a_bps;
    let total_bytes = (cfg.total_bytes_per_sec() as f64 * duration_sec).max(0.0) as u64;

    CapacityResult {
        preset: preset.to_string(),
        duration_sec,
        v_frame_bytes: cfg.v_frame_bytes(),
        a_frame_bytes: cfg.a_frame_bytes(),
        frame_capacity_bytes: cfg.frame_capacity_bytes(),
        video_bytes_per_sec: cfg.video_bytes_per_sec(),
        audio_bytes_per_sec: cfg.audio_bytes_per_sec(),
        total_bytes_per_sec: cfg.total_bytes_per_sec(),
        video_bps: v_bps,
        audio_bps: a_bps,
        total_bps,
        total_bytes,
        config: cfg.clone(),
    }
}

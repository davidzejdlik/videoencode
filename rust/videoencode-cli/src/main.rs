use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use videoencode_core::models;
use videoencode_core::presets::{
    PRESET_NAMES, SUPPORTED_CONTAINERS, SUPPORTED_PCM_FMTS, SUPPORTED_PIX_FMTS, SUPPORTED_VCODECS,
};
use videoencode_core::{
    build_config, capacity, decode_with_hint, encode, inspect_with_hint, keygen, CancelToken,
    ConfigOverrides, CoreError, DecodeRequest, EncodeRequest, ProgressCb, ProgressEvent,
};

#[derive(Parser)]
#[command(
    name = "videoencode",
    version,
    about = "Lossless maximum-bitrate raw video + PCM audio file encoder/decoder."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Clone)]
struct ConfigArgs {
    #[arg(long, default_value = "max", value_parser = clap::builder::PossibleValuesParser::new(PRESET_NAMES))]
    preset: String,

    #[arg(long)]
    width: Option<u32>,

    #[arg(long)]
    height: Option<u32>,

    #[arg(long)]
    fps: Option<u32>,

    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(SUPPORTED_PIX_FMTS))]
    pix_fmt: Option<String>,

    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(SUPPORTED_VCODECS))]
    vcodec: Option<String>,

    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(SUPPORTED_CONTAINERS))]
    container: Option<String>,

    #[arg(long)]
    sample_rate: Option<u32>,

    #[arg(long)]
    channels: Option<u32>,

    #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(SUPPORTED_PCM_FMTS))]
    pcm_fmt: Option<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Encode an input file (or hide it inside a cover video)
    Encode {
        /// Path to input file (omit when using --text)
        input: Option<PathBuf>,

        /// Output container path (default: <input><ext>)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Existing cover video file (required for stego-* presets)
        #[arg(long)]
        cover: Option<PathBuf>,

        /// Inline text message to hide instead of an input file
        #[arg(long)]
        text: Option<String>,

        /// Passphrase for AES-256-GCM encryption (stego modes)
        #[arg(long)]
        password: Option<String>,

        /// Prompt interactively for passphrase
        #[arg(long)]
        password_prompt: bool,

        /// Path to 256-bit keyfile for AES-256-GCM encryption
        #[arg(long)]
        keyfile: Option<PathBuf>,

        /// Max frame repeats for perceptual stego (default: 2)
        #[arg(long, default_value_t = 2)]
        repeats: usize,

        /// x264 CRF quality override for perceptual stego
        #[arg(long)]
        crf: Option<u32>,

        /// Emit JSON output
        #[arg(long)]
        json: bool,

        /// Emit PROGRESS JSON lines to stderr
        #[arg(long)]
        progress: bool,

        #[command(flatten)]
        cfg: ConfigArgs,
    },

    /// Decode and verify a file or hidden stego payload from a video
    Decode {
        /// Path to encoded video container or URL
        video: String,

        /// Output file or directory (default: original filename)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Overwrite existing output file
        #[arg(long)]
        force: bool,

        /// Passphrase to decrypt encrypted stego payload
        #[arg(long)]
        password: Option<String>,

        /// Prompt interactively for passphrase
        #[arg(long)]
        password_prompt: bool,

        /// Path to 256-bit keyfile to decrypt stego payload
        #[arg(long)]
        keyfile: Option<PathBuf>,

        /// Optional preset hint to target a single decoder directly (skips auto-detection)
        #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(PRESET_NAMES))]
        preset: Option<String>,

        /// Emit JSON output
        #[arg(long)]
        json: bool,

        /// Emit PROGRESS JSON lines to stderr
        #[arg(long)]
        progress: bool,
    },

    /// Inspect container streams and embedded payload header
    #[command(alias = "inspect")]
    Info {
        /// Path to encoded video container or URL
        video: String,

        /// Passphrase to decrypt encrypted stego payload
        #[arg(long)]
        password: Option<String>,

        /// Prompt interactively for passphrase
        #[arg(long)]
        password_prompt: bool,

        /// Path to 256-bit keyfile to decrypt stego payload
        #[arg(long)]
        keyfile: Option<PathBuf>,

        /// Optional preset hint to target a single inspector directly (skips auto-detection)
        #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(PRESET_NAMES))]
        preset: Option<String>,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },

    /// Generate a 256-bit random keyfile (chmod 0600) for stego encryption
    Keygen {
        /// Output keyfile path
        #[arg(short, long)]
        output: PathBuf,

        /// Overwrite existing keyfile
        #[arg(long)]
        force: bool,

        /// Emit JSON output
        #[arg(long)]
        json: bool,
    },

    /// Calculate theoretical raw bitrate and capacity
    Capacity {
        /// Duration in seconds to calculate total capacity for (default: 1)
        #[arg(long, default_value_t = 1.0)]
        duration: f64,

        /// Emit JSON output
        #[arg(long)]
        json: bool,

        #[command(flatten)]
        cfg: ConfigArgs,
    },

    /// Manage on-demand Tier 2 neural steganography models and PyTorch runtime checks
    Models {
        #[command(subcommand)]
        action: ModelsCommands,
    },
}

#[derive(Subcommand)]
enum ModelsCommands {
    /// List available neural models, local weight status, and PyTorch runtime status
    List {
        #[arg(long)]
        verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Verify local weights and PyTorch/MPS/CPU runtime readiness (non-zero exit if unusable)
    Check {
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Download a verified neural model on demand (pure-Rust TLS, pinned SHA-256)
    Download {
        id: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        progress: bool,
        #[arg(long)]
        json: bool,
    },
    /// Recompute SHA-256 checksums for cached model files
    Verify {
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete a cached model directory
    Remove {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Print the resolved model cache directory
    Path {
        #[arg(long)]
        json: bool,
    },
}

fn fmt_bytes(num: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = num;
    for (i, unit) in units.iter().enumerate() {
        if val.abs() < 1024.0 || i == units.len() - 1 {
            if *unit == "B" {
                return format!("{} B", val as i64);
            }
            return format!("{val:.2} {unit}");
        }
        val /= 1024.0;
    }
    format!("{num:.2} B")
}

fn fmt_bytes_si(num: f64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut val = num;
    for (i, unit) in units.iter().enumerate() {
        if val.abs() < 1000.0 || i == units.len() - 1 {
            if *unit == "B" {
                return format!("{} B", val as i64);
            }
            return format!("{val:.2} {unit}");
        }
        val /= 1000.0;
    }
    format!("{num:.2} B")
}

fn fmt_bps(bps: f64) -> String {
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

fn stderr_progress_cb(ev: ProgressEvent) {
    if let Ok(line) = serde_json::to_string(&ev) {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "PROGRESS:{line}");
        let _ = stderr.flush();
    }
}

fn resolve_secret_args(
    password: Option<String>,
    password_prompt: bool,
    keyfile: Option<PathBuf>,
) -> videoencode_core::Result<(Option<String>, Option<PathBuf>)> {
    let pw = if password_prompt {
        if keyfile.is_some() {
            return Err(CoreError::InvalidInput(
                "Specify either --password-prompt or --keyfile, not both".to_string(),
            ));
        }
        let entered = rpassword::prompt_password("Passphrase: ")?;
        if entered.is_empty() {
            None
        } else {
            Some(entered)
        }
    } else {
        password.filter(|p| !p.is_empty())
    };
    Ok((pw, keyfile))
}

fn run(cli: Cli, cancel: &CancelToken) -> videoencode_core::Result<()> {
    match cli.command {
        Commands::Encode {
            input,
            output,
            cover,
            text,
            password,
            password_prompt,
            keyfile,
            repeats,
            crf,
            json,
            progress,
            cfg,
        } => {
            let enc_cfg = build_config(
                &cfg.preset,
                ConfigOverrides {
                    width: cfg.width,
                    height: cfg.height,
                    fps: cfg.fps,
                    pix_fmt: cfg.pix_fmt,
                    vcodec: cfg.vcodec,
                    container: cfg.container,
                    sample_rate: cfg.sample_rate,
                    channels: cfg.channels,
                    pcm_fmt: cfg.pcm_fmt,
                    crf,
                    ..Default::default()
                },
            )?;

            let (pw, kf) = resolve_secret_args(password, password_prompt, keyfile)?;
            if enc_cfg.is_stego() && pw.is_none() && kf.is_none() {
                eprintln!(
                    "warning: embedding without encryption (use --password or --keyfile for safe recipient decoding)"
                );
            }

            let cb_ref: Option<&ProgressCb> = if progress {
                Some(&stderr_progress_cb)
            } else {
                None
            };

            let res = encode(
                EncodeRequest {
                    preset: cfg.preset.clone(),
                    config: enc_cfg.clone(),
                    input_path: input,
                    output_path: output,
                    cover_path: cover,
                    text_data: text,
                    password: pw,
                    keyfile: kf,
                    repeats,
                    crf,
                },
                Some(cancel),
                cb_ref,
            )?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CoreError::Format(e.to_string()))?
                );
                return Ok(());
            }

            if let Some(stego_mode) = &res.stego_mode {
                println!("Encoded:     {} -> {}", res.input_path, res.output_path);
                if let Some(cp) = &res.cover_path {
                    println!("Cover:       {cp}");
                }
                let mode_detail = if enc_cfg.mode == "stego-sei" {
                    "zero-reencode SEI".to_string()
                } else {
                    format!(
                        "QIM {}x{} {}b/blk d={} RS(255,{})",
                        res.config.block_size,
                        res.config.block_size,
                        res.config.bits_per_block,
                        res.config.qim_delta,
                        255 - res.config.rs_nsym
                    )
                };
                println!("Mode:        {stego_mode} ({mode_detail})");
                let enc_label = if res.encrypted.unwrap_or(false) {
                    "AES-256-GCM"
                } else {
                    "NONE (unencrypted)"
                };
                println!(
                    "Security:    {enc_label} | compression={}",
                    res.compression.as_deref().unwrap_or("none")
                );
                println!(
                    "Payload:     {} -> {} stored ({} envelope)",
                    fmt_bytes(res.input_size as f64),
                    fmt_bytes(res.stored_size.unwrap_or(0) as f64),
                    fmt_bytes(res.envelope_size.unwrap_or(0) as f64)
                );
                println!(
                    "Output:      {} ({} B)",
                    fmt_bytes(res.output_size as f64),
                    res.output_size
                );
                if let (Some(u), Some(e), Some(r)) =
                    (res.unique_payload_frames, res.embedded_frames, res.repeats)
                {
                    println!(
                        "Embedding:   {u} unique / {e} embedded / {} total frames (repeats={r})",
                        res.frames
                    );
                } else if let Some(chunks) = res.sei_chunks {
                    println!(
                        "Embedding:   {chunks} SEI chunks across {} video frames",
                        res.frames
                    );
                }
                println!("SHA-256:     {}", res.sha256_hex);
                println!("Elapsed:     {:.3} s", res.elapsed_sec);
            } else {
                let c = &res.config;
                println!("Encoded:   {} -> {}", res.input_path, res.output_path);
                if c.mode == "youtube" {
                    println!(
                        "Format:    {}x{} @ {} fps | {} ({}) | block={}x{} RS(255,{})",
                        c.width,
                        c.height,
                        c.fps,
                        c.vcodec,
                        c.container,
                        c.block_size,
                        c.block_size,
                        255 - c.rs_nsym
                    );
                    println!(
                        "Audio:     silent {} Hz {} ch ({})",
                        c.sample_rate, c.channels, c.acodec
                    );
                } else {
                    println!(
                        "Format:    {}x{} @ {} fps | {} ({}) | {}",
                        c.width, c.height, c.fps, c.pix_fmt, c.vcodec, c.container
                    );
                    println!(
                        "Audio:     {} Hz | {} ch | {} ({})",
                        c.sample_rate, c.channels, c.pcm_fmt, c.acodec
                    );
                }
                println!(
                    "Input:     {} ({} B)",
                    fmt_bytes(res.input_size as f64),
                    res.input_size
                );
                println!(
                    "Output:    {} ({} B)",
                    fmt_bytes(res.output_size as f64),
                    res.output_size
                );
                println!("Frames:    {} ({:.3} s)", res.frames, res.duration_sec);
                println!(
                    "Payload:   video={} B | audio={} B | header={} B",
                    res.video_payload_bytes, res.audio_payload_bytes, res.header_bytes
                );
                println!(
                    "Bitrate:   total={} ({}/s) [video={}, audio={}]",
                    fmt_bps(res.total_bps),
                    fmt_bytes_si(c.total_bytes_per_sec() as f64),
                    fmt_bps(res.video_bps),
                    fmt_bps(res.audio_bps)
                );
                println!("SHA-256:   {}", res.sha256_hex);
                println!("Elapsed:   {:.3} s", res.elapsed_sec);
            }
            Ok(())
        }

        Commands::Decode {
            video,
            output,
            force,
            password,
            password_prompt,
            keyfile,
            preset,
            json,
            progress,
        } => {
            let (pw, kf) = resolve_secret_args(password, password_prompt, keyfile)?;
            let cb_ref: Option<&ProgressCb> = if progress {
                Some(&stderr_progress_cb)
            } else {
                None
            };

            let res = decode_with_hint(
                DecodeRequest {
                    source: video,
                    output_path: output,
                    force,
                    password: pw,
                    keyfile: kf,
                },
                preset.as_deref(),
                Some(cancel),
                cb_ref,
            )?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CoreError::Format(e.to_string()))?
                );
                return Ok(());
            }

            let s = &res.stream;
            println!("Decoded:   {} -> {}", res.video_path, res.output_path);
            println!(
                "Stream:    {}x{} @ {} fps | {} ({}) | {} Hz {} ch {}",
                s.width,
                s.height,
                s.fps,
                s.pix_fmt,
                s.vcodec.as_deref().unwrap_or(""),
                s.sample_rate,
                s.channels,
                s.pcm_fmt
            );
            if let Some(mode) = &res.stego_mode {
                let enc_label = if res.encrypted.unwrap_or(false) {
                    "AES-256-GCM VERIFIED"
                } else {
                    "unencrypted"
                };
                println!(
                    "Stego:     {mode} | {enc_label} | compression={}",
                    res.compression.as_deref().unwrap_or("none")
                );
            }
            println!(
                "Size:      {} ({} B)",
                fmt_bytes(res.file_size as f64),
                res.file_size
            );
            println!("Frames:    {}", res.frames_read);
            if let Some(rs_fixed) = res.rs_corrected_bytes {
                println!(
                    "FEC Fixed: {rs_fixed} B (dupes skipped: {}, corrupt skipped: {})",
                    res.duplicate_frames_skipped.unwrap_or(0),
                    res.corrupt_frames_skipped.unwrap_or(0)
                );
            }
            println!("SHA-256:   {} (VERIFIED)", res.sha256_hex);
            if let Some(preview) = &res.text_preview {
                println!("Text:      {preview:?}");
            }
            println!("Elapsed:   {:.3} s", res.elapsed_sec);
            Ok(())
        }

        Commands::Info {
            video,
            password,
            password_prompt,
            keyfile,
            preset,
            json,
        } => {
            let (pw, kf) = resolve_secret_args(password, password_prompt, keyfile)?;
            let res = inspect_with_hint(
                &video,
                pw.as_deref(),
                kf.as_deref(),
                preset.as_deref(),
                Some(cancel),
            )?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CoreError::Format(e.to_string()))?
                );
                return Ok(());
            }

            let s = &res.stream;
            let h = &res.header;
            println!(
                "File:      {} ({})",
                s.video_path,
                fmt_bytes(s.file_size_bytes as f64)
            );
            println!("Container: {}", s.container.as_deref().unwrap_or("unknown"));
            if let Some(mode) = &res.stego_mode {
                let enc_label = if res.encrypted.unwrap_or(false) {
                    "AES-256-GCM VERIFIED"
                } else {
                    "unencrypted"
                };
                println!(
                    "Stego:     {mode} | {enc_label} | compression={}",
                    res.compression.as_deref().unwrap_or("none")
                );
                println!(
                    "Video:     {}x{} @ {} fps | {} ({}) | {}",
                    s.width,
                    s.height,
                    s.fps,
                    s.pix_fmt,
                    s.vcodec.as_deref().unwrap_or(""),
                    s.pcm_fmt
                );
                println!(
                    "Payload:   {} | {} ({} B) | stored={}",
                    h.filename,
                    fmt_bytes(h.file_size as f64),
                    h.file_size,
                    fmt_bytes(res.stored_size.unwrap_or(0) as f64)
                );
                println!("SHA-256:   {}", h.sha256_hex);
            } else {
                let v_bps = (s.v_frame_bytes * u64::from(s.fps) * 8) as f64;
                let a_bps = (s.a_frame_bytes * u64::from(s.fps) * 8) as f64;
                println!(
                    "Video:     {}x{} @ {} fps | {} ({}) | {} B/frame ({})",
                    s.width,
                    s.height,
                    s.fps,
                    s.pix_fmt,
                    s.vcodec.as_deref().unwrap_or(""),
                    s.v_frame_bytes,
                    fmt_bps(v_bps)
                );
                println!(
                    "Audio:     {} Hz | {} ch | {} ({}) | {} B/frame ({})",
                    s.sample_rate,
                    s.channels,
                    s.pcm_fmt,
                    s.acodec.as_deref().unwrap_or(""),
                    s.a_frame_bytes,
                    fmt_bps(a_bps)
                );
                println!(
                    "Payload:   {} | {} ({} B)",
                    h.filename,
                    fmt_bytes(h.file_size as f64),
                    h.file_size
                );
                println!(
                    "Header:    v{} | flags={} | {} B",
                    h.version, h.flags, h.header_len
                );
                println!("SHA-256:   {}", h.sha256_hex);
            }
            Ok(())
        }

        Commands::Keygen {
            output,
            force,
            json,
        } => {
            let res = keygen(&output, force)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&res)
                        .map_err(|e| CoreError::Format(e.to_string()))?
                );
            } else {
                println!(
                    "Generated 256-bit keyfile: {} (mode 0600)",
                    res.keyfile_path
                );
                println!("Share this keyfile with the recipient over a separate secure channel.");
            }
            Ok(())
        }

        Commands::Capacity {
            duration,
            json,
            cfg,
        } => {
            let enc_cfg = build_config(
                &cfg.preset,
                ConfigOverrides {
                    width: cfg.width,
                    height: cfg.height,
                    fps: cfg.fps,
                    pix_fmt: cfg.pix_fmt,
                    vcodec: cfg.vcodec,
                    container: cfg.container,
                    sample_rate: cfg.sample_rate,
                    channels: cfg.channels,
                    pcm_fmt: cfg.pcm_fmt,
                    ..Default::default()
                },
            )?;
            let cap = capacity(&cfg.preset, &enc_cfg, duration);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&cap)
                        .map_err(|e| CoreError::Format(e.to_string()))?
                );
                return Ok(());
            }

            println!("Preset:    {}", cap.preset);
            match enc_cfg.mode.as_str() {
                "youtube" => {
                    println!(
                        "Video:     {}x{} @ {} fps | {} in {} | block={}x{} ({}x{} grid) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.vcodec,
                        enc_cfg.container,
                        enc_cfg.block_size,
                        enc_cfg.block_size,
                        enc_cfg.grid_cols(),
                        enc_cfg.grid_rows(),
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!(
                        "Audio:     silent {} Hz | {} ch | {}",
                        enc_cfg.sample_rate, enc_cfg.channels, enc_cfg.acodec
                    );
                }
                "stego-sei" => {
                    println!(
                        "Mode:      zero-reencode H.264/HEVC SEI user_data_unregistered injection"
                    );
                    println!("Note:      nominal 1 MB/s spread shown; actual limit is acceptable file-size growth");
                }
                "stego-perceptual" => {
                    println!(
                        "Video:     {}x{} @ {} fps | luma QIM {}x{} ({} b/blk, d={}) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.block_size,
                        enc_cfg.block_size,
                        enc_cfg.bits_per_block,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-dsss" => {
                    println!(
                        "Video:     {}x{} @ {} fps | DSSS 16x16 (T=4 temporal spread) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-jnd" => {
                    println!(
                        "Video:     {}x{} @ {} fps | JND-masked smooth QIM 16x16 (d={}) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-chroma" => {
                    println!(
                        "Video:     {}x{} @ {} fps | Cb/Cr chroma smooth QIM 16x16 (d={}) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-temporal" => {
                    println!(
                        "Video:     {}x{} @ {} fps | Temporal 4-frame QIM 16x16 (d={}) | RS(255,{}) x{}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.rs_codewords_per_frame()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-stdm" => {
                    println!(
                        "Video:     {}x{} @ {} fps | STDM 16x16 quadrant-Walsh (d={}) | RS(255,{}) ({} f/pkt)",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.frames_per_packet()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-jnd-wp" => {
                    println!(
                        "Video:     {}x{} @ {} fps | JND + Wet-Paper 8x20 GF(2) stripes (d={}) | RS(255,{}) ({} f/pkt)",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.frames_per_packet()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-dwt-svd" => {
                    println!(
                        "Video:     {}x{} @ {} fps | Cb/Cr 8x8 Haar DWT + 4x4 Jacobi SVD diff (d={}) | RS(255,{}) ({} f/pkt)",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.qim_delta,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.frames_per_packet()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-iss" => {
                    println!(
                        "Video:     {}x{} @ {} fps | Spatiotemporal 8x8x4 ISS quadrant-Walsh | RS(255,{}) ({} f/pkt)",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        255 - enc_cfg.rs_nsym,
                        enc_cfg.frames_per_packet()
                    );
                    println!("Audio:     copied untouched from cover video (-c:a copy)");
                }
                "stego-audio" => {
                    println!("Video:     stream-copied 100% untouched (-c:v copy)");
                    println!(
                        "Audio:     48 kHz stereo FFT pair-magnitude (6 bits/256-sample frame, RS(128,96))"
                    );
                }
                _ => {
                    println!(
                        "Video:     {}x{} @ {} fps | {} ({} B/px) | {} in {}",
                        enc_cfg.width,
                        enc_cfg.height,
                        enc_cfg.fps,
                        enc_cfg.pix_fmt,
                        enc_cfg.bpp(),
                        enc_cfg.vcodec,
                        enc_cfg.container
                    );
                    println!(
                        "Audio:     {} Hz | {} ch | {} ({} B/sample) | {} ({} samples/frame)",
                        enc_cfg.sample_rate,
                        enc_cfg.channels,
                        enc_cfg.pcm_fmt,
                        enc_cfg.bps(),
                        enc_cfg.acodec,
                        enc_cfg.samples_per_frame()
                    );
                }
            }
            println!(
                "Per frame: video={} B | audio={} B | total={} B ({})",
                cap.v_frame_bytes,
                cap.a_frame_bytes,
                cap.frame_capacity_bytes,
                fmt_bytes(cap.frame_capacity_bytes as f64)
            );
            println!(
                "Video rate: {} ({}/s)",
                fmt_bps(cap.video_bps),
                fmt_bytes_si(cap.video_bytes_per_sec as f64)
            );
            println!(
                "Audio rate: {} ({}/s)",
                fmt_bps(cap.audio_bps),
                fmt_bytes_si(cap.audio_bytes_per_sec as f64)
            );
            println!(
                "Total rate: {} ({}/s)",
                fmt_bps(cap.total_bps),
                fmt_bytes_si(cap.total_bytes_per_sec as f64)
            );
            println!(
                "Duration ({duration} s): {} ({}, {} B)",
                fmt_bytes_si(cap.total_bytes as f64),
                fmt_bytes(cap.total_bytes as f64),
                cap.total_bytes
            );
            Ok(())
        }

        Commands::Models { action } => match action {
            ModelsCommands::List { verify, json } => {
                let rep = models::list_models(verify);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rep)
                            .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else {
                    println!("Cache dir: {}", rep.cache_dir);
                    if rep.runtime.ready {
                        println!(
                            "Runtime:   Ready (PyTorch {}, device={}, videoseal_pkg={})",
                            rep.runtime.torch_version.as_deref().unwrap_or("?"),
                            rep.runtime.device.as_deref().unwrap_or("cpu"),
                            rep.runtime.has_videoseal
                        );
                    } else {
                        println!("Runtime:   Missing PyTorch runtime");
                        println!("Setup:     {}", rep.runtime.setup_command);
                    }
                    for m in &rep.models {
                        println!(
                            "  - {:<14} {:<16} {:>9}  {:?}  [{}]",
                            m.id,
                            m.preset,
                            fmt_bytes(m.size_bytes as f64),
                            m.weight_status,
                            m.license
                        );
                    }
                }
                Ok(())
            }
            ModelsCommands::Check { id, json } => {
                let rep = models::check_models(id.as_deref())?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rep)
                            .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else {
                    println!("Cache dir: {}", rep.cache_dir);
                    println!(
                        "Runtime:   {}",
                        if rep.runtime.ready {
                            format!(
                                "Ready (PyTorch {}, {})",
                                rep.runtime.torch_version.as_deref().unwrap_or("?"),
                                rep.runtime.device.as_deref().unwrap_or("cpu")
                            )
                        } else {
                            format!("Missing — run: {}", rep.runtime.setup_command)
                        }
                    );
                    for m in &rep.models {
                        println!(
                            "  - {:<14} weight={:?} usable={}",
                            m.id,
                            m.weight_status,
                            m.usable.unwrap_or(false)
                        );
                    }
                }
                if rep.ok {
                    Ok(())
                } else {
                    Err(CoreError::InvalidInput(
                        "One or more neural models or the PyTorch runtime are not ready"
                            .to_string(),
                    ))
                }
            }
            ModelsCommands::Download {
                id,
                force,
                progress,
                json,
            } => {
                let cb_ref: Option<&ProgressCb> = if progress {
                    Some(&stderr_progress_cb)
                } else {
                    None
                };
                let res = models::download_model(&id, force, Some(cancel), cb_ref)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&res)
                            .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else {
                    println!(
                        "{}: {} ({} B, SHA-256 verified)",
                        if res.already_cached {
                            "Already cached"
                        } else {
                            "Downloaded"
                        },
                        res.local_path,
                        res.size_bytes
                    );
                }
                Ok(())
            }
            ModelsCommands::Verify { id, json } => {
                let rep = models::verify_models(id.as_deref())?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rep)
                            .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else {
                    for r in &rep.results {
                        println!("  - {:<14} {:?}", r.id, r.weight_status);
                    }
                }
                if rep.ok {
                    Ok(())
                } else {
                    Err(CoreError::Format(
                        "One or more models are missing or failed SHA-256 verification".to_string(),
                    ))
                }
            }
            ModelsCommands::Remove { id, json } => {
                let res = models::remove_model(&id)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&res)
                            .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else if res.removed {
                    println!("Removed model {} from {}", res.id, res.path);
                } else {
                    println!("Model {} was not cached at {}", res.id, res.path);
                }
                Ok(())
            }
            ModelsCommands::Path { json } => {
                let p = models::models_dir();
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "cache_dir": p.to_string_lossy()
                        }))
                        .map_err(|e| CoreError::Format(e.to_string()))?
                    );
                } else {
                    println!("{}", p.display());
                }
                Ok(())
            }
        },
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cancel = CancelToken::new();
    let cancel_handler = cancel.clone();
    let _ = ctrlc::set_handler(move || {
        cancel_handler.cancel();
    });

    match run(cli, &cancel) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CoreError::Cancelled) => {
            eprintln!("error: interrupted");
            ExitCode::from(130)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

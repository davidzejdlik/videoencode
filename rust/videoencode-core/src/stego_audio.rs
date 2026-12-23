use std::collections::HashMap;
use std::f64::consts::{PI, TAU};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use crc32fast::Hasher as Crc32;
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::presets::{preset_config, EncodeConfig};
use crate::progress::{
    check_cancel, emit_progress, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo, InspectResult,
    StreamInfo,
};
use crate::rs_codec::{rs_decode_block, rs_encode_block};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, pack_envelope, sanitize_output_filename,
    unpack_envelope,
};
use crate::tools::{configure_hidden, require_tool};

pub const AUDIO_MAGIC: &[u8; 4] = b"VSA1";
pub const AUDIO_VERSION: u8 = 1;
pub const AUDIO_PROFILE_ID: u8 = 1;
pub const AUDIO_HDR_SIZE: usize = 22;
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_FFT_N: usize = 256;
pub const AUDIO_BIN_START: usize = 8; // 1.5 kHz
pub const AUDIO_BITS_PER_FRAME: usize = 6;
pub const AUDIO_PAIRS_PER_BIT: usize = 4;
pub const AUDIO_NUM_PAIRS: usize = AUDIO_BITS_PER_FRAME * AUDIO_PAIRS_PER_BIT; // 24
pub const AUDIO_RS_DATA: usize = 96;
pub const AUDIO_RS_NSYM: usize = 32;
pub const AUDIO_RS_CW_LEN: usize = AUDIO_RS_DATA + AUDIO_RS_NSYM; // 128 bytes
pub const AUDIO_PAYLOAD_CAP: usize = AUDIO_RS_DATA - AUDIO_HDR_SIZE; // 74 bytes
pub const AUDIO_SYNC_BITS: usize = 16;
pub const AUDIO_PKT_TOTAL_BITS: usize = AUDIO_SYNC_BITS + AUDIO_RS_CW_LEN * 8; // 1040 bits
pub const AUDIO_FRAMES_PER_PKT: usize = AUDIO_PKT_TOTAL_BITS.div_ceil(AUDIO_BITS_PER_FRAME); // 174
const AUDIO_ALPHA: f64 = 0.35;
const AUDIO_MIN_BASE: f64 = 0.0008;
const AUDIO_FADE_LEN: usize = 16;

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn from_seed(channel_seed: &[u8; 32], domain: &[u8], index: u32) -> Self {
        let mut h = Sha256::new();
        h.update(channel_seed);
        h.update(domain);
        h.update(index.to_le_bytes());
        let d = h.finalize();
        Self {
            state: u64::from_le_bytes(d[0..8].try_into().unwrap()),
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

struct AudioPlan {
    signs: [f64; AUDIO_NUM_PAIRS],
    sync_word: u16,
    fade: [f64; AUDIO_FFT_N],
}

fn build_plan(seed: &[u8; 32]) -> AudioPlan {
    let mut rng = SplitMix64::from_seed(seed, b"audio_signs", 0);
    let mut signs = [1.0f64; AUDIO_NUM_PAIRS];
    for slot in &mut signs {
        if (rng.next_u64() & 1) != 0 {
            *slot = -1.0;
        }
    }
    let mut srng = SplitMix64::from_seed(seed, b"audio_sync", 0);
    let sync_word = (srng.next_u64() & 0xFFFF) as u16;

    let mut fade = [1.0f64; AUDIO_FFT_N];
    for i in 0..AUDIO_FADE_LEN {
        let w = 0.5 * (1.0 - (PI * (i as f64 + 0.5) / AUDIO_FADE_LEN as f64).cos());
        fade[i] = w;
        fade[AUDIO_FFT_N - 1 - i] = w;
    }

    AudioPlan {
        signs,
        sync_word,
        fade,
    }
}

/// Self-contained radix-2 Cooley-Tukey FFT on 256 complex samples.
fn fft_256(re: &mut [f64; 256], im: &mut [f64; 256], inverse: bool) {
    let mut j = 0usize;
    for i in 1..256usize {
        let mut bit = 128usize;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    let sign = if inverse { 1.0 } else { -1.0 };
    while len <= 256 {
        let half = len / 2;
        let angle = sign * TAU / (len as f64);
        let wlen_re = angle.cos();
        let wlen_im = angle.sin();
        let mut i = 0usize;
        while i < 256 {
            let mut wre = 1.0f64;
            let mut wim = 0.0f64;
            for k in 0..half {
                let u_re = re[i + k];
                let u_im = im[i + k];
                let vr = re[i + k + half] * wre - im[i + k + half] * wim;
                let vi = re[i + k + half] * wim + im[i + k + half] * wre;
                re[i + k] = u_re + vr;
                im[i + k] = u_im + vi;
                re[i + k + half] = u_re - vr;
                im[i + k + half] = u_im - vi;
                let next_re = wre * wlen_re - wim * wlen_im;
                wim = wre * wlen_im + wim * wlen_re;
                wre = next_re;
            }
            i += len;
        }
        len <<= 1;
    }
    if inverse {
        let inv = 1.0 / 256.0;
        for i in 0..256 {
            re[i] *= inv;
            im[i] *= inv;
        }
    }
}

fn embed_bits_in_frame(
    frame_mono: &[f64; 256],
    bits: &[u8; AUDIO_BITS_PER_FRAME],
    plan: &AudioPlan,
) -> [f64; 256] {
    let mut re = *frame_mono;
    let mut im = [0.0f64; 256];
    fft_256(&mut re, &mut im, false);

    let mut dre = [0.0f64; 256];
    let mut dim = [0.0f64; 256];

    for (bit_i, &bit) in bits.iter().enumerate() {
        let s = if bit != 0 { 1.0 } else { -1.0 };
        for p in 0..AUDIO_PAIRS_PER_BIT {
            let pair_idx = bit_i * AUDIO_PAIRS_PER_BIT + p;
            let k_a = AUDIO_BIN_START + pair_idx * 2;
            let k_b = k_a + 1;

            let mag_a = re[k_a].hypot(im[k_a]);
            let mag_b = re[k_b].hypot(im[k_b]);
            let base = (0.5 * (mag_a + mag_b)).max(AUDIO_MIN_BASE);
            let want_a_high = (s * plan.signs[pair_idx]) > 0.0;
            let tgt_a = if want_a_high {
                base * (1.0 + AUDIO_ALPHA)
            } else {
                base * (1.0 - AUDIO_ALPHA)
            };
            let tgt_b = if want_a_high {
                base * (1.0 - AUDIO_ALPHA)
            } else {
                base * (1.0 + AUDIO_ALPHA)
            };

            let (cos_a, sin_a) = if mag_a > 1e-9 {
                (re[k_a] / mag_a, im[k_a] / mag_a)
            } else {
                (1.0, 0.0)
            };
            let (cos_b, sin_b) = if mag_b > 1e-9 {
                (re[k_b] / mag_b, im[k_b] / mag_b)
            } else {
                (1.0, 0.0)
            };

            let da_re = tgt_a * cos_a - re[k_a];
            let da_im = tgt_a * sin_a - im[k_a];
            let db_re = tgt_b * cos_b - re[k_b];
            let db_im = tgt_b * sin_b - im[k_b];

            dre[k_a] = da_re;
            dim[k_a] = da_im;
            dre[k_b] = db_re;
            dim[k_b] = db_im;

            // Hermitian conjugate symmetry for real inverse FFT
            dre[256 - k_a] = da_re;
            dim[256 - k_a] = -da_im;
            dre[256 - k_b] = db_re;
            dim[256 - k_b] = -db_im;
        }
    }

    fft_256(&mut dre, &mut dim, true);
    let mut delta = [0.0f64; 256];
    for i in 0..256 {
        delta[i] = dre[i] * plan.fade[i];
    }
    delta
}

fn score_frame(frame_mono: &[f64; 256], plan: &AudioPlan) -> [f64; AUDIO_BITS_PER_FRAME] {
    let mut re = *frame_mono;
    let mut im = [0.0f64; 256];
    fft_256(&mut re, &mut im, false);

    let mut scores = [0.0f64; AUDIO_BITS_PER_FRAME];
    for (bit_i, slot) in scores.iter_mut().enumerate() {
        let mut acc = 0.0f64;
        for p in 0..AUDIO_PAIRS_PER_BIT {
            let pair_idx = bit_i * AUDIO_PAIRS_PER_BIT + p;
            let k_a = AUDIO_BIN_START + pair_idx * 2;
            let k_b = k_a + 1;
            let mag_a = re[k_a].hypot(im[k_a]);
            let mag_b = re[k_b].hypot(im[k_b]);
            let denom = (mag_a + mag_b).max(1e-6);
            acc += plan.signs[pair_idx] * ((mag_a - mag_b) / denom);
        }
        *slot = acc;
    }
    scores
}

fn encode_audio_packet(payload: &[u8], pkt_idx: u32, total_pkts: u32) -> Result<Vec<u8>> {
    if payload.len() > AUDIO_PAYLOAD_CAP {
        return Err(CoreError::InvalidInput(format!(
            "Audio packet payload ({} B) exceeds capacity ({} B)",
            payload.len(),
            AUDIO_PAYLOAD_CAP
        )));
    }
    let mut crc = Crc32::new();
    crc.update(payload);
    let crc_val = crc.finalize();

    let mut data = vec![0u8; AUDIO_RS_DATA];
    data[0..4].copy_from_slice(AUDIO_MAGIC);
    data[4] = AUDIO_VERSION;
    data[5] = AUDIO_PROFILE_ID;
    data[6] = AUDIO_RS_NSYM as u8;
    data[7] = 0;
    data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    data[18..22].copy_from_slice(&crc_val.to_le_bytes());
    data[AUDIO_HDR_SIZE..AUDIO_HDR_SIZE + payload.len()].copy_from_slice(payload);

    rs_encode_block(&data, AUDIO_RS_NSYM)
}

#[derive(Debug, Clone)]
struct DecodedPacket {
    pkt_idx: u32,
    total_pkts: u32,
    payload: Vec<u8>,
    rs_corrected: usize,
}

fn try_decode_audio_cw(cw: &[u8]) -> Option<DecodedPacket> {
    let (data, rs_fixed) = rs_decode_block(cw, AUDIO_RS_NSYM).ok()?;
    if data.len() < AUDIO_HDR_SIZE {
        return None;
    }
    if &data[0..4] != AUDIO_MAGIC
        || data[4] != AUDIO_VERSION
        || data[5] != AUDIO_PROFILE_ID
        || data[6] as usize != AUDIO_RS_NSYM
    {
        return None;
    }
    let pkt_idx = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let total_pkts = u32::from_le_bytes(data[12..16].try_into().unwrap());
    let payload_len = u16::from_le_bytes(data[16..18].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(data[18..22].try_into().unwrap());
    if total_pkts == 0 || pkt_idx >= total_pkts || AUDIO_HDR_SIZE + payload_len > data.len() {
        return None;
    }
    let payload = &data[AUDIO_HDR_SIZE..AUDIO_HDR_SIZE + payload_len];
    let mut crc = Crc32::new();
    crc.update(payload);
    if crc.finalize() != expected_crc {
        return None;
    }
    Some(DecodedPacket {
        pkt_idx,
        total_pkts,
        payload: payload.to_vec(),
        rs_corrected: rs_fixed,
    })
}

fn packet_to_bits(cw: &[u8], sync_word: u16) -> Vec<u8> {
    let mut bits = Vec::with_capacity(AUDIO_PKT_TOTAL_BITS);
    for i in (0..AUDIO_SYNC_BITS).rev() {
        bits.push(((sync_word >> i) & 1) as u8);
    }
    for &b in cw {
        for shift in (0..8).rev() {
            bits.push((b >> shift) & 1);
        }
    }
    bits
}

fn decode_cover_audio_f32(
    ffmpeg: &Path,
    path: &Path,
    cancel: Option<&CancelToken>,
) -> Result<Vec<f32>> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-ac",
            "2",
            "-ar",
            &AUDIO_SAMPLE_RATE.to_string(),
            "-f",
            "f32le",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdout = guard.child.stdout.take().expect("audio dec stdout");
    let mut stderr = guard.child.stderr.take().expect("audio dec stderr");
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });
    let mut raw = Vec::new();
    stdout.read_to_end(&mut raw)?;
    let status = guard.wait()?;
    let err = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    if !status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "FFmpeg audio decode failed: {}",
            err.trim()
        )));
    }
    let sample_count = raw.len() / 4;
    let mut samples = Vec::with_capacity(sample_count);
    for &chunk in raw.as_chunks::<4>().0 {
        samples.push(f32::from_le_bytes(chunk));
    }
    Ok(samples)
}

fn stream_info_audio(info: &BasicProbeInfo) -> StreamInfo {
    let bytes_per_sec = ((AUDIO_PAYLOAD_CAP as f64) * (AUDIO_SAMPLE_RATE as f64)
        / ((AUDIO_FRAMES_PER_PKT * AUDIO_FFT_N) as f64))
        .round() as u64;
    StreamInfo {
        video_path: info.video_path.clone(),
        container: if info.container.is_empty() {
            None
        } else {
            Some(info.container.clone())
        },
        file_size_bytes: info.file_size_bytes,
        duration_sec: info.duration_sec,
        width: info.width,
        height: info.height,
        fps: info.fps,
        pix_fmt: info.pix_fmt.clone(),
        vcodec: if info.vcodec.is_empty() {
            None
        } else {
            Some(info.vcodec.clone())
        },
        sample_rate: AUDIO_SAMPLE_RATE,
        channels: 2,
        pcm_fmt: "audio-fft-256/6bpf/rs128-96".to_string(),
        acodec: if info.acodec.is_empty() {
            None
        } else {
            Some(info.acodec.clone())
        },
        v_frame_bytes: 0,
        a_frame_bytes: (bytes_per_sec / u64::from(info.fps.max(1))).max(1),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn encode_audio_file(
    input_path: Option<&Path>,
    cover_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    text_data: Option<&str>,
    text_filename: Option<&str>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    repeats: usize,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    let t0 = Instant::now();
    check_cancel(cancel)?;
    let ffmpeg = require_tool("ffmpeg")?;
    let info = probe_basic_video(cover_path)?;
    if info.acodec.is_empty() {
        return Err(CoreError::InvalidInput(
            "stego-audio requires a cover video with an audio track".to_string(),
        ));
    }

    let (raw_bytes, in_name, is_text, in_display) = match text_data {
        Some(txt) => (
            txt.as_bytes().to_vec(),
            text_filename.unwrap_or("message.txt").to_string(),
            true,
            "<inline text>".to_string(),
        ),
        None => {
            let p = input_path.ok_or_else(|| {
                CoreError::InvalidInput(
                    "Provide either an input file path or --text <message>".to_string(),
                )
            })?;
            if !p.is_file() {
                return Err(CoreError::NotFound(p.to_path_buf()));
            }
            let data = fs::read(p)?;
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("payload.bin")
                .to_string();
            (data, name, false, p.to_string_lossy().into_owned())
        }
    };

    emit_progress(
        progress_cb,
        ProgressEvent::simple("preparing", 0.0, "Compressing and encrypting payload..."),
    );
    let (envelope_blob, env_meta) =
        pack_envelope(&raw_bytes, &in_name, is_text, password, keyfile)?;
    let unique_pkts = envelope_blob.len().div_ceil(AUDIO_PAYLOAD_CAP).max(1);
    let seed = derive_channel_seed(password, keyfile)?;
    let plan = build_plan(&seed);

    let mut samples = decode_cover_audio_f32(&ffmpeg, cover_path, cancel)?;
    let total_stereo_frames = samples.len() / 2;
    let total_fft_frames = total_stereo_frames / AUDIO_FFT_N;
    let min_fft_frames = unique_pkts * AUDIO_FRAMES_PER_PKT;
    if total_fft_frames < min_fft_frames {
        let need_sec = (min_fft_frames * AUDIO_FFT_N) as f64 / f64::from(AUDIO_SAMPLE_RATE);
        let have_sec = total_stereo_frames as f64 / f64::from(AUDIO_SAMPLE_RATE);
        return Err(CoreError::InvalidInput(format!(
            "Cover audio is too short ({have_sec:.2}s) for stego-audio payload: \
             need at least {need_sec:.2}s ({unique_pkts} packets × {AUDIO_FRAMES_PER_PKT} FFT frames)."
        )));
    }

    let pkt_bits_list: Vec<Vec<u8>> = (0..unique_pkts)
        .map(|i| {
            let start = i * AUDIO_PAYLOAD_CAP;
            let end = (start + AUDIO_PAYLOAD_CAP).min(envelope_blob.len());
            let cw = encode_audio_packet(&envelope_blob[start..end], i as u32, unique_pkts as u32)?;
            Ok(packet_to_bits(&cw, plan.sync_word))
        })
        .collect::<Result<Vec<_>>>()?;

    let repeats = repeats.max(1);
    let max_reps = (total_fft_frames / min_fft_frames).max(1);
    let actual_repeats = repeats.min(max_reps);
    let total_embed_pkts = unique_pkts * actual_repeats;

    emit_progress(
        progress_cb,
        ProgressEvent::simple(
            "embedding",
            30.0,
            "Modulating FFT frequency pairs in audio...",
        ),
    );

    let mut mono = [0.0f64; AUDIO_FFT_N];
    let mut bits_arr = [0u8; AUDIO_BITS_PER_FRAME];
    for rep_pkt in 0..total_embed_pkts {
        check_cancel(cancel)?;
        let p_bits = &pkt_bits_list[rep_pkt % unique_pkts];
        let base_fft = rep_pkt * AUDIO_FRAMES_PER_PKT;
        for f in 0..AUDIO_FRAMES_PER_PKT {
            let s_off = (base_fft + f) * AUDIO_FFT_N;
            for i in 0..AUDIO_FFT_N {
                let l = f64::from(samples[(s_off + i) * 2]);
                let r = f64::from(samples[(s_off + i) * 2 + 1]);
                mono[i] = 0.5 * (l + r);
            }
            for (bi, slot) in bits_arr.iter_mut().enumerate() {
                let idx = f * AUDIO_BITS_PER_FRAME + bi;
                *slot = if idx < p_bits.len() { p_bits[idx] } else { 0 };
            }
            let delta = embed_bits_in_frame(&mono, &bits_arr, &plan);
            for (i, &dv) in delta.iter().enumerate() {
                let li = (s_off + i) * 2;
                let ri = li + 1;
                samples[li] = (f64::from(samples[li]) + dv).clamp(-1.0, 1.0) as f32;
                samples[ri] = (f64::from(samples[ri]) + dv).clamp(-1.0, 1.0) as f32;
            }
        }
    }

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    emit_progress(
        progress_cb,
        ProgressEvent::simple("muxing", 75.0, "Muxing untouched video with stego audio..."),
    );

    let mut mux_cmd = Command::new(&ffmpeg);
    mux_cmd
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(cover_path)
        .args([
            "-f",
            "f32le",
            "-ar",
            &AUDIO_SAMPLE_RATE.to_string(),
            "-ac",
            "2",
            "-i",
            "pipe:0",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-shortest",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(output_path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut mux_cmd);

    let child = mux_cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdin = guard.child.stdin.take().expect("audio mux stdin");
    let mut stderr = guard.child.stderr.take().expect("audio mux stderr");
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });
    let mut byte_buf = Vec::with_capacity(samples.len() * 4);
    for &s in &samples {
        byte_buf.extend_from_slice(&s.to_le_bytes());
    }
    let _ = stdin.write_all(&byte_buf);
    drop(stdin);
    let status = guard.wait()?;
    let err = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    if !status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "FFmpeg stego-audio mux failed: {}",
            err.trim()
        )));
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = total_stereo_frames as f64 / f64::from(AUDIO_SAMPLE_RATE);
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Audio stego embedding complete."),
    );

    let mut out_cfg = preset_config("stego-audio").unwrap_or_else(|_| config.clone());
    out_cfg.width = info.width;
    out_cfg.height = info.height;
    out_cfg.fps = info.fps;

    Ok(EncodeResult {
        input_path: in_display,
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: Some(cover_path.to_string_lossy().into_owned()),
        input_size: env_meta.original_size,
        output_size,
        sha256_hex: env_meta.sha256_hex,
        header_bytes: (env_meta.envelope_size - env_meta.stored_size) as usize,
        frames: info.nb_frames.unwrap_or(0),
        duration_sec,
        video_payload_bytes: 0,
        audio_payload_bytes: env_meta.envelope_size,
        video_bps: 0.0,
        audio_bps: net_bps,
        total_bps: net_bps,
        elapsed_sec: elapsed,
        config: out_cfg,
        stego_mode: Some("stego-audio".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_pkts),
        embedded_frames: Some(total_embed_pkts * AUDIO_FRAMES_PER_PKT),
        repeats: Some(actual_repeats),
        crf: None,
    })
}

fn collect_audio_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(Vec<u8>, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    if info.acodec.is_empty() {
        return Err(CoreError::Format(
            "No audio track available for stego-audio decoding".to_string(),
        ));
    }
    let samples = decode_cover_audio_f32(&ffmpeg, video_path, cancel)?;
    let total_stereo = samples.len() / 2;
    let mut mono_all = Vec::with_capacity(total_stereo);
    for i in 0..total_stereo {
        mono_all.push(0.5 * (f64::from(samples[i * 2]) + f64::from(samples[i * 2 + 1])));
    }

    let seed = derive_channel_seed(password, keyfile)?;
    let plan = build_plan(&seed);
    let mut sync_bits = [0u8; AUDIO_SYNC_BITS];
    for (i, slot) in sync_bits.iter_mut().enumerate() {
        *slot = ((plan.sync_word >> (AUDIO_SYNC_BITS - 1 - i)) & 1) as u8;
    }

    // Try quarter-frame offsets to absorb AAC priming delay cleanly
    for off in [0usize, 64, 128, 192] {
        check_cancel(cancel)?;
        if mono_all.len() < off + AUDIO_FRAMES_PER_PKT * AUDIO_FFT_N {
            continue;
        }
        let n_fft = (mono_all.len() - off) / AUDIO_FFT_N;
        let mut all_bits = Vec::with_capacity(n_fft * AUDIO_BITS_PER_FRAME);
        let mut frame = [0.0f64; AUDIO_FFT_N];
        for f in 0..n_fft {
            let s = off + f * AUDIO_FFT_N;
            frame.copy_from_slice(&mono_all[s..s + AUDIO_FFT_N]);
            let sc = score_frame(&frame, &plan);
            for &v in &sc {
                all_bits.push(if v >= 0.0 { 1u8 } else { 0u8 });
            }
        }

        let mut found: HashMap<u32, DecodedPacket> = HashMap::new();
        let mut expected_total: Option<u32> = None;
        let mut rs_fixed = 0usize;
        let mut dupes = 0usize;
        let mut corrupt = 0usize;

        let mut pos = 0usize;
        while pos + AUDIO_PKT_TOTAL_BITS <= all_bits.len() {
            // Check sync word with Hamming distance <= 2
            let mut errs = 0usize;
            for i in 0..AUDIO_SYNC_BITS {
                if all_bits[pos + i] != sync_bits[i] {
                    errs += 1;
                    if errs > 2 {
                        break;
                    }
                }
            }
            if errs <= 2 {
                let cw_start = pos + AUDIO_SYNC_BITS;
                let mut cw = [0u8; AUDIO_RS_CW_LEN];
                for bi in 0..(AUDIO_RS_CW_LEN * 8) {
                    if all_bits[cw_start + bi] != 0 {
                        cw[bi >> 3] |= 1u8 << (7 - (bi & 7));
                    }
                }
                if let Some(pkt) = try_decode_audio_cw(&cw) {
                    if expected_total.is_none() {
                        expected_total = Some(pkt.total_pkts);
                    }
                    if let std::collections::hash_map::Entry::Vacant(e) = found.entry(pkt.pkt_idx) {
                        rs_fixed += pkt.rs_corrected;
                        e.insert(pkt);
                    } else {
                        dupes += 1;
                    }
                    if let Some(tot) = expected_total {
                        if found.len() == tot as usize {
                            let mut blob = Vec::new();
                            for idx in 0..tot {
                                blob.extend_from_slice(&found[&idx].payload);
                            }
                            return Ok((blob, info, rs_fixed, dupes, corrupt));
                        }
                    }
                    pos += AUDIO_FRAMES_PER_PKT * AUDIO_BITS_PER_FRAME;
                    continue;
                } else {
                    corrupt += 1;
                }
            }
            // Advance by 1 FFT frame (6 bits) because packets start on frame boundaries
            pos += AUDIO_BITS_PER_FRAME;
        }
    }

    Err(CoreError::Format(
        "No valid stego-audio payload found in audio track".to_string(),
    ))
}

pub fn inspect_audio_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, info, _, _, _) =
        collect_audio_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    let si = stream_info_audio(&info);
    Ok(InspectResult {
        header: HeaderInfo {
            version: 1,
            flags: u16::from(env.flags),
            file_size: env.orig_size,
            v_frame_bytes: 0,
            a_frame_bytes: si.a_frame_bytes,
            sha256_hex: env.sha256_hex(),
            filename: env.filename,
            header_len: 0,
        },
        stream: si,
        stego_mode: Some("stego-audio".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_audio_video(
    video_path: &Path,
    output_path: Option<&Path>,
    force: bool,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<DecodeResult> {
    let t0 = Instant::now();
    emit_progress(
        progress_cb,
        ProgressEvent::simple("decoding", 30.0, "Scanning audio FFT spectrum..."),
    );
    let (blob, info, rs_fixed, dupes, corrupt) =
        collect_audio_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    let default_name = if env.is_text {
        "message.txt"
    } else {
        "extracted.bin"
    };
    let safe_name = sanitize_output_filename(&env.filename, default_name);
    let dest = match output_path {
        None => std::env::current_dir()?.join(&safe_name),
        Some(c) if c.is_dir() => c.join(&safe_name),
        Some(c) => c.to_path_buf(),
    };
    atomic_write_bytes(&dest, &env.payload, force)?;
    let text_preview = if env.is_text {
        let end = env.payload.len().min(512);
        Some(String::from_utf8_lossy(&env.payload[..end]).into_owned())
    } else {
        None
    };
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(AUDIO_PAYLOAD_CAP) * AUDIO_FRAMES_PER_PKT,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        filename: safe_name,
        stream: stream_info_audio(&info),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some("stego-audio".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

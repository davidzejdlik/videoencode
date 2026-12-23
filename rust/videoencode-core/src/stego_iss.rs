use std::collections::HashMap;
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
    check_cancel, emit_progress, round1, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, read_exact_or_eof, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::rs_codec::{decode_soft_erasure_rs, encode_interleaved_rs};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, pack_envelope, sanitize_output_filename,
    unpack_envelope,
};
use crate::tools::{
    bt709_color_args, bt709_decode_color_args, build_hwaccel_decode_args,
    build_video_encode_args_with_policy, configure_hidden, require_tool, EncodeMediaPolicy,
};

pub const ISS_MAGIC: &[u8; 4] = b"VSI1";
pub const ISS_VERSION: u8 = 1;
pub const ISS_PROFILE_ID: u8 = 0x13;
pub const ISS_HDR_SIZE: usize = 22;
pub const ISS_BLOCK_SIZE: usize = 8;
pub const ISS_GOP: usize = 4;
pub const ISS_RS_NSYM: usize = 112; // RS(255, 143) -> 121 B net payload
const ISS_CODEWORD_BITS: usize = 255 * 8;
const ISS_TAU: [i32; 4] = [1, -1, -1, 1];
const ISS_LAMBDA: f64 = 0.25;
const ISS_MIN_PIXEL_Y: u8 = 32;
const ISS_MIN_PIXEL_Y_DEC: u8 = 30;
const ISS_MIN_MEAN_HARD: f64 = 24.0;
const ISS_E_INTRA_HI: f64 = 4.0;
const ISS_E_INTRA_LO: f64 = 2.6;
const ISS_SAD_PERP_HI: f64 = 18.0;
const ISS_SAD_PERP_LO: f64 = 20.0;
const ISS_HUBER_CAP: f64 = 8.0;
const TV_MIN: i32 = 32;
const TV_MAX: i32 = 235;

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

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            slice.swap(i, j);
        }
    }
}

#[inline]
fn splitmix_hash2(seed_key: u64, a: u64, b: u64) -> u64 {
    let mut z = seed_key
        .wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(b.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub fn iss_frames_per_packet(width: u32, height: u32) -> usize {
    let cols = (width as usize) / ISS_BLOCK_SIZE;
    let rows = (height as usize) / ISS_BLOCK_SIZE;
    if cols * rows >= 24_000 {
        48
    } else {
        60
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IssGeometry {
    pub width: u32,
    pub height: u32,
    pub cols: usize,
    pub rows: usize,
    pub num_blocks: usize,
    pub frames_per_packet: usize,
    pub gops_per_packet: usize,
    pub rs_data_bytes: usize,
    pub payload_cap: usize,
}

impl IssGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let cols = (width as usize) / ISS_BLOCK_SIZE;
        let rows = (height as usize) / ISS_BLOCK_SIZE;
        let num_blocks = cols * rows;
        if num_blocks < 400 {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} too small for stego-iss"
            )));
        }
        let frames_per_packet = iss_frames_per_packet(width, height);
        let rs_data_bytes = 255 - rs_nsym;
        let payload_cap = rs_data_bytes.saturating_sub(ISS_HDR_SIZE);
        Ok(Self {
            width,
            height,
            cols,
            rows,
            num_blocks,
            frames_per_packet,
            gops_per_packet: frames_per_packet / ISS_GOP,
            rs_data_bytes,
            payload_cap,
        })
    }
}

struct IssPlan {
    seed_key: u64,
    block_perm: Vec<usize>,
    gop_offsets: Vec<usize>,
}

fn build_plan(geom: &IssGeometry, seed: &[u8; 32]) -> IssPlan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"iss_v1_key");
    let d = h.finalize();
    let seed_key = u64::from_le_bytes(d[0..8].try_into().unwrap());
    let mut perm_rng = SplitMix64::from_seed(seed, b"iss_v1_perm", 0);
    let mut block_perm: Vec<usize> = (0..geom.num_blocks).collect();
    perm_rng.shuffle(&mut block_perm);
    let mut gop_rng = SplitMix64::from_seed(seed, b"iss_v1_gop", 0);
    let gop_offsets: Vec<usize> = (0..geom.gops_per_packet)
        .map(|_| (gop_rng.next_u64() as usize) % ISS_CODEWORD_BITS)
        .collect();
    IssPlan {
        seed_key,
        block_perm,
        gop_offsets,
    }
}

#[inline]
fn walsh_quad(r: usize, c: usize) -> i32 {
    if (r < 4) == (c < 4) {
        1
    } else {
        -1
    }
}

#[inline]
fn block_stats_8(y: &[u8], base: usize, w: usize) -> (u8, f64, f64) {
    let mut mn = 255u8;
    let mut sy = 0u32;
    let mut g = 0u32;
    let mut ro = base;
    for r in 0..8 {
        let row = &y[ro..ro + 8];
        for c in 0..8 {
            let px = row[c];
            if px < mn {
                mn = px;
            }
            sy += u32::from(px);
            if c > 0 {
                g += (i32::from(px) - i32::from(row[c - 1])).unsigned_abs();
            }
            if r > 0 {
                g += (i32::from(px) - i32::from(y[ro - w + c])).unsigned_abs();
            }
        }
        ro += w;
    }
    (
        mn,
        f64::from(sy) * (1.0 / 64.0),
        f64::from(g) * (1.0 / 56.0),
    )
}

#[inline]
fn count_eligible_8(y: &[u8], geom: &IssGeometry, min_y: u8, e_thr: f64) -> usize {
    let w = geom.width as usize;
    let mut cnt = 0usize;
    for br in 0..geom.rows {
        let rb = br * 8 * w;
        for bc in 0..geom.cols {
            let (mn, me, ei) = block_stats_8(y, rb + bc * 8, w);
            if mn >= min_y && me > ISS_MIN_MEAN_HARD && ei >= e_thr {
                cnt += 1;
            }
        }
    }
    cnt
}

#[inline]
fn min_dry(geom: &IssGeometry) -> usize {
    (geom.num_blocks / 400).max(16)
}

fn embed_gop_iss(
    frames: &mut [&mut [u8]; 4],
    packet_bytes: &[u8],
    gop_idx: usize,
    geom: &IssGeometry,
    plan: &IssPlan,
) {
    let w = geom.width as usize;
    let cols = geom.cols;
    let g_off = plan.gop_offsets[gop_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * w + (blk_idx % cols) * 8;
        let mut min_all = 255u8;
        let mut min_mean = 255.0f64;
        let mut max_mean = 0.0f64;
        let mut min_e = f64::MAX;
        for f in frames.iter() {
            let (mn, me, ei) = block_stats_8(f, base, w);
            min_all = min_all.min(mn);
            min_mean = min_mean.min(me);
            max_mean = max_mean.max(me);
            min_e = min_e.min(ei);
        }
        if min_all < ISS_MIN_PIXEL_Y
            || min_mean <= ISS_MIN_MEAN_HARD
            || min_e < ISS_E_INTRA_HI
            || (max_mean - min_mean) > 32.0
        {
            continue;
        }
        let mut corr = 0i32;
        let mut ro_off = 0usize;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_off + c;
                let tv = i32::from(frames[0][idx])
                    - i32::from(frames[1][idx])
                    - i32::from(frames[2][idx])
                    + i32::from(frames[3][idx]);
                corr += tv * walsh_quad(r, c);
            }
            ro_off += w;
        }
        let s_k = f64::from(corr) * (1.0 / 256.0);
        let p0 = f64::from(corr) * (1.0 / 64.0);
        let mut sad_perp = 0.0f64;
        ro_off = 0;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_off + c;
                let tv = f64::from(
                    i32::from(frames[0][idx])
                        - i32::from(frames[1][idx])
                        - i32::from(frames[2][idx])
                        + i32::from(frames[3][idx]),
                );
                sad_perp += (tv - p0 * f64::from(walsh_quad(r, c))).abs();
            }
            ro_off += w;
        }
        if sad_perp * (1.0 / 64.0) > ISS_SAD_PERP_HI {
            continue;
        }

        let bit_i = (perm_slot + g_off) % ISS_CODEWORD_BITS;
        let bit = (packet_bytes[bit_i >> 3] >> (7 - (bit_i & 7))) & 1;
        let chip = if (splitmix_hash2(key, gop_idx as u64, blk_idx as u64) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let b_sign = if bit != 0 { 1.0 } else { -1.0 } * chip;
        let alpha_max = if min_mean >= 48.0 { 3.0 } else { 2.0 };
        let delta_k = (alpha_max * b_sign - ISS_LAMBDA * s_k)
            .clamp(-alpha_max, alpha_max)
            .round() as i32;
        if delta_k == 0 {
            continue;
        }
        for (t, fr) in frames.iter_mut().enumerate() {
            let tt = ISS_TAU[t];
            let mut ro = base;
            for r in 0..8 {
                for c in 0..8 {
                    let d = delta_k * walsh_quad(r, c) * tt;
                    fr[ro + c] = (i32::from(fr[ro + c]) + d).clamp(TV_MIN, TV_MAX) as u8;
                }
                ro += w;
            }
        }
    }
}

fn score_gop_iss(
    frames: &[&[u8]; 4],
    gop_idx: usize,
    geom: &IssGeometry,
    plan: &IssPlan,
    bit_scores: &mut [f64; ISS_CODEWORD_BITS],
    bit_weights: &mut [f64; ISS_CODEWORD_BITS],
) {
    let w = geom.width as usize;
    let cols = geom.cols;
    let g_off = plan.gop_offsets[gop_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * w + (blk_idx % cols) * 8;
        let mut min_all = 255u8;
        let mut min_mean = 255.0f64;
        let mut max_mean = 0.0f64;
        let mut min_e = f64::MAX;
        for f in frames.iter() {
            let (mn, me, ei) = block_stats_8(f, base, w);
            min_all = min_all.min(mn);
            min_mean = min_mean.min(me);
            max_mean = max_mean.max(me);
            min_e = min_e.min(ei);
        }
        if min_all < ISS_MIN_PIXEL_Y_DEC
            || min_mean < 30.0
            || min_e < ISS_E_INTRA_LO
            || (max_mean - min_mean) > 36.0
        {
            continue;
        }
        let mut corr = 0i32;
        let mut ro_off = 0usize;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_off + c;
                let tv = i32::from(frames[0][idx])
                    - i32::from(frames[1][idx])
                    - i32::from(frames[2][idx])
                    + i32::from(frames[3][idx]);
                corr += tv * walsh_quad(r, c);
            }
            ro_off += w;
        }
        let p0 = f64::from(corr) * (1.0 / 64.0);
        let mut sad_perp = 0.0f64;
        ro_off = 0;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_off + c;
                let tv = f64::from(
                    i32::from(frames[0][idx])
                        - i32::from(frames[1][idx])
                        - i32::from(frames[2][idx])
                        + i32::from(frames[3][idx]),
                );
                sad_perp += (tv - p0 * f64::from(walsh_quad(r, c))).abs();
            }
            ro_off += w;
        }
        if sad_perp * (1.0 / 64.0) > ISS_SAD_PERP_LO {
            continue;
        }
        let wt = if min_e >= ISS_E_INTRA_HI {
            1.0
        } else {
            (min_e - ISS_E_INTRA_LO) / (ISS_E_INTRA_HI - ISS_E_INTRA_LO)
        };
        let chip = if (splitmix_hash2(key, gop_idx as u64, blk_idx as u64) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let sc = (f64::from(corr) * (1.0 / 256.0) * chip).clamp(-ISS_HUBER_CAP, ISS_HUBER_CAP);
        let bit_i = (perm_slot + g_off) % ISS_CODEWORD_BITS;
        bit_scores[bit_i] += wt * sc;
        bit_weights[bit_i] += wt;
    }
}

struct DecodedPacket {
    pkt_idx: u32,
    total_pkts: u32,
    payload: Vec<u8>,
    rs_corrected: usize,
}

fn encode_packet(
    payload: &[u8],
    pkt_idx: u32,
    total_pkts: u32,
    geom: &IssGeometry,
) -> Result<Vec<u8>> {
    let mut h = Crc32::new();
    h.update(payload);
    let crc = h.finalize();
    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(ISS_MAGIC);
    rs_data[4] = ISS_VERSION;
    rs_data[5] = ISS_PROFILE_ID;
    rs_data[6] = ISS_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);
    encode_interleaved_rs(&rs_data, 1, ISS_RS_NSYM)
}

fn try_decode_packet_soft(
    bit_scores: &[f64; ISS_CODEWORD_BITS],
    bit_weights: &[f64; ISS_CODEWORD_BITS],
    geom: &IssGeometry,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(bit_scores, bit_weights, ISS_RS_NSYM, |rs_data, fixed| {
        if rs_data.len() < ISS_HDR_SIZE || &rs_data[0..4] != ISS_MAGIC {
            return None;
        }
        if rs_data[4] != ISS_VERSION
            || rs_data[5] != ISS_PROFILE_ID
            || rs_data[6] as usize != ISS_RS_NSYM
        {
            return None;
        }
        let pkt_idx = u32::from_le_bytes(rs_data[8..12].try_into().ok()?);
        let total_pkts = u32::from_le_bytes(rs_data[12..16].try_into().ok()?);
        let plen = u16::from_le_bytes(rs_data[16..18].try_into().ok()?) as usize;
        let stored_crc = u32::from_le_bytes(rs_data[18..22].try_into().ok()?);
        if total_pkts == 0 || pkt_idx >= total_pkts || plen > geom.payload_cap {
            return None;
        }
        let payload = &rs_data[22..22 + plen];
        let mut h = Crc32::new();
        h.update(payload);
        if h.finalize() != stored_crc {
            return None;
        }
        Some(DecodedPacket {
            pkt_idx,
            total_pkts,
            payload: payload.to_vec(),
            rs_corrected: fixed,
        })
    })
}

pub(crate) struct IssStreamAccumulator {
    geom: IssGeometry,
    plan: IssPlan,
    min_dry: usize,
    gop_buf: Vec<Vec<u8>>,
    gop_idx: usize,
    bit_scores: Box<[f64; ISS_CODEWORD_BITS]>,
    bit_weights: Box<[f64; ISS_CODEWORD_BITS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

impl IssStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = IssGeometry::new(width, height, ISS_RS_NSYM).ok()?;
        let plan = build_plan(&geom, seed);
        let min_dry = min_dry(&geom);
        Some(Self {
            geom,
            plan,
            min_dry,
            gop_buf: Vec::with_capacity(ISS_GOP),
            gop_idx: 0,
            bit_scores: Box::new([0.0f64; ISS_CODEWORD_BITS]),
            bit_weights: Box::new([0.0f64; ISS_CODEWORD_BITS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
        })
    }

    pub(crate) fn push_y(&mut self, y_plane: &[u8]) {
        if count_eligible_8(y_plane, &self.geom, ISS_MIN_PIXEL_Y_DEC, ISS_E_INTRA_LO) < self.min_dry
        {
            return;
        }
        self.gop_buf.push(y_plane.to_vec());
        if self.gop_buf.len() < ISS_GOP {
            return;
        }
        let refs: [&[u8]; 4] = [
            &self.gop_buf[0],
            &self.gop_buf[1],
            &self.gop_buf[2],
            &self.gop_buf[3],
        ];
        score_gop_iss(
            &refs,
            self.gop_idx,
            &self.geom,
            &self.plan,
            &mut self.bit_scores,
            &mut self.bit_weights,
        );
        self.gop_buf.clear();
        self.gop_idx += 1;
        if self.gop_idx >= self.geom.gops_per_packet {
            match try_decode_packet_soft(&self.bit_scores, &self.bit_weights, &self.geom) {
                Some(pkt) => {
                    self.expected_total = Some(pkt.total_pkts);
                    if let std::collections::hash_map::Entry::Vacant(e) =
                        self.found.entry(pkt.pkt_idx)
                    {
                        self.rs_fixed += pkt.rs_corrected;
                        e.insert(pkt);
                    } else {
                        self.dupes += 1;
                    }
                }
                None => self.corrupt += 1,
            }
            self.bit_scores.fill(0.0);
            self.bit_weights.fill(0.0);
            self.gop_idx = 0;
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.expected_total
            .is_some_and(|t| self.found.len() == t as usize)
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, IssGeometry, usize, usize, usize)> {
        let tot = self.expected_total?;
        if self.found.len() < tot as usize {
            return None;
        }
        let mut blob = Vec::new();
        for i in 0..tot {
            blob.extend_from_slice(&self.found[&i].payload);
        }
        Some((blob, self.geom, self.rs_fixed, self.dupes, self.corrupt))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn encode_iss_file(
    input_path: Option<&Path>,
    cover_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    text_data: Option<&str>,
    text_filename: Option<&str>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    repeats: usize,
    crf: Option<u32>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    let t0 = Instant::now();
    check_cancel(cancel)?;
    let ffmpeg = require_tool("ffmpeg")?;
    let info = probe_basic_video(cover_path)?;
    let (width, height, fps) = (info.width, info.height, info.fps);
    let geom = IssGeometry::new(width, height, ISS_RS_NSYM)?;
    let repeats = repeats.max(1);
    let resolved_crf = crf.unwrap_or(config.crf);

    let (raw_bytes, in_name, is_text, in_display) = match text_data {
        Some(txt) => (
            txt.as_bytes().to_vec(),
            text_filename.unwrap_or("message.txt").to_string(),
            true,
            "<inline text>".to_string(),
        ),
        None => {
            let p = input_path.ok_or_else(|| {
                CoreError::InvalidInput("Provide input file or --text".to_string())
            })?;
            let data = fs::read(p)?;
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("payload.bin")
                .to_string();
            (data, name, false, p.to_string_lossy().into_owned())
        }
    };

    let (envelope_blob, env_meta) =
        pack_envelope(&raw_bytes, &in_name, is_text, password, keyfile)?;
    let unique_pkts = envelope_blob.len().div_ceil(geom.payload_cap).max(1);
    let min_gops_needed = unique_pkts * geom.gops_per_packet;
    let target_gops = min_gops_needed * repeats;
    let seed = derive_channel_seed(password, keyfile)?;
    let plan = build_plan(&geom, &seed);
    let packets: Vec<Vec<u8>> = (0..unique_pkts)
        .map(|i| {
            let s = i * geom.payload_cap;
            let e = (s + geom.payload_cap).min(envelope_blob.len());
            encode_packet(&envelope_blob[s..e], i as u32, unique_pkts as u32, &geom)
        })
        .collect::<Result<Vec<_>>>()?;

    let y_size = (width as usize) * (height as usize);
    let frame_size = y_size + ((width as usize) / 2) * ((height as usize) / 2) * 2;
    let min_d = min_dry(&geom);
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut r_cmd = Command::new(&ffmpeg);
    r_cmd
        .args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(cover_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut r_cmd);

    let policy = EncodeMediaPolicy {
        disable_b_frames: true,
        gop_len: Some(fps.max(1).div_ceil(4) * 4),
        prefer_sw: false,
    };
    let vcodec_args =
        build_video_encode_args_with_policy(&ffmpeg, &config.vcodec, resolved_crf, policy);
    let mut w_cmd = Command::new(&ffmpeg);
    w_cmd
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "yuv420p",
            "-s",
        ])
        .arg(format!("{width}x{height}"))
        .args([
            "-r",
            &fps.to_string(),
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(cover_path)
        .args(["-map", "0:v:0", "-map", "1:a?"])
        .args(&vcodec_args)
        .args(bt709_color_args())
        .args(["-c:a", "copy", "-movflags", "+faststart", "-y"])
        .arg(output_path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut w_cmd);

    let mut r_guard = ChildGuard::new(r_cmd.spawn()?, cancel);
    let mut w_guard = ChildGuard::new(w_cmd.spawn()?, cancel);
    let mut r_stdout = r_guard.child.stdout.take().unwrap();
    let mut r_stderr = r_guard.child.stderr.take().unwrap();
    let mut w_stdin = w_guard.child.stdin.take().unwrap();
    let mut w_stderr = w_guard.child.stderr.take().unwrap();
    let r_err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = r_stderr.read_to_end(&mut b);
        b
    });
    let w_err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = w_stderr.read_to_end(&mut b);
        b
    });

    let mut frames_processed = 0usize;
    let mut embedded_gops = 0usize;
    let mut gop_slots: Vec<(bool, Vec<u8>)> = Vec::new();
    let mut eligible_in_buf = 0usize;
    let mut last_emit = Instant::now();

    loop {
        check_cancel(cancel)?;
        let mut buf = vec![0u8; frame_size];
        if read_exact_or_eof(&mut r_stdout, &mut buf)? < frame_size {
            break;
        }
        let eligible = embedded_gops < target_gops
            && count_eligible_8(&buf[..y_size], &geom, ISS_MIN_PIXEL_Y, ISS_E_INTRA_HI) >= min_d;
        if !eligible && gop_slots.is_empty() {
            w_stdin.write_all(&buf)?;
        } else {
            if eligible {
                eligible_in_buf += 1;
            }
            gop_slots.push((eligible, buf));
            if eligible_in_buf == ISS_GOP {
                let mut indices = [0usize; 4];
                let mut pos = 0usize;
                for (i, (el, _)) in gop_slots.iter().enumerate() {
                    if *el {
                        indices[pos] = i;
                        pos += 1;
                    }
                }
                let mut y0 = gop_slots[indices[0]].1[..y_size].to_vec();
                let mut y1 = gop_slots[indices[1]].1[..y_size].to_vec();
                let mut y2 = gop_slots[indices[2]].1[..y_size].to_vec();
                let mut y3 = gop_slots[indices[3]].1[..y_size].to_vec();
                {
                    let mut refs: [&mut [u8]; 4] = [&mut y0, &mut y1, &mut y2, &mut y3];
                    let pkt_i = (embedded_gops / geom.gops_per_packet) % unique_pkts;
                    let g_idx = embedded_gops % geom.gops_per_packet;
                    embed_gop_iss(&mut refs, &packets[pkt_i], g_idx, &geom, &plan);
                }
                gop_slots[indices[0]].1[..y_size].copy_from_slice(&y0);
                gop_slots[indices[1]].1[..y_size].copy_from_slice(&y1);
                gop_slots[indices[2]].1[..y_size].copy_from_slice(&y2);
                gop_slots[indices[3]].1[..y_size].copy_from_slice(&y3);
                for (_, fr) in gop_slots.drain(..) {
                    w_stdin.write_all(&fr)?;
                }
                eligible_in_buf = 0;
                embedded_gops += 1;
            }
        }
        frames_processed += 1;
        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
            emit_progress(
                progress_cb,
                ProgressEvent::simple(
                    "embedding",
                    round1(50.0),
                    format!("ISS frame {frames_processed}"),
                ),
            );
            last_emit = Instant::now();
        }
    }
    for (_, fr) in gop_slots.drain(..) {
        w_stdin.write_all(&fr)?;
    }

    drop(w_stdin);
    let r_status = r_guard.wait()?;
    let w_status = w_guard.wait()?;
    let _ = r_err_t.join();
    let _ = w_err_t.join();
    if !r_status.success() || !w_status.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg failed during stego-iss encode".to_string(),
        ));
    }
    if embedded_gops < min_gops_needed {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({} eligible, need {}) for stego-iss.",
            embedded_gops * ISS_GOP,
            min_gops_needed * ISS_GOP
        )));
    }

    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let mut out_cfg = preset_config("stego-iss").unwrap_or_else(|_| config.clone());
    out_cfg.width = width;
    out_cfg.height = height;
    out_cfg.fps = fps;
    out_cfg.crf = resolved_crf;

    Ok(EncodeResult {
        input_path: in_display,
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: Some(cover_path.to_string_lossy().into_owned()),
        input_size: env_meta.original_size,
        output_size: fs::metadata(output_path)?.len(),
        sha256_hex: env_meta.sha256_hex,
        header_bytes: (env_meta.envelope_size - env_meta.stored_size) as usize,
        frames: frames_processed as u64,
        duration_sec,
        video_payload_bytes: env_meta.envelope_size,
        audio_payload_bytes: 0,
        video_bps: net_bps,
        audio_bps: 0.0,
        total_bps: net_bps,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        config: out_cfg,
        stego_mode: Some("stego-iss".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_pkts),
        embedded_frames: Some(embedded_gops * ISS_GOP),
        repeats: Some((embedded_gops / min_gops_needed).max(1)),
        crf: Some(resolved_crf),
    })
}

fn collect_iss_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(Vec<u8>, IssGeometry, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc = IssStreamAccumulator::new(info.width, info.height, &seed)
        .ok_or_else(|| CoreError::Format("Resolution unsupported for stego-iss".to_string()))?;
    let y_size = (info.width as usize) * (info.height as usize);
    let frame_size = y_size + ((info.width as usize) / 2) * ((info.height as usize) / 2) * 2;
    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(video_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);
    let mut guard = ChildGuard::new(cmd.spawn()?, cancel);
    let mut stdout = guard.child.stdout.take().unwrap();
    let mut stderr = guard.child.stderr.take().unwrap();
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });
    let mut buf = vec![0u8; frame_size];
    loop {
        check_cancel(cancel)?;
        if read_exact_or_eof(&mut stdout, &mut buf)? < frame_size {
            break;
        }
        acc.push_y(&buf[..y_size]);
        if acc.is_complete() {
            break;
        }
    }
    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    let (blob, geom, fx, dp, cp) = acc.finalize_blob().ok_or_else(|| {
        CoreError::Format("No valid stego-iss payload found in video".to_string())
    })?;
    Ok((blob, geom, info, fx, dp, cp))
}

pub fn inspect_iss_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_iss_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_iss(&info, &geom),
        header: HeaderInfo {
            version: 1,
            flags: u16::from(env.flags),
            file_size: env.orig_size,
            v_frame_bytes: (geom.payload_cap / geom.frames_per_packet) as u64,
            a_frame_bytes: 0,
            sha256_hex: env.sha256_hex(),
            filename: env.filename,
            header_len: 0,
        },
        stego_mode: Some("stego-iss".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_iss_video(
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
    let (blob, geom, info, fx, dp, cp) =
        collect_iss_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    let safe_name = sanitize_output_filename(
        &env.filename,
        if env.is_text {
            "message.txt"
        } else {
            "extracted.bin"
        },
    );
    let dest = match output_path {
        Some(p) if p.is_dir() => p.join(&safe_name),
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?.join(&safe_name),
    };
    atomic_write_bytes(&dest, &env.payload, force)?;
    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "ISS decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        filename: safe_name,
        stream: stream_info_iss(&info, &geom),
        rs_corrected_bytes: Some(fx),
        duplicate_frames_skipped: Some(dp),
        corrupt_frames_skipped: Some(cp),
        stego_mode: Some("stego-iss".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview: if env.is_text {
            Some(String::from_utf8_lossy(&env.payload[..env.payload.len().min(512)]).into_owned())
        } else {
            None
        },
    })
}

pub(crate) fn stream_info_iss(info: &BasicProbeInfo, geom: &IssGeometry) -> StreamInfo {
    let v_fb = (geom.payload_cap / geom.frames_per_packet) as u64;
    StreamInfo {
        video_path: info.video_path.clone(),
        container: Some(info.container.clone()),
        file_size_bytes: info.file_size_bytes,
        duration_sec: info.duration_sec,
        width: info.width,
        height: info.height,
        fps: info.fps.max(1),
        pix_fmt: info.pix_fmt.clone(),
        vcodec: Some(info.vcodec.clone()),
        sample_rate: info.sample_rate,
        channels: info.channels,
        pcm_fmt: "s16le".to_string(),
        acodec: if info.acodec.is_empty() {
            None
        } else {
            Some(info.acodec.clone())
        },
        v_frame_bytes: v_fb,
        a_frame_bytes: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_iss_dark_bg_zero_diff_and_roundtrip() {
        let (w, h) = (1920usize, 1080usize);
        let geom = IssGeometry::new(w as u32, h as u32, ISS_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_plan(&geom, &seed);
        let payload = b"iss dark-bg test!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        let mut base_y = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (224..864).contains(&r) && (640..1280).contains(&c) {
                    base_y[r * w + c] = (70 + ((r * 13 + c * 29) & 0x7F)) as u8;
                } else if r >= 544 {
                    base_y[r * w + c] = 29;
                }
            }
        }
        let mut acc = IssStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for g in 0..geom.gops_per_packet {
            let mut f0 = base_y.clone();
            let mut f1 = base_y.clone();
            let mut f2 = base_y.clone();
            let mut f3 = base_y.clone();
            {
                let mut refs: [&mut [u8]; 4] = [&mut f0, &mut f1, &mut f2, &mut f3];
                embed_gop_iss(&mut refs, &pkt, g, &geom, &plan);
            }
            for r in 0..h {
                for c in 0..w {
                    if !((224..864).contains(&r) && (640..1280).contains(&c)) {
                        assert_eq!(f0[r * w + c], base_y[r * w + c]);
                        assert_eq!(f1[r * w + c], base_y[r * w + c]);
                        assert_eq!(f2[r * w + c], base_y[r * w + c]);
                        assert_eq!(f3[r * w + c], base_y[r * w + c]);
                    }
                }
            }
            acc.push_y(&f0);
            acc.push_y(&f1);
            acc.push_y(&f2);
            acc.push_y(&f3);
        }
        assert!(acc.is_complete());
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

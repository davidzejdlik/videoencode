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

pub const CHROMA_MAGIC: &[u8; 4] = b"VSC1";
pub const CHROMA_VERSION: u8 = 2;
pub const CHROMA_PROFILE_ID: u8 = 1;
pub const CHROMA_HDR_SIZE: usize = 22;
pub const CHROMA_BLOCK_SIZE: usize = 8; // 8x8 chroma = 16x16 luma footprint
pub const CHROMA_BITS_PER_BLOCK: usize = 1;
pub const CHROMA_QIM_DELTA: u32 = 80;
pub const CHROMA_RS_NSYM: usize = 96;
const CHROMA_CODEWORD_BITS: usize = 255 * 8; // 2040
const CHROMA_E_COARSE_HI: f64 = 4.0;
const CHROMA_E_COARSE_MID: f64 = 3.4;
const CHROMA_Y_MIN_GUARD: u8 = 32;
const CHROMA_Y_MIN_DEC: u8 = 30;
const CHROMA_Y_MEAN_GUARD: f64 = 36.0;
const CHROMA_Y_MEAN_DEC: f64 = 32.0;
const UV_MIN: i32 = 16;
const UV_MAX: i32 = 240;

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn from_seed(channel_seed: &[u8; 32], domain: &[u8], index: u32) -> Self {
        let mut h = Sha256::new();
        h.update(channel_seed);
        h.update(domain);
        h.update(index.to_le_bytes());
        let digest = h.finalize();
        let state = u64::from_le_bytes(digest[0..8].try_into().unwrap());
        Self { state }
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
fn splitmix_f64(seed_key: u64, a: u64, b: u64) -> f64 {
    let mut z = seed_key
        .wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(b.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[inline]
pub fn chroma_frames_per_packet(width: u32, height: u32) -> usize {
    let cw = (width as usize) / 2;
    let ch = (height as usize) / 2;
    let blocks = (cw / CHROMA_BLOCK_SIZE) * (ch / CHROMA_BLOCK_SIZE) * 2;
    if blocks >= 12_000 {
        32 // 1080p: 1-bit/block, 252 blocks/bit
    } else {
        60 // 720p: 1-bit/block, 211 blocks/bit
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ChromaGeometry {
    pub width: u32,
    pub height: u32,
    pub chroma_w: usize,
    pub chroma_h: usize,
    pub cols: usize,
    pub rows: usize,
    pub blocks_per_plane: usize,
    pub num_blocks: usize, // Cb + Cr
    pub num_codewords: usize,
    pub frames_per_packet: usize,
    pub rs_data_bytes: usize,
    pub rs_total_bytes: usize,
    pub payload_cap: usize,
}

impl ChromaGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let chroma_w = (width as usize) / 2;
        let chroma_h = (height as usize) / 2;
        let cols = chroma_w / CHROMA_BLOCK_SIZE;
        let rows = chroma_h / CHROMA_BLOCK_SIZE;
        let blocks_per_plane = cols * rows;
        let num_blocks = blocks_per_plane * 2;
        if num_blocks < 400 {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} has only {num_blocks} 8x8 chroma blocks; \
                 stego-chroma requires at least 400"
            )));
        }
        let frames_per_packet = chroma_frames_per_packet(width, height);
        let num_codewords = 1usize;
        let rs_data_bytes = 255 - rs_nsym;
        let rs_total_bytes = 255;
        let payload_cap = rs_data_bytes.saturating_sub(CHROMA_HDR_SIZE);
        Ok(Self {
            width,
            height,
            chroma_w,
            chroma_h,
            cols,
            rows,
            blocks_per_plane,
            num_blocks,
            num_codewords,
            frames_per_packet,
            rs_data_bytes,
            rs_total_bytes,
            payload_cap,
        })
    }
}

struct ChromaPlan {
    seed_key: u64,
    block_perm: Vec<usize>,
    frame_offsets: Vec<usize>,
}

fn build_plan(geom: &ChromaGeometry, seed: &[u8; 32]) -> ChromaPlan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"chroma_v2_key");
    let digest = h.finalize();
    let seed_key = u64::from_le_bytes(digest[0..8].try_into().unwrap());

    let mut perm_rng = SplitMix64::from_seed(seed, b"chroma_v2_perm", 0);
    let mut block_perm: Vec<usize> = (0..geom.num_blocks).collect();
    perm_rng.shuffle(&mut block_perm);

    let mut frame_rng = SplitMix64::from_seed(seed, b"chroma_v2_frame", 0);
    let frame_offsets: Vec<usize> = (0..geom.frames_per_packet)
        .map(|_| (frame_rng.next_u64() as usize) % CHROMA_CODEWORD_BITS)
        .collect();

    ChromaPlan {
        seed_key,
        block_perm,
        frame_offsets,
    }
}

// Two orthogonal low-frequency 8x8 Walsh modes: diagonal quadrant (W0) & left/right (W1)
#[inline]
fn walsh_8_diag(r: usize, c: usize) -> i32 {
    if (r < 4) == (c < 4) {
        1
    } else {
        -1
    }
}

#[inline]
fn walsh_8_lr(c: usize) -> i32 {
    if c < 4 {
        1
    } else {
        -1
    }
}

#[inline]
fn colocated_luma_stats_16x16(
    y_plane: &[u8],
    br: usize,
    bc: usize,
    y_width: usize,
) -> (u8, f64, f64) {
    let base = br * 16 * y_width + bc * 16;
    let mut min_y = 255u8;
    let mut sum_y = 0u32;
    let mut cells = [0u32; 16];
    let mut ro = base;
    for r in 0..16 {
        let row = &y_plane[ro..ro + 16];
        let cr = (r / 4) * 4;
        for c in 0..16 {
            let px = row[c];
            if px < min_y {
                min_y = px;
            }
            sum_y += u32::from(px);
            cells[cr + c / 4] += u32::from(px);
        }
        ro += y_width;
    }
    let mut grid = [0.0f64; 16];
    for i in 0..16 {
        grid[i] = f64::from(cells[i]) * (1.0 / 16.0);
    }
    let mut grad = 0.0f64;
    for r in 0..4 {
        for c in 0..4 {
            let v = grid[r * 4 + c];
            if c > 0 {
                grad += (v - grid[r * 4 + c - 1]).abs();
            }
            if r > 0 {
                grad += (v - grid[(r - 1) * 4 + c]).abs();
            }
        }
    }
    (min_y, f64::from(sum_y) * (1.0 / 256.0), grad * (1.0 / 12.0))
}

#[inline]
fn chroma_uv_margin_ok(plane: &[u8], base: usize, cw: usize, lo: u8, hi: u8) -> bool {
    let mut ro = base;
    for _ in 0..8 {
        for &px in &plane[ro..ro + 8] {
            if px < lo || px > hi {
                return false;
            }
        }
        ro += cw;
    }
    true
}

#[inline]
fn proj_chroma_8x8(plane: &[u8], base: usize, cw: usize, mode_lr: bool) -> f64 {
    let mut acc = 0i32;
    let mut ro = base;
    for r in 0..8 {
        let row = &plane[ro..ro + 8];
        for (c, &px) in row.iter().enumerate() {
            let s = if mode_lr {
                walsh_8_lr(c)
            } else {
                walsh_8_diag(r, c)
            };
            acc += i32::from(px) * s;
        }
        ro += cw;
    }
    f64::from(acc) * (1.0 / 8.0)
}

// Balanced zero-DC pair update on 8x8 chroma block (32 (+1/8, -1/8) pairs)
fn apply_balanced_chroma_8x8(
    plane: &mut [u8],
    base: usize,
    cw: usize,
    mode_lr: bool,
    delta_proj: f64,
) {
    // Each pair (+1 on +1/8, -1 on -1/8) shifts projection by +2/8 = +0.25
    let pairs_signed = (delta_proj * 4.0).round() as i32;
    if pairs_signed == 0 {
        return;
    }
    let dir = if pairs_signed > 0 { 1i32 } else { -1i32 };
    let total_pairs = pairs_signed.unsigned_abs() as usize;
    let q = (total_pairs / 32) as i32;
    let rem = total_pairs % 32;

    for k in 0..32 {
        let steps = q + if k < rem { 1 } else { 0 };
        if steps == 0 {
            continue;
        }
        let idx = (k * 19) % 32;
        let r0 = idx / 4; // 0..8
        let c0 = idx % 4; // 0..4
        let (rp, cp, rn, cn) = if mode_lr || r0 < 4 {
            (r0, c0, r0, c0 + 4)
        } else {
            (r0, c0 + 4, r0, c0)
        };
        let p_off = base + rp * cw + cp;
        let n_off = base + rn * cw + cn;
        let dp = dir * steps;
        plane[p_off] = (i32::from(plane[p_off]) + dp).clamp(UV_MIN, UV_MAX) as u8;
        plane[n_off] = (i32::from(plane[n_off]) - dp).clamp(UV_MIN, UV_MAX) as u8;
    }
}

#[inline]
fn quantize_dithered(x: f64, dither: f64, delta: f64, bit: u8) -> f64 {
    let shift = dither + if bit != 0 { delta * 0.5 } else { 0.0 };
    ((x - shift) / delta).round() * delta + shift
}

#[inline]
fn qim_soft_score(x: f64, dither: f64, delta: f64) -> f64 {
    let q0 = quantize_dithered(x, dither, delta, 0);
    let q1 = quantize_dithered(x, dither, delta, 1);
    (((x - q0).abs() - (x - q1).abs()) / (delta * 0.5)).clamp(-1.0, 1.0)
}

#[inline]
fn count_eligible_chroma(
    y_plane: &[u8],
    geom: &ChromaGeometry,
    y_min_thr: u8,
    y_mean_thr: f64,
    e_thr: f64,
) -> usize {
    let yw = geom.width as usize;
    let mut count = 0usize;
    for br in 0..geom.rows {
        for bc in 0..geom.cols {
            let (ymin, ymean, e_intra) = colocated_luma_stats_16x16(y_plane, br, bc, yw);
            if ymin >= y_min_thr && ymean >= y_mean_thr && e_intra >= e_thr {
                count += 1;
            }
        }
    }
    count * 2
}

#[inline]
fn min_dry_per_frame(geom: &ChromaGeometry) -> usize {
    (geom.num_blocks / 400).max(16)
}

#[allow(clippy::too_many_arguments)]
fn embed_frame_v2(
    y_plane: &[u8],
    cb_plane: &mut [u8],
    cr_plane: &mut [u8],
    packet_bytes: &[u8],
    frame_idx: usize,
    geom: &ChromaGeometry,
    plan: &ChromaPlan,
    delta: f64,
) {
    let yw = geom.width as usize;
    let cw = geom.chroma_w;
    let f_off = plan.frame_offsets[frame_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let is_cr = blk_idx >= geom.blocks_per_plane;
        let local_idx = if is_cr {
            blk_idx - geom.blocks_per_plane
        } else {
            blk_idx
        };
        let br = local_idx / geom.cols;
        let bc = local_idx % geom.cols;
        let (ymin, ymean, e_coarse) = colocated_luma_stats_16x16(y_plane, br, bc, yw);
        if ymin < CHROMA_Y_MIN_GUARD || ymean < CHROMA_Y_MEAN_GUARD || e_coarse < CHROMA_E_COARSE_HI
        {
            continue;
        }
        let base = br * 8 * cw + bc * 8;
        let plane = if is_cr {
            &mut *cr_plane
        } else {
            &mut *cb_plane
        };
        if !chroma_uv_margin_ok(plane, base, cw, 24, 232) {
            continue;
        }

        // Embed 1 bit per 8x8 chroma block using diagonal quadrant-Walsh (W0)
        let bit_i = (perm_slot + f_off) % CHROMA_CODEWORD_BITS;
        let bit = (packet_bytes[bit_i >> 3] >> (7 - (bit_i & 7))) & 1;
        let dither = splitmix_f64(key, frame_idx as u64, blk_idx as u64) * delta;
        let x = proj_chroma_8x8(plane, base, cw, false);
        let x_tgt = quantize_dithered(x, dither, delta, bit);
        apply_balanced_chroma_8x8(plane, base, cw, false, x_tgt - x);
    }
}

#[allow(clippy::too_many_arguments)]
fn score_frame_v2(
    y_plane: &[u8],
    cb_plane: &[u8],
    cr_plane: &[u8],
    frame_idx: usize,
    geom: &ChromaGeometry,
    plan: &ChromaPlan,
    delta: f64,
    bit_scores: &mut [f64; CHROMA_CODEWORD_BITS],
    bit_weights: &mut [f64; CHROMA_CODEWORD_BITS],
) {
    let yw = geom.width as usize;
    let cw = geom.chroma_w;
    let f_off = plan.frame_offsets[frame_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let is_cr = blk_idx >= geom.blocks_per_plane;
        let local_idx = if is_cr {
            blk_idx - geom.blocks_per_plane
        } else {
            blk_idx
        };
        let br = local_idx / geom.cols;
        let bc = local_idx % geom.cols;
        let (ymin, ymean, e_coarse) = colocated_luma_stats_16x16(y_plane, br, bc, yw);
        if ymin < CHROMA_Y_MIN_DEC || ymean < CHROMA_Y_MEAN_DEC || e_coarse < CHROMA_E_COARSE_MID {
            continue;
        }
        let base = br * 8 * cw + bc * 8;
        let plane = if is_cr { cr_plane } else { cb_plane };
        if !chroma_uv_margin_ok(plane, base, cw, 18, 238) {
            continue;
        }
        let bit_i = (perm_slot + f_off) % CHROMA_CODEWORD_BITS;
        let dither = splitmix_f64(key, frame_idx as u64, blk_idx as u64) * delta;
        let x = proj_chroma_8x8(plane, base, cw, false);
        let sc = qim_soft_score(x, dither, delta);
        bit_scores[bit_i] += sc;
        bit_weights[bit_i] += 1.0;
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
    geom: &ChromaGeometry,
) -> Result<Vec<u8>> {
    if payload.len() > geom.payload_cap {
        return Err(CoreError::InvalidInput(format!(
            "Chroma packet payload too large: {} > {}",
            payload.len(),
            geom.payload_cap
        )));
    }
    let mut hasher = Crc32::new();
    hasher.update(payload);
    let crc = hasher.finalize();

    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(CHROMA_MAGIC);
    rs_data[4] = CHROMA_VERSION;
    rs_data[5] = CHROMA_PROFILE_ID;
    rs_data[6] = CHROMA_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, geom.num_codewords, CHROMA_RS_NSYM)
}

fn try_decode_packet_v2_soft(
    bit_scores: &[f64; CHROMA_CODEWORD_BITS],
    bit_weights: &[f64; CHROMA_CODEWORD_BITS],
    geom: &ChromaGeometry,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(
        bit_scores,
        bit_weights,
        CHROMA_RS_NSYM,
        |rs_data, rs_corrected| {
            if rs_data.len() < CHROMA_HDR_SIZE || &rs_data[0..4] != CHROMA_MAGIC {
                return None;
            }
            if rs_data[4] != CHROMA_VERSION
                || rs_data[5] != CHROMA_PROFILE_ID
                || rs_data[6] as usize != CHROMA_RS_NSYM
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
            let mut hasher = Crc32::new();
            hasher.update(payload);
            if hasher.finalize() != stored_crc {
                return None;
            }
            Some(DecodedPacket {
                pkt_idx,
                total_pkts,
                payload: payload.to_vec(),
                rs_corrected,
            })
        },
    )
}

pub(crate) struct ChromaStreamAccumulator {
    geom: ChromaGeometry,
    plan: ChromaPlan,
    delta: f64,
    min_dry: usize,
    frame_in_pkt: usize,
    bit_scores: Box<[f64; CHROMA_CODEWORD_BITS]>,
    bit_weights: Box<[f64; CHROMA_CODEWORD_BITS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

impl ChromaStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = ChromaGeometry::new(width, height, CHROMA_RS_NSYM).ok()?;
        let plan = build_plan(&geom, seed);
        let min_dry = min_dry_per_frame(&geom);
        Some(Self {
            geom,
            plan,
            delta: f64::from(CHROMA_QIM_DELTA),
            min_dry,
            frame_in_pkt: 0,
            bit_scores: Box::new([0.0f64; CHROMA_CODEWORD_BITS]),
            bit_weights: Box::new([0.0f64; CHROMA_CODEWORD_BITS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
        })
    }

    pub(crate) fn push_yuv(&mut self, y_plane: &[u8], cb_plane: &[u8], cr_plane: &[u8]) {
        let dry = count_eligible_chroma(
            y_plane,
            &self.geom,
            CHROMA_Y_MIN_DEC,
            CHROMA_Y_MEAN_DEC,
            CHROMA_E_COARSE_MID,
        );
        if dry < self.min_dry {
            return;
        }
        score_frame_v2(
            y_plane,
            cb_plane,
            cr_plane,
            self.frame_in_pkt,
            &self.geom,
            &self.plan,
            self.delta,
            &mut self.bit_scores,
            &mut self.bit_weights,
        );
        self.frame_in_pkt += 1;
        if self.frame_in_pkt >= self.geom.frames_per_packet {
            match try_decode_packet_v2_soft(&self.bit_scores, &self.bit_weights, &self.geom) {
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
            self.frame_in_pkt = 0;
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        if let Some(tot) = self.expected_total {
            self.found.len() == tot as usize
        } else {
            false
        }
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, ChromaGeometry, usize, usize, usize)> {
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
pub fn encode_chroma_file(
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
    let width = info.width;
    let height = info.height;
    let fps = info.fps;
    let est_cover_frames = info.nb_frames.map(|n| n as usize).or_else(|| {
        info.duration_sec
            .map(|d| (d * f64::from(fps)).round().max(1.0) as usize)
    });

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

    let geom = ChromaGeometry::new(width, height, CHROMA_RS_NSYM)?;
    let repeats = repeats.max(1);
    let resolved_crf = crf.unwrap_or(config.crf);
    let delta = f64::from(CHROMA_QIM_DELTA);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("preparing", 0.0, "Compressing and encrypting payload..."),
    );
    let (envelope_blob, env_meta) =
        pack_envelope(&raw_bytes, &in_name, is_text, password, keyfile)?;
    let unique_pkts = envelope_blob.len().div_ceil(geom.payload_cap).max(1);
    let min_frames_needed = unique_pkts * geom.frames_per_packet;
    if let Some(est) = est_cover_frames {
        if est < min_frames_needed {
            return Err(CoreError::InvalidInput(format!(
                "Cover video is too short ({est} frames) for stego-chroma payload: \
                 need at least {min_frames_needed} eligible frames ({unique_pkts} packets x F={}). \
                 Use a longer cover video or stego-sei / stego-audio.",
                geom.frames_per_packet
            )));
        }
    }

    let seed = derive_channel_seed(password, keyfile)?;
    let plan = build_plan(&geom, &seed);
    let packets: Vec<Vec<u8>> = (0..unique_pkts)
        .map(|i| {
            let start = i * geom.payload_cap;
            let end = (start + geom.payload_cap).min(envelope_blob.len());
            encode_packet(
                &envelope_blob[start..end],
                i as u32,
                unique_pkts as u32,
                &geom,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let min_dry = min_dry_per_frame(&geom);
    let target_embed_frames = min_frames_needed * repeats;
    let y_size = (width as usize) * (height as usize);
    let plane_uv_size = geom.chroma_w * geom.chroma_h;
    let frame_size = y_size + plane_uv_size * 2;

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let mut reader_cmd = Command::new(&ffmpeg);
    reader_cmd
        .args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(&ffmpeg))
        .arg("-i")
        .arg(cover_path)
        .args(["-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p"])
        .args(bt709_decode_color_args())
        .arg("pipe:1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut reader_cmd);

    let vcodec_args = build_video_encode_args_with_policy(
        &ffmpeg,
        &config.vcodec,
        resolved_crf,
        EncodeMediaPolicy::default(),
    );
    let mut writer_cmd = Command::new(&ffmpeg);
    writer_cmd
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
    configure_hidden(&mut writer_cmd);

    let r_child = reader_cmd.spawn()?;
    let mut r_guard = ChildGuard::new(r_child, cancel);
    let w_child = writer_cmd.spawn()?;
    let mut w_guard = ChildGuard::new(w_child, cancel);

    let mut r_stdout = r_guard.child.stdout.take().expect("chroma reader stdout");
    let mut r_stderr = r_guard.child.stderr.take().expect("chroma reader stderr");
    let mut w_stdin = w_guard.child.stdin.take().expect("chroma writer stdin");
    let mut w_stderr = w_guard.child.stderr.take().expect("chroma writer stderr");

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
    let mut embedded_frames = 0usize;
    let mut buf = vec![0u8; frame_size];
    let mut last_emit = Instant::now();
    let total_est = est_cover_frames.unwrap_or(min_frames_needed);

    loop {
        check_cancel(cancel)?;
        let n = read_exact_or_eof(&mut r_stdout, &mut buf)?;
        if n < frame_size {
            break;
        }
        let dry = count_eligible_chroma(
            &buf[..y_size],
            &geom,
            CHROMA_Y_MIN_GUARD,
            CHROMA_Y_MEAN_GUARD,
            CHROMA_E_COARSE_HI,
        );
        if dry >= min_dry && embedded_frames < target_embed_frames {
            let pkt_i = (embedded_frames / geom.frames_per_packet) % unique_pkts;
            let f_in_pkt = embedded_frames % geom.frames_per_packet;
            let (y_slice, uv_slice) = buf.split_at_mut(y_size);
            let (cb_slice, cr_slice) = uv_slice.split_at_mut(plane_uv_size);
            embed_frame_v2(
                y_slice,
                cb_slice,
                cr_slice,
                &packets[pkt_i],
                f_in_pkt,
                &geom,
                &plan,
                delta,
            );
            embedded_frames += 1;
        }
        w_stdin.write_all(&buf)?;
        frames_processed += 1;

        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 100 {
            let pct = if total_est > 0 {
                ((frames_processed as f64 / total_est as f64) * 99.0).min(99.0)
            } else {
                50.0
            };
            emit_progress(
                progress_cb,
                ProgressEvent::simple(
                    "embedding",
                    round1(pct),
                    format!("Chroma embedding frame {frames_processed}/{total_est}"),
                ),
            );
            last_emit = Instant::now();
        }
    }

    drop(w_stdin);
    let r_status = r_guard.wait()?;
    let w_status = w_guard.wait()?;
    let r_err = String::from_utf8_lossy(&r_err_t.join().unwrap_or_default()).into_owned();
    let w_err = String::from_utf8_lossy(&w_err_t.join().unwrap_or_default()).into_owned();
    if !r_status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "FFmpeg cover decode failed: {}",
            r_err.trim()
        )));
    }
    if !w_status.success() {
        return Err(CoreError::ProcessFailed(format!(
            "FFmpeg stego-chroma encode failed: {}",
            w_err.trim()
        )));
    }
    if embedded_frames < min_frames_needed {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({embedded_frames} eligible, need {min_frames_needed}) \
             for stego-chroma. Try a brighter/textured cover or use stego-sei / stego-audio."
        )));
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let actual_repeats = (embedded_frames / min_frames_needed).max(1);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Chroma embedding complete."),
    );

    let mut out_cfg = preset_config("stego-chroma").unwrap_or_else(|_| config.clone());
    out_cfg.width = width;
    out_cfg.height = height;
    out_cfg.fps = fps;
    out_cfg.crf = resolved_crf;

    Ok(EncodeResult {
        input_path: in_display,
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: Some(cover_path.to_string_lossy().into_owned()),
        input_size: env_meta.original_size,
        output_size,
        sha256_hex: env_meta.sha256_hex,
        header_bytes: (env_meta.envelope_size - env_meta.stored_size) as usize,
        frames: frames_processed as u64,
        duration_sec,
        video_payload_bytes: env_meta.envelope_size,
        audio_payload_bytes: 0,
        video_bps: net_bps,
        audio_bps: 0.0,
        total_bps: net_bps,
        elapsed_sec: elapsed,
        config: out_cfg,
        stego_mode: Some("stego-chroma".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_pkts),
        embedded_frames: Some(embedded_frames),
        repeats: Some(actual_repeats),
        crf: Some(resolved_crf),
    })
}

fn collect_chroma_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<(Vec<u8>, ChromaGeometry, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc =
        ChromaStreamAccumulator::new(info.width, info.height, &seed).ok_or_else(|| {
            CoreError::Format(format!(
                "Frame resolution {}x{} unsupported for stego-chroma",
                info.width, info.height
            ))
        })?;

    let y_size = (info.width as usize) * (info.height as usize);
    let plane_uv_size = acc.geom.chroma_w * acc.geom.chroma_h;
    let frame_size = y_size + plane_uv_size * 2;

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

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdout = guard.child.stdout.take().expect("chroma dec stdout");
    let mut stderr = guard.child.stderr.take().expect("chroma dec stderr");
    let err_t = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });

    let mut buf = vec![0u8; frame_size];
    let mut last_emit = Instant::now();
    loop {
        check_cancel(cancel)?;
        let n = read_exact_or_eof(&mut stdout, &mut buf)?;
        if n < frame_size {
            break;
        }
        acc.push_yuv(
            &buf[..y_size],
            &buf[y_size..y_size + plane_uv_size],
            &buf[y_size + plane_uv_size..],
        );
        if acc.is_complete() {
            break;
        }
        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
            emit_progress(
                progress_cb,
                ProgressEvent::simple("decoding", 50.0, "Decoding chroma frames..."),
            );
            last_emit = Instant::now();
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    let (blob, geom, rs_fixed, dupes, corrupt) = acc.finalize_blob().ok_or_else(|| {
        CoreError::Format("No valid stego-chroma payload found in video".to_string())
    })?;
    Ok((blob, geom, info, rs_fixed, dupes, corrupt))
}

pub fn inspect_chroma_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_chroma_blob(video_path, password, keyfile, stream_info, cancel, None)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_chroma(&info, &geom),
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
        stego_mode: Some("stego-chroma".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_chroma_video(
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
    let (blob, geom, info, rs_fixed, dupes, corrupt) = collect_chroma_blob(
        video_path,
        password,
        keyfile,
        stream_info,
        cancel,
        progress_cb,
    )?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    let default_name = if env.is_text {
        "message.txt"
    } else {
        "extracted.bin"
    };
    let safe_name = sanitize_output_filename(&env.filename, default_name);
    let out_file = match output_path {
        Some(p) if p.is_dir() => p.join(&safe_name),
        Some(p) => p.to_path_buf(),
        None => std::env::current_dir()?.join(&safe_name),
    };
    atomic_write_bytes(&out_file, &env.payload, force)?;
    let text_preview = if env.is_text {
        let end = env.payload.len().min(512);
        Some(String::from_utf8_lossy(&env.payload[..end]).into_owned())
    } else {
        None
    };
    let elapsed = t0.elapsed().as_secs_f64();
    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Chroma decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: out_file.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: elapsed,
        filename: safe_name,
        stream: stream_info_chroma(&info, &geom),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some("stego-chroma".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

pub(crate) fn stream_info_chroma(info: &BasicProbeInfo, geom: &ChromaGeometry) -> StreamInfo {
    let fps = info.fps.max(1);
    let v_fb = (geom.payload_cap / geom.frames_per_packet) as u64;
    StreamInfo {
        video_path: info.video_path.clone(),
        container: Some(info.container.clone()),
        file_size_bytes: info.file_size_bytes,
        duration_sec: info.duration_sec,
        width: info.width,
        height: info.height,
        fps,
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
    fn test_chroma_y_plane_untouched_and_roundtrip() {
        let w = 1920usize;
        let h = 1080usize;
        let cw = w / 2;
        let ch = h / 2;
        let geom = ChromaGeometry::new(w as u32, h as u32, CHROMA_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_plan(&geom, &seed);
        let payload = b"chroma v2 roundtrip!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        let mut y = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (224..864).contains(&r) && (640..1280).contains(&c) {
                    y[r * w + c] = (72 + ((r * 13 + c * 29) & 0x7F)) as u8;
                } else if r >= 544 {
                    y[r * w + c] = 29;
                }
            }
        }
        let y_orig = y.clone();
        let cb_orig = vec![128u8; cw * ch];
        let cr_orig = vec![128u8; cw * ch];

        let mut acc = ChromaStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for f in 0..geom.frames_per_packet {
            let mut cb = cb_orig.clone();
            let mut cr = cr_orig.clone();
            embed_frame_v2(
                &y,
                &mut cb,
                &mut cr,
                &pkt,
                f,
                &geom,
                &plan,
                f64::from(CHROMA_QIM_DELTA),
            );
            assert_eq!(y, y_orig);
            // Assert zero chroma change on dark background outside bright square
            for r in 0..ch {
                for c in 0..cw {
                    if !((112..432).contains(&r) && (320..640).contains(&c)) {
                        assert_eq!(cb[r * cw + c], 128, "cb modified dark at ({r},{c})");
                        assert_eq!(cr[r * cw + c], 128, "cr modified dark at ({r},{c})");
                    }
                }
            }
            acc.push_yuv(&y, &cb, &cr);
        }
        assert!(acc.is_complete());
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

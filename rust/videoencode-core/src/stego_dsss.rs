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
    check_cancel, emit_progress, round1, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, read_exact_or_eof, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::rs_codec::{decode_interleaved_rs, decode_soft_erasure_rs, encode_interleaved_rs};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, pack_envelope, sanitize_output_filename,
    unpack_envelope,
};
use crate::tools::{
    bt709_color_args, bt709_decode_color_args, build_hwaccel_decode_args,
    build_video_encode_args_with_policy, configure_hidden, require_tool, EncodeMediaPolicy,
};

pub const DSSS_MAGIC: &[u8; 4] = b"VSD1";
pub const DSSS_VERSION: u8 = 2;
pub const DSSS_VERSION_V1: u8 = 1;
pub const DSSS_PROFILE_ID: u8 = 1;
pub const DSSS_HDR_SIZE: usize = 22;
pub const DSSS_BLOCK_SIZE: usize = 8; // v2: 8x8 quadrant-Walsh 2-frame differential
pub const DSSS_V1_BLOCK_SIZE: usize = 16;
pub const DSSS_RS_NSYM: usize = 96;
pub const DSSS_TEMPORAL_SPREAD: usize = 48; // nominal 1080p frames/packet
const DSSS_CODEWORD_BITS: usize = 255 * 8; // 2040
const DSSS_MIN_MEAN_HARD: f64 = 24.0;
const DSSS_MIN_PIXEL_Y: u8 = 32;
const DSSS_MIN_PIXEL_Y_DEC: u8 = 30;
const DSSS_E_INTRA_HI: f64 = 4.0;
const DSSS_E_INTRA_LO: f64 = 2.6;
const DSSS_SAD_MEAN_HI: f64 = 32.0;
const DSSS_SAD_MEAN_LO: f64 = 36.0;
const DSSS_HUBER_CAP: f64 = 10.0;
const TV_MIN: i32 = 32;
const TV_MAX: i32 = 235;
const DEFAULT_MAX_PROBE_PACKETS: usize = 16;

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG (bit-exact with Python stego_dsss.py)
// ---------------------------------------------------------------------------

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
fn splitmix_hash2(seed_key: u64, a: u64, b: u64) -> u64 {
    let mut z = seed_key
        .wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(b.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub fn dsss_frames_per_packet(width: u32, height: u32) -> usize {
    let cols = (width as usize) / DSSS_BLOCK_SIZE;
    let rows = (height as usize) / DSSS_BLOCK_SIZE;
    if cols * rows >= 24_000 {
        48 // 1080p: 24 differential pairs, 381 pairs/bit
    } else {
        60 // 720p: 30 differential pairs, 211 pairs/bit
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DsssGeometry {
    pub width: u32,
    pub height: u32,
    pub cols: usize,
    pub rows: usize,
    pub num_blocks: usize,
    pub num_codewords: usize,
    pub blocks_per_bit: usize,
    pub frames_per_packet: usize,
    pub pairs_per_packet: usize,
    pub rs_data_bytes: usize,
    pub rs_total_bytes: usize,
    pub payload_cap: usize,
}

impl DsssGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let cols = (width as usize) / DSSS_BLOCK_SIZE;
        let rows = (height as usize) / DSSS_BLOCK_SIZE;
        let num_blocks = cols * rows;
        if num_blocks < DSSS_CODEWORD_BITS {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} has only {num_blocks} 8x8 blocks; \
                 stego-dsss requires at least {DSSS_CODEWORD_BITS} blocks"
            )));
        }
        let frames_per_packet = dsss_frames_per_packet(width, height);
        let pairs_per_packet = frames_per_packet / 2;
        let num_codewords = 1usize;
        let blocks_per_bit = (num_blocks * pairs_per_packet) / DSSS_CODEWORD_BITS;
        let data_per_cw = 255 - rs_nsym;
        let rs_data_bytes = num_codewords * data_per_cw;
        let rs_total_bytes = num_codewords * 255;
        let payload_cap = rs_data_bytes.saturating_sub(DSSS_HDR_SIZE);
        if payload_cap == 0 {
            return Err(CoreError::InvalidInput(
                "stego-dsss payload capacity must be positive".to_string(),
            ));
        }
        Ok(Self {
            width,
            height,
            cols,
            rows,
            num_blocks,
            num_codewords,
            blocks_per_bit,
            frames_per_packet,
            pairs_per_packet,
            rs_data_bytes,
            rs_total_bytes,
            payload_cap,
        })
    }
}

struct DsssV2Plan {
    seed_key: u64,
    block_perm: Vec<usize>, // len = num_blocks
    pair_offsets: Vec<usize>,
}

fn build_v2_plan(geom: &DsssGeometry, seed: &[u8; 32]) -> DsssV2Plan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"dsss_v2_key");
    let digest = h.finalize();
    let seed_key = u64::from_le_bytes(digest[0..8].try_into().unwrap());

    let mut perm_rng = SplitMix64::from_seed(seed, b"dsss_v2_perm", 0);
    let mut block_perm: Vec<usize> = (0..geom.num_blocks).collect();
    perm_rng.shuffle(&mut block_perm);

    let mut pair_rng = SplitMix64::from_seed(seed, b"dsss_v2_pair", 0);
    let pair_offsets: Vec<usize> = (0..geom.pairs_per_packet)
        .map(|_| (pair_rng.next_u64() as usize) % DSSS_CODEWORD_BITS)
        .collect();

    DsssV2Plan {
        seed_key,
        block_perm,
        pair_offsets,
    }
}

// Low-frequency 8x8 diagonal quadrant-Walsh basis: +1 on TL/BR 4x4, -1 on TR/BL 4x4
#[inline]
fn quad_walsh_8x8(r: usize, c: usize) -> i32 {
    if (r < 4) == (c < 4) {
        1
    } else {
        -1
    }
}

#[inline]
fn block_stats_8x8(y_plane: &[u8], base: usize, width: usize) -> (u8, f64, f64) {
    let mut min_y = 255u8;
    let mut sum_y = 0u32;
    let mut grad_sum = 0u32;
    let mut ro = base;
    for r in 0..8 {
        let row = &y_plane[ro..ro + 8];
        for c in 0..8 {
            let px = row[c];
            if px < min_y {
                min_y = px;
            }
            sum_y += u32::from(px);
            if c > 0 {
                grad_sum += (i32::from(px) - i32::from(row[c - 1])).unsigned_abs();
            }
            if r > 0 {
                let up = y_plane[ro - width + c];
                grad_sum += (i32::from(px) - i32::from(up)).unsigned_abs();
            }
        }
        ro += width;
    }
    let mean = f64::from(sum_y) * (1.0 / 64.0);
    // |Y(r,c)-Y(r,c-1)| + |Y(r,c)-Y(r-1,c)| per interior pixel (matches spec Section 3.1.B)
    let e_intra = f64::from(grad_sum) * (1.0 / 56.0);
    (min_y, mean, e_intra)
}

#[inline]
fn count_eligible_blocks_8x8(
    y_plane: &[u8],
    geom: &DsssGeometry,
    min_y_thr: u8,
    e_thr: f64,
) -> usize {
    let width = geom.width as usize;
    let mut count = 0usize;
    for br in 0..geom.rows {
        let row_base = br * 8 * width;
        for bc in 0..geom.cols {
            let (min_y, mean, e_intra) = block_stats_8x8(y_plane, row_base + bc * 8, width);
            if min_y >= min_y_thr && mean > DSSS_MIN_MEAN_HARD && e_intra >= e_thr {
                count += 1;
            }
        }
    }
    count
}

#[inline]
fn min_dry_blocks_per_frame(geom: &DsssGeometry) -> usize {
    (geom.num_blocks / 400).max(16)
}

fn embed_pair_v2(
    y0: &mut [u8],
    y1: &mut [u8],
    packet_bytes: &[u8],
    pair_idx: usize,
    geom: &DsssGeometry,
    plan: &DsssV2Plan,
) {
    let width = geom.width as usize;
    let cols = geom.cols;
    let pair_off = plan.pair_offsets[pair_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * width + (blk_idx % cols) * 8;
        let (min0, mean0, e0) = block_stats_8x8(y0, base, width);
        let (min1, mean1, e1) = block_stats_8x8(y1, base, width);

        // Strict dark-flat guard on BOTH frames of the pair
        if min0 < DSSS_MIN_PIXEL_Y || min1 < DSSS_MIN_PIXEL_Y {
            continue;
        }
        if mean0 <= DSSS_MIN_MEAN_HARD || mean1 <= DSSS_MIN_MEAN_HARD {
            continue;
        }
        let e_min = e0.min(e1);
        if e_min < DSSS_E_INTRA_HI {
            continue;
        }
        // Perturbation-invariant SAD_inter on 8x8 block means
        if (mean0 - mean1).abs() > DSSS_SAD_MEAN_HI {
            continue;
        }

        // Embedding-invariant orthogonal motion residual sad_perp (projects out W_quad)
        let mut proj_w = 0.0f64;
        let mut ro_p = base;
        for r in 0..8 {
            for c in 0..8 {
                let d = f64::from(i32::from(y0[ro_p + c]) - i32::from(y1[ro_p + c]));
                proj_w += d * f64::from(quad_walsh_8x8(r, c));
            }
            ro_p += width;
        }
        proj_w *= 1.0 / 64.0;
        let mut sad_perp = 0.0f64;
        ro_p = base;
        for r in 0..8 {
            for c in 0..8 {
                let d = f64::from(i32::from(y0[ro_p + c]) - i32::from(y1[ro_p + c]));
                sad_perp += (d - proj_w * f64::from(quad_walsh_8x8(r, c))).abs();
            }
            ro_p += width;
        }
        if sad_perp * (1.0 / 64.0) > 14.0 {
            continue;
        }

        let bit_i = (perm_slot + pair_off) % DSSS_CODEWORD_BITS;
        let bit = (packet_bytes[bit_i >> 3] >> (7 - (bit_i & 7))) & 1;
        let b_sign = if bit != 0 { 1 } else { -1 };
        let chip = if (splitmix_hash2(key, pair_idx as u64, blk_idx as u64) & 1) == 0 {
            1
        } else {
            -1
        };
        let alpha_px = if mean0.min(mean1) >= 48.0 { 5 } else { 3 };
        let delta0 = b_sign * chip * alpha_px;

        let mut ro = base;
        for r in 0..8 {
            for c in 0..8 {
                let d = delta0 * quad_walsh_8x8(r, c);
                y0[ro + c] = (i32::from(y0[ro + c]) + d).clamp(TV_MIN, TV_MAX) as u8;
                y1[ro + c] = (i32::from(y1[ro + c]) - d).clamp(TV_MIN, TV_MAX) as u8;
            }
            ro += width;
        }
    }
}

fn score_pair_v2(
    y0: &[u8],
    y1: &[u8],
    pair_idx: usize,
    geom: &DsssGeometry,
    plan: &DsssV2Plan,
    bit_scores: &mut [f64; DSSS_CODEWORD_BITS],
    bit_weights: &mut [f64; DSSS_CODEWORD_BITS],
) {
    let width = geom.width as usize;
    let cols = geom.cols;
    let pair_off = plan.pair_offsets[pair_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * width + (blk_idx % cols) * 8;
        let (min0, mean0, e0) = block_stats_8x8(y0, base, width);
        let (min1, mean1, e1) = block_stats_8x8(y1, base, width);

        if min0 < DSSS_MIN_PIXEL_Y_DEC || min1 < DSSS_MIN_PIXEL_Y_DEC {
            continue;
        }
        if mean0 < 30.0 || mean1 < 30.0 {
            continue;
        }
        let e_min = e0.min(e1);
        if e_min < DSSS_E_INTRA_LO {
            continue;
        }
        if (mean0 - mean1).abs() > DSSS_SAD_MEAN_LO {
            continue;
        }

        let mut proj_w = 0.0f64;
        let mut ro_s = base;
        for r in 0..8 {
            for c in 0..8 {
                let d = f64::from(i32::from(y0[ro_s + c]) - i32::from(y1[ro_s + c]));
                proj_w += d * f64::from(quad_walsh_8x8(r, c));
            }
            ro_s += width;
        }
        proj_w *= 1.0 / 64.0;
        let mut sad_perp = 0.0f64;
        ro_s = base;
        for r in 0..8 {
            for c in 0..8 {
                let d = f64::from(i32::from(y0[ro_s + c]) - i32::from(y1[ro_s + c]));
                sad_perp += (d - proj_w * f64::from(quad_walsh_8x8(r, c))).abs();
            }
            ro_s += width;
        }
        if sad_perp * (1.0 / 64.0) > 16.0 {
            continue;
        }

        // Non-vacuous tapered hysteresis weight across [E_INTRA_LO, E_INTRA_HI)
        let w = if e_min >= DSSS_E_INTRA_HI {
            1.0
        } else {
            (e_min - DSSS_E_INTRA_LO) / (DSSS_E_INTRA_HI - DSSS_E_INTRA_LO)
        };

        let mut corr = 0i32;
        let mut ro = base;
        for r in 0..8 {
            for c in 0..8 {
                let diff = i32::from(y0[ro + c]) - i32::from(y1[ro + c]);
                corr += diff * quad_walsh_8x8(r, c);
            }
            ro += width;
        }
        let chip = if (splitmix_hash2(key, pair_idx as u64, blk_idx as u64) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let norm_corr =
            (f64::from(corr) * (1.0 / 64.0) * chip).clamp(-DSSS_HUBER_CAP, DSSS_HUBER_CAP);
        let bit_i = (perm_slot + pair_off) % DSSS_CODEWORD_BITS;
        bit_scores[bit_i] += w * norm_corr;
        bit_weights[bit_i] += w;
    }
}

// ---------------------------------------------------------------------------
// Packet encode / decode (22-byte header + RS(255, 159))
// ---------------------------------------------------------------------------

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
    geom: &DsssGeometry,
) -> Result<Vec<u8>> {
    if payload.len() > geom.payload_cap {
        return Err(CoreError::InvalidInput(format!(
            "DSSS packet payload too large: {} > {}",
            payload.len(),
            geom.payload_cap
        )));
    }
    let mut hasher = Crc32::new();
    hasher.update(payload);
    let crc = hasher.finalize();

    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(DSSS_MAGIC);
    rs_data[4] = DSSS_VERSION;
    rs_data[5] = DSSS_PROFILE_ID;
    rs_data[6] = DSSS_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, geom.num_codewords, DSSS_RS_NSYM)
}

fn parse_decoded_rs_data(
    rs_data: &[u8],
    expected_version: u8,
    payload_cap: usize,
    rs_corrected: usize,
) -> Option<DecodedPacket> {
    if rs_data.len() < DSSS_HDR_SIZE || &rs_data[0..4] != DSSS_MAGIC {
        return None;
    }
    let ver = rs_data[4];
    let prof = rs_data[5];
    let nsym = rs_data[6] as usize;
    if ver != expected_version || prof != DSSS_PROFILE_ID || nsym != DSSS_RS_NSYM {
        return None;
    }
    let pkt_idx = u32::from_le_bytes(rs_data[8..12].try_into().ok()?);
    let total_pkts = u32::from_le_bytes(rs_data[12..16].try_into().ok()?);
    let plen = u16::from_le_bytes(rs_data[16..18].try_into().ok()?) as usize;
    let stored_crc = u32::from_le_bytes(rs_data[18..22].try_into().ok()?);
    if total_pkts == 0 || pkt_idx >= total_pkts || plen > payload_cap {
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
}

fn try_decode_packet_v2_soft(
    bit_scores: &[f64; DSSS_CODEWORD_BITS],
    bit_weights: &[f64; DSSS_CODEWORD_BITS],
    geom: &DsssGeometry,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(bit_scores, bit_weights, DSSS_RS_NSYM, |rs_data, fixed| {
        parse_decoded_rs_data(rs_data, DSSS_VERSION, geom.payload_cap, fixed)
    })
}

// ---------------------------------------------------------------------------
// Legacy v1 decode support (single-pass backward compatibility)
// ---------------------------------------------------------------------------

struct DsssV1State {
    cols: usize,
    width: usize,
    num_cw: usize,
    bpb: usize,
    rs_total: usize,
    payload_cap: usize,
    w1: [f64; 16],
    w2: [f64; 16],
    inv_norm: f64,
    block_offsets: Vec<usize>,
    chip_signs: Vec<f64>,
    frame_scores: Vec<Vec<f64>>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    locked_offset: Option<usize>,
    groups_checked: usize,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
    disabled: bool,
}

impl DsssV1State {
    fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let cols = (width as usize) / DSSS_V1_BLOCK_SIZE;
        let rows = (height as usize) / DSSS_V1_BLOCK_SIZE;
        let num_blocks = cols * rows;
        if num_blocks < DSSS_CODEWORD_BITS {
            return None;
        }
        let num_cw = ((num_blocks / 3) / DSSS_CODEWORD_BITS).max(1);
        let bpb = (num_blocks / (num_cw * DSSS_CODEWORD_BITS)).clamp(1, 4);
        let rs_total = num_cw * 255;
        let payload_cap = (num_cw * (255 - DSSS_RS_NSYM)).saturating_sub(DSSS_HDR_SIZE);

        let mut perm_rng = SplitMix64::from_seed(seed, b"dsss_perm", 0);
        let mut all_blocks: Vec<usize> = (0..num_blocks).collect();
        perm_rng.shuffle(&mut all_blocks);
        let total_slots = rs_total * 8 * bpb;
        let w = width as usize;
        let block_offsets: Vec<usize> = all_blocks
            .into_iter()
            .take(total_slots)
            .map(|blk| (blk / cols) * 16 * w + (blk % cols) * 16)
            .collect();
        let chip_signs: Vec<f64> = (0..total_slots)
            .map(|s| {
                let mut rng = SplitMix64::from_seed(seed, b"dsss_chip", s as u32);
                if (rng.next_u64() & 1) == 0 {
                    1.0
                } else {
                    -1.0
                }
            })
            .collect();

        let mut w1 = [0.0f64; 16];
        let mut w2 = [0.0f64; 16];
        let mut n1 = 0.0f64;
        let mut n2 = 0.0f64;
        for i in 0..16 {
            let x = i as f64 + 0.5;
            w1[i] = (PI * x / 16.0).sin();
            w2[i] = (TAU * x / 16.0).sin();
            n1 += w1[i] * w1[i];
            n2 += w2[i] * w2[i];
        }
        Some(Self {
            cols,
            width: w,
            num_cw,
            bpb,
            rs_total,
            payload_cap,
            w1,
            w2,
            inv_norm: 1.0 / (n1 * n2),
            block_offsets,
            chip_signs,
            frame_scores: Vec::new(),
            found: HashMap::new(),
            expected_total: None,
            locked_offset: None,
            groups_checked: 0,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
            disabled: false,
        })
    }

    fn push_y(&mut self, y_plane: &[u8]) {
        if self.disabled {
            return;
        }
        let _ = self.cols;
        let total_bits = self.rs_total * 8;
        let mut scores = vec![0.0f64; total_bits];
        let width = self.width;
        let bpb = self.bpb;
        for (bit_i, slot) in scores.iter_mut().enumerate() {
            let mut acc = 0.0f64;
            for k in 0..bpb {
                let s = bit_i * bpb + k;
                let base = self.block_offsets[s];
                let mut sum_mean = 0u32;
                let mut p_sin = 0.0f64;
                let mut ro = base;
                for r in 0..16 {
                    let row = &y_plane[ro..ro + 16];
                    let mut d1 = 0.0f64;
                    let mut d2 = 0.0f64;
                    for c in 0..16 {
                        let px = row[c];
                        sum_mean += u32::from(px);
                        d1 += f64::from(px) * self.w1[c];
                        d2 += f64::from(px) * self.w2[c];
                    }
                    p_sin += self.w1[r] * d2 + self.w2[r] * d1;
                    ro += width;
                }
                let mean = f64::from(sum_mean) * (1.0 / 256.0);
                let wgt = if mean < 28.0 {
                    0.0
                } else if mean < 52.0 {
                    (mean - 28.0) / 24.0
                } else {
                    1.0
                };
                acc += wgt * p_sin * self.inv_norm * self.chip_signs[s];
            }
            *slot = acc;
        }
        self.frame_scores.push(scores);
        let t = 4usize;
        if let Some(off) = self.locked_offset {
            while self.frame_scores.len() >= off + (self.groups_checked + 1) * t {
                let start = off + self.groups_checked * t;
                self.groups_checked += 1;
                let raw = self.sum_to_bytes(&self.frame_scores[start..start + t]);
                match self.try_decode(&raw) {
                    Some(pkt) => {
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
            }
        } else if self.frame_scores.len() >= t {
            let start = self.frame_scores.len() - t;
            let raw = self.sum_to_bytes(&self.frame_scores[start..start + t]);
            if let Some(pkt) = self.try_decode(&raw) {
                self.locked_offset = Some(start % t);
                self.expected_total = Some(pkt.total_pkts);
                self.rs_fixed += pkt.rs_corrected;
                self.found.insert(pkt.pkt_idx, pkt);
                self.groups_checked = (start - (start % t)) / t + 1;
            } else if self.frame_scores.len() >= DEFAULT_MAX_PROBE_PACKETS * t {
                self.disabled = true;
                self.frame_scores.clear();
            }
        }
    }

    fn sum_to_bytes(&self, rows: &[Vec<f64>]) -> Vec<u8> {
        let mut out = vec![0u8; self.rs_total];
        for (byte_i, bslot) in out.iter_mut().enumerate() {
            let mut v = 0u8;
            for b in 0..8 {
                let bit_i = byte_i * 8 + b;
                let s: f64 = rows.iter().map(|r| r[bit_i]).sum();
                if s >= 0.0 {
                    v |= 1 << (7 - b);
                }
            }
            *bslot = v;
        }
        out
    }

    fn try_decode(&self, raw: &[u8]) -> Option<DecodedPacket> {
        let (rs_data, fixed) = decode_interleaved_rs(raw, self.num_cw, DSSS_RS_NSYM).ok()?;
        parse_decoded_rs_data(&rs_data, DSSS_VERSION_V1, self.payload_cap, fixed)
    }

    fn finalize_blob(&self) -> Option<(Vec<u8>, usize, usize, usize)> {
        let tot = self.expected_total?;
        if self.found.len() < tot as usize {
            return None;
        }
        let mut blob = Vec::new();
        for i in 0..tot {
            blob.extend_from_slice(&self.found[&i].payload);
        }
        Some((blob, self.rs_fixed, self.dupes, self.corrupt))
    }
}

// ---------------------------------------------------------------------------
// Single-pass Streaming Accumulator (used by dispatch.rs fan-out)
// ---------------------------------------------------------------------------

pub(crate) struct DsssStreamAccumulator {
    geom: DsssGeometry,
    plan: DsssV2Plan,
    min_dry_frame: usize,
    pending_y0: Option<Vec<u8>>,
    pair_idx: usize,
    bit_scores: Box<[f64; DSSS_CODEWORD_BITS]>,
    bit_weights: Box<[f64; DSSS_CODEWORD_BITS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
    v1: Option<DsssV1State>,
}

impl DsssStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = DsssGeometry::new(width, height, DSSS_RS_NSYM).ok()?;
        let plan = build_v2_plan(&geom, seed);
        let min_dry_frame = min_dry_blocks_per_frame(&geom);
        let v1 = DsssV1State::new(width, height, seed);
        Some(Self {
            geom,
            plan,
            min_dry_frame,
            pending_y0: None,
            pair_idx: 0,
            bit_scores: Box::new([0.0f64; DSSS_CODEWORD_BITS]),
            bit_weights: Box::new([0.0f64; DSSS_CODEWORD_BITS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
            v1,
        })
    }

    pub(crate) fn push_y(&mut self, y_plane: &[u8]) {
        let locked_v2 = self.is_locked_v2();
        if let Some(ref mut v1) = self.v1 {
            if !locked_v2 {
                v1.push_y(y_plane);
            }
        }
        // Skip pure black / ultra-dark frames without advancing pair index
        let dry =
            count_eligible_blocks_8x8(y_plane, &self.geom, DSSS_MIN_PIXEL_Y_DEC, DSSS_E_INTRA_LO);
        if dry < self.min_dry_frame {
            return;
        }
        if let Some(y0) = self.pending_y0.take() {
            score_pair_v2(
                &y0,
                y_plane,
                self.pair_idx,
                &self.geom,
                &self.plan,
                &mut self.bit_scores,
                &mut self.bit_weights,
            );
            self.pair_idx += 1;
            if self.pair_idx >= self.geom.pairs_per_packet {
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
                self.pair_idx = 0;
            }
        } else {
            self.pending_y0 = Some(y_plane.to_vec());
        }
    }

    pub(crate) fn is_locked_v2(&self) -> bool {
        self.expected_total.is_some()
    }

    pub(crate) fn is_complete(&self) -> bool {
        if let Some(tot) = self.expected_total {
            if self.found.len() == tot as usize {
                return true;
            }
        }
        if let Some(ref v1) = self.v1 {
            if let Some(tot) = v1.expected_total {
                if v1.found.len() == tot as usize {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, DsssGeometry, usize, usize, usize)> {
        if let Some(tot) = self.expected_total {
            if self.found.len() == tot as usize {
                let mut blob = Vec::new();
                for i in 0..tot {
                    blob.extend_from_slice(&self.found[&i].payload);
                }
                return Some((blob, self.geom, self.rs_fixed, self.dupes, self.corrupt));
            }
        }
        if let Some(ref v1) = self.v1 {
            if let Some((blob, fixed, dupes, corrupt)) = v1.finalize_blob() {
                return Some((blob, self.geom, fixed, dupes, corrupt));
            }
        }
        None
    }

    #[allow(dead_code)]
    pub(crate) fn geom(&self) -> DsssGeometry {
        self.geom
    }
}

// ---------------------------------------------------------------------------
// Encode / Decode / Inspect Entry Points
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn encode_dsss_file(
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

    let geom = DsssGeometry::new(width, height, DSSS_RS_NSYM)?;
    let repeats = repeats.max(1);
    let resolved_crf = crf.unwrap_or(config.crf);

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
                "Cover video is too short ({est} frames) for stego-dsss payload: \
                 need at least {min_frames_needed} eligible frames ({unique_pkts} packets x F={}), \
                 envelope {} B). Use a longer cover video or stego-sei/stego-audio.",
                geom.frames_per_packet,
                envelope_blob.len()
            )));
        }
    }

    let seed = derive_channel_seed(password, keyfile)?;
    let plan = build_v2_plan(&geom, &seed);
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

    let min_dry_frame = min_dry_blocks_per_frame(&geom);
    let target_embed_pairs = unique_pkts * geom.pairs_per_packet * repeats;

    let y_size = (width as usize) * (height as usize);
    let uv_size = ((width as usize) / 2) * ((height as usize) / 2) * 2;
    let frame_size = y_size + uv_size;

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

    let policy = EncodeMediaPolicy {
        disable_b_frames: true,
        gop_len: Some(fps.max(1).div_ceil(4) * 4),
        prefer_sw: false,
    };
    let vcodec_args =
        build_video_encode_args_with_policy(&ffmpeg, &config.vcodec, resolved_crf, policy);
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

    let mut r_stdout = r_guard.child.stdout.take().expect("dsss reader stdout");
    let mut r_stderr = r_guard.child.stderr.take().expect("dsss reader stderr");
    let mut w_stdin = w_guard.child.stdin.take().expect("dsss writer stdin");
    let mut w_stderr = w_guard.child.stderr.take().expect("dsss writer stderr");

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
    let mut embedded_pairs = 0usize;
    let mut pending_f0: Option<Vec<u8>> = None;
    let mut skipped_between: Vec<Vec<u8>> = Vec::new();
    let mut last_emit = Instant::now();
    let total_est = est_cover_frames.unwrap_or(min_frames_needed);

    loop {
        check_cancel(cancel)?;
        let mut buf = vec![0u8; frame_size];
        let n = read_exact_or_eof(&mut r_stdout, &mut buf)?;
        if n < frame_size {
            break;
        }
        let dry =
            count_eligible_blocks_8x8(&buf[..y_size], &geom, DSSS_MIN_PIXEL_Y, DSSS_E_INTRA_HI);
        if dry < min_dry_frame || embedded_pairs >= target_embed_pairs {
            if pending_f0.is_some() {
                skipped_between.push(buf);
            } else {
                w_stdin.write_all(&buf)?;
            }
            frames_processed += 1;
        } else if let Some(mut f0) = pending_f0.take() {
            let pkt_i = (embedded_pairs / geom.pairs_per_packet) % unique_pkts;
            let p_idx = embedded_pairs % geom.pairs_per_packet;
            embed_pair_v2(
                &mut f0[..y_size],
                &mut buf[..y_size],
                &packets[pkt_i],
                p_idx,
                &geom,
                &plan,
            );
            w_stdin.write_all(&f0)?;
            for sk in skipped_between.drain(..) {
                w_stdin.write_all(&sk)?;
            }
            w_stdin.write_all(&buf)?;
            embedded_pairs += 1;
            frames_processed += 1;
        } else {
            pending_f0 = Some(buf);
            frames_processed += 1;
        }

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
                    format!("DSSS embedding frame {frames_processed}/{total_est}"),
                ),
            );
            last_emit = Instant::now();
        }
    }

    if let Some(f0) = pending_f0.take() {
        w_stdin.write_all(&f0)?;
    }
    for sk in skipped_between.drain(..) {
        w_stdin.write_all(&sk)?;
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
            "FFmpeg stego-dsss encode failed: {}",
            w_err.trim()
        )));
    }
    let min_pairs_needed = unique_pkts * geom.pairs_per_packet;
    if embedded_pairs < min_pairs_needed {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({} eligible, need {}) \
             for stego-dsss. Try a brighter/textured cover or use stego-sei / stego-audio.",
            embedded_pairs * 2,
            min_pairs_needed * 2
        )));
    }

    let embedded_frames = embedded_pairs * 2;
    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let actual_repeats = (embedded_pairs / min_pairs_needed).max(1);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "DSSS embedding complete."),
    );

    let mut out_cfg = preset_config("stego-dsss").unwrap_or_else(|_| config.clone());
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
        stego_mode: Some("stego-dsss".to_string()),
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

fn collect_dsss_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<(Vec<u8>, DsssGeometry, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc = DsssStreamAccumulator::new(info.width, info.height, &seed).ok_or_else(|| {
        CoreError::Format(format!(
            "Frame resolution {}x{} unsupported for stego-dsss",
            info.width, info.height
        ))
    })?;

    let y_size = (info.width as usize) * (info.height as usize);
    let uv_size = ((info.width as usize) / 2) * ((info.height as usize) / 2) * 2;
    let frame_size = y_size + uv_size;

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
    let mut stdout = guard.child.stdout.take().expect("dsss dec stdout");
    let mut stderr = guard.child.stderr.take().expect("dsss dec stderr");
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
        acc.push_y(&buf[..y_size]);
        if acc.is_complete() {
            break;
        }
        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
            emit_progress(
                progress_cb,
                ProgressEvent::simple("decoding", 50.0, "Correlating DSSS frames..."),
            );
            last_emit = Instant::now();
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    let (blob, geom, rs_fixed, dupes, corrupt) = acc.finalize_blob().ok_or_else(|| {
        CoreError::Format("No valid stego-dsss payload found in video".to_string())
    })?;
    Ok((blob, geom, info, rs_fixed, dupes, corrupt))
}

pub fn inspect_dsss_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_dsss_blob(video_path, password, keyfile, stream_info, cancel, None)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_dsss(&info, &geom),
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
        stego_mode: Some("stego-dsss".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_dsss_video(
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
    let (blob, geom, info, rs_fixed, dupes, corrupt) = collect_dsss_blob(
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
        ProgressEvent::simple("finalizing", 100.0, "DSSS decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: out_file.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: elapsed,
        filename: safe_name,
        stream: stream_info_dsss(&info, &geom),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some("stego-dsss".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

pub(crate) fn stream_info_dsss(info: &BasicProbeInfo, geom: &DsssGeometry) -> StreamInfo {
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
    fn test_dsss_zero_diff_in_flat_dark_background() {
        let w = 1920usize;
        let h = 1080usize;
        let geom = DsssGeometry::new(w as u32, h as u32, DSSS_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_v2_plan(&geom, &seed);
        let payload = b"dark-bg dsss test!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        // 80% dark flat (Y=18 on left, Y=29 on bottom), 20% bright textured square (< 25% cliff!)
        let mut base_y0 = vec![18u8; w * h];
        let mut base_y1 = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (220..860).contains(&r) && (640..1280).contains(&c) {
                    let v = (60 + ((r * 13 + c * 29) & 0x7F)) as u8;
                    base_y0[r * w + c] = v;
                    base_y1[r * w + c] = v;
                } else if r >= 540 {
                    base_y0[r * w + c] = 29;
                    base_y1[r * w + c] = 29;
                }
            }
        }

        let mut acc = DsssStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for pair_idx in 0..geom.pairs_per_packet {
            let mut y0 = base_y0.clone();
            let mut y1 = base_y1.clone();
            embed_pair_v2(&mut y0, &mut y1, &pkt, pair_idx, &geom, &plan);

            // Assert ZERO modified pixels anywhere outside the bright textured square
            for r in 0..h {
                for c in 0..w {
                    if !((220..860).contains(&r) && (640..1280).contains(&c)) {
                        assert_eq!(
                            y0[r * w + c],
                            base_y0[r * w + c],
                            "y0 modified dark at ({r},{c})"
                        );
                        assert_eq!(
                            y1[r * w + c],
                            base_y1[r * w + c],
                            "y1 modified dark at ({r},{c})"
                        );
                    }
                }
            }
            acc.push_y(&y0);
            acc.push_y(&y1);
        }

        assert!(
            acc.is_complete(),
            "dsss v2 failed to decode on 80% dark frame"
        );
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

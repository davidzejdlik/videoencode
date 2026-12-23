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

pub const TEMP_MAGIC: &[u8; 4] = b"VST1";
pub const TEMP_VERSION: u8 = 2;
pub const TEMP_PROFILE_ID: u8 = 1;
pub const TEMP_HDR_SIZE: usize = 22;
pub const TEMP_BLOCK_SIZE: usize = 8; // 8x8x4 spatiotemporal cube
pub const TEMP_GOP: usize = 4;
pub const TEMP_QIM_DELTA: u32 = 4;
pub const TEMP_RS_NSYM: usize = 96;
const TEMP_CODEWORD_BITS: usize = 255 * 8; // 2040
const TEMP_TAU: [i32; 4] = [1, -1, -1, 1]; // zero-DC, zero-linear-drift 15 Hz basis
const TEMP_MIN_PIXEL_Y: u8 = 32;
const TEMP_MIN_PIXEL_Y_DEC: u8 = 30;
const TEMP_MIN_MEAN_HARD: f64 = 24.0;
const TEMP_E_INTRA_HI: f64 = 4.0;
const TEMP_E_INTRA_LO: f64 = 2.6;
const TEMP_SAD_MEAN_HI: f64 = 32.0;
const TEMP_SAD_MEAN_LO: f64 = 36.0;
const TEMP_HUBER_CAP: f64 = 8.0;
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
pub fn temporal_frames_per_packet(width: u32, height: u32) -> usize {
    let cols = (width as usize) / TEMP_BLOCK_SIZE;
    let rows = (height as usize) / TEMP_BLOCK_SIZE;
    if cols * rows >= 24_000 {
        48 // 1080p: 12 GOPs
    } else {
        60 // 720p: 15 GOPs
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TemporalGeometry {
    pub width: u32,
    pub height: u32,
    pub cols: usize,
    pub rows: usize,
    pub num_blocks: usize,
    pub num_codewords: usize,
    pub frames_per_packet: usize,
    pub gops_per_packet: usize,
    pub rs_data_bytes: usize,
    pub rs_total_bytes: usize,
    pub payload_cap: usize,
}

impl TemporalGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let cols = (width as usize) / TEMP_BLOCK_SIZE;
        let rows = (height as usize) / TEMP_BLOCK_SIZE;
        let num_blocks = cols * rows;
        if num_blocks < 400 {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} has only {num_blocks} 8x8 blocks; \
                 stego-temporal requires at least 400"
            )));
        }
        let frames_per_packet = temporal_frames_per_packet(width, height);
        let gops_per_packet = frames_per_packet / TEMP_GOP;
        let num_codewords = 1usize;
        let rs_data_bytes = 255 - rs_nsym;
        let rs_total_bytes = 255;
        let payload_cap = rs_data_bytes.saturating_sub(TEMP_HDR_SIZE);
        Ok(Self {
            width,
            height,
            cols,
            rows,
            num_blocks,
            num_codewords,
            frames_per_packet,
            gops_per_packet,
            rs_data_bytes,
            rs_total_bytes,
            payload_cap,
        })
    }
}

struct TemporalPlan {
    seed_key: u64,
    block_perm: Vec<usize>,
    gop_offsets: Vec<usize>,
}

fn build_plan(geom: &TemporalGeometry, seed: &[u8; 32]) -> TemporalPlan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"temp_v2_key");
    let digest = h.finalize();
    let seed_key = u64::from_le_bytes(digest[0..8].try_into().unwrap());

    let mut perm_rng = SplitMix64::from_seed(seed, b"temp_v2_perm", 0);
    let mut block_perm: Vec<usize> = (0..geom.num_blocks).collect();
    perm_rng.shuffle(&mut block_perm);

    let mut gop_rng = SplitMix64::from_seed(seed, b"temp_v2_gop", 0);
    let gop_offsets: Vec<usize> = (0..geom.gops_per_packet)
        .map(|_| (gop_rng.next_u64() as usize) % TEMP_CODEWORD_BITS)
        .collect();

    TemporalPlan {
        seed_key,
        block_perm,
        gop_offsets,
    }
}

// Two orthogonal spatial Walsh bases on 8x8: diagonal quadrant (mode 0) & left/right (mode 1)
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
                grad_sum += (i32::from(px) - i32::from(y_plane[ro - width + c])).unsigned_abs();
            }
        }
        ro += width;
    }
    (
        min_y,
        f64::from(sum_y) * (1.0 / 64.0),
        f64::from(grad_sum) * (1.0 / 56.0),
    )
}

#[inline]
fn count_eligible_8x8(y_plane: &[u8], geom: &TemporalGeometry, min_y_thr: u8, e_thr: f64) -> usize {
    let width = geom.width as usize;
    let mut count = 0usize;
    for br in 0..geom.rows {
        let rb = br * 8 * width;
        for bc in 0..geom.cols {
            let (min_y, mean, e_intra) = block_stats_8x8(y_plane, rb + bc * 8, width);
            if min_y >= min_y_thr && mean > TEMP_MIN_MEAN_HARD && e_intra >= e_thr {
                count += 1;
            }
        }
    }
    count
}

#[inline]
fn min_dry_per_frame(geom: &TemporalGeometry) -> usize {
    (geom.num_blocks / 400).max(16)
}

fn embed_gop_v2(
    frames: &mut [&mut [u8]; 4],
    packet_bytes: &[u8],
    gop_idx: usize,
    geom: &TemporalGeometry,
    plan: &TemporalPlan,
) {
    let width = geom.width as usize;
    let cols = geom.cols;
    let g_off = plan.gop_offsets[gop_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * width + (blk_idx % cols) * 8;
        let mut min_all = 255u8;
        let mut min_mean = 255.0f64;
        let mut max_mean = 0.0f64;
        let mut min_e = f64::MAX;
        for f in frames.iter() {
            let (mn, me, ei) = block_stats_8x8(f, base, width);
            min_all = min_all.min(mn);
            min_mean = min_mean.min(me);
            max_mean = max_mean.max(me);
            min_e = min_e.min(ei);
        }
        if min_all < TEMP_MIN_PIXEL_Y
            || min_mean <= TEMP_MIN_MEAN_HARD
            || min_e < TEMP_E_INTRA_HI
            || (max_mean - min_mean) > TEMP_SAD_MEAN_HI
        {
            continue;
        }

        // Embedding-invariant orthogonal temporal residual sad_perp (projects out W_diag & W_LR)
        let mut p0 = 0.0f64;
        let mut p1 = 0.0f64;
        let mut ro_p = 0usize;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_p + c;
                let tv = f64::from(
                    i32::from(frames[0][idx])
                        - i32::from(frames[1][idx])
                        - i32::from(frames[2][idx])
                        + i32::from(frames[3][idx]),
                );
                p0 += tv * f64::from(walsh_8_diag(r, c));
                p1 += tv * f64::from(walsh_8_lr(c));
            }
            ro_p += width;
        }
        p0 *= 1.0 / 64.0;
        p1 *= 1.0 / 64.0;
        let mut sad_perp = 0.0f64;
        ro_p = 0;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_p + c;
                let tv = f64::from(
                    i32::from(frames[0][idx])
                        - i32::from(frames[1][idx])
                        - i32::from(frames[2][idx])
                        + i32::from(frames[3][idx]),
                );
                sad_perp +=
                    (tv - p0 * f64::from(walsh_8_diag(r, c)) - p1 * f64::from(walsh_8_lr(c))).abs();
            }
            ro_p += width;
        }
        if sad_perp * (1.0 / 64.0) > 18.0 {
            continue;
        }

        // 2 orthogonal spatial modes per cube (diag + LR)
        let alpha = 2;
        let bit_base = (perm_slot * 2 + g_off) % TEMP_CODEWORD_BITS;
        let b0 = (packet_bytes[bit_base >> 3] >> (7 - (bit_base & 7))) & 1;
        let b1_idx = (bit_base + 1) % TEMP_CODEWORD_BITS;
        let b1 = (packet_bytes[b1_idx >> 3] >> (7 - (b1_idx & 7))) & 1;
        let c0 = if (splitmix_hash2(key, gop_idx as u64, (blk_idx * 2) as u64) & 1) == 0 {
            1
        } else {
            -1
        };
        let c1 = if (splitmix_hash2(key, gop_idx as u64, (blk_idx * 2 + 1) as u64) & 1) == 0 {
            1
        } else {
            -1
        };
        let s0 = (if b0 != 0 { 1 } else { -1 }) * c0 * alpha;
        let s1 = (if b1 != 0 { 1 } else { -1 }) * c1 * alpha;

        for (t, frame) in frames.iter_mut().enumerate() {
            let tt = TEMP_TAU[t];
            let mut ro = base;
            for r in 0..8 {
                for c in 0..8 {
                    let sp = s0 * walsh_8_diag(r, c) + s1 * walsh_8_lr(c);
                    let d = (sp * tt).clamp(-4, 4);
                    frame[ro + c] = (i32::from(frame[ro + c]) + d).clamp(TV_MIN, TV_MAX) as u8;
                }
                ro += width;
            }
        }
    }
}

fn score_gop_v2(
    frames: &[&[u8]; 4],
    gop_idx: usize,
    geom: &TemporalGeometry,
    plan: &TemporalPlan,
    bit_scores: &mut [f64; TEMP_CODEWORD_BITS],
    bit_weights: &mut [f64; TEMP_CODEWORD_BITS],
) {
    let width = geom.width as usize;
    let cols = geom.cols;
    let g_off = plan.gop_offsets[gop_idx];
    let key = plan.seed_key;

    for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
        let base = (blk_idx / cols) * 8 * width + (blk_idx % cols) * 8;
        let mut min_all = 255u8;
        let mut min_mean = 255.0f64;
        let mut max_mean = 0.0f64;
        let mut min_e = f64::MAX;
        for f in frames.iter() {
            let (mn, me, ei) = block_stats_8x8(f, base, width);
            min_all = min_all.min(mn);
            min_mean = min_mean.min(me);
            max_mean = max_mean.max(me);
            min_e = min_e.min(ei);
        }
        if min_all < TEMP_MIN_PIXEL_Y_DEC
            || min_mean < 30.0
            || min_e < TEMP_E_INTRA_LO
            || (max_mean - min_mean) > TEMP_SAD_MEAN_LO
        {
            continue;
        }
        let w = if min_e >= TEMP_E_INTRA_HI {
            1.0
        } else {
            (min_e - TEMP_E_INTRA_LO) / (TEMP_E_INTRA_HI - TEMP_E_INTRA_LO)
        };

        let mut corr0 = 0i32;
        let mut corr1 = 0i32;
        let mut ro_off = 0usize;
        for r in 0..8 {
            for c in 0..8 {
                let idx = base + ro_off + c;
                let tv = i32::from(frames[0][idx])
                    - i32::from(frames[1][idx])
                    - i32::from(frames[2][idx])
                    + i32::from(frames[3][idx]);
                corr0 += tv * walsh_8_diag(r, c);
                corr1 += tv * walsh_8_lr(c);
            }
            ro_off += width;
        }
        let p0 = f64::from(corr0) * (1.0 / 64.0);
        let p1 = f64::from(corr1) * (1.0 / 64.0);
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
                sad_perp +=
                    (tv - p0 * f64::from(walsh_8_diag(r, c)) - p1 * f64::from(walsh_8_lr(c))).abs();
            }
            ro_off += width;
        }
        if sad_perp * (1.0 / 64.0) > 20.0 {
            continue;
        }

        let bit_base = (perm_slot * 2 + g_off) % TEMP_CODEWORD_BITS;
        let b1_idx = (bit_base + 1) % TEMP_CODEWORD_BITS;
        let c0 = if (splitmix_hash2(key, gop_idx as u64, (blk_idx * 2) as u64) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let c1 = if (splitmix_hash2(key, gop_idx as u64, (blk_idx * 2 + 1) as u64) & 1) == 0 {
            1.0
        } else {
            -1.0
        };
        let sc0 = (f64::from(corr0) * (1.0 / 256.0) * c0).clamp(-TEMP_HUBER_CAP, TEMP_HUBER_CAP);
        let sc1 = (f64::from(corr1) * (1.0 / 256.0) * c1).clamp(-TEMP_HUBER_CAP, TEMP_HUBER_CAP);
        bit_scores[bit_base] += w * sc0;
        bit_weights[bit_base] += w;
        bit_scores[b1_idx] += w * sc1;
        bit_weights[b1_idx] += w;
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
    geom: &TemporalGeometry,
) -> Result<Vec<u8>> {
    if payload.len() > geom.payload_cap {
        return Err(CoreError::InvalidInput(format!(
            "Temporal packet payload too large: {} > {}",
            payload.len(),
            geom.payload_cap
        )));
    }
    let mut hasher = Crc32::new();
    hasher.update(payload);
    let crc = hasher.finalize();

    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(TEMP_MAGIC);
    rs_data[4] = TEMP_VERSION;
    rs_data[5] = TEMP_PROFILE_ID;
    rs_data[6] = TEMP_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, geom.num_codewords, TEMP_RS_NSYM)
}

fn try_decode_packet_v2_soft(
    bit_scores: &[f64; TEMP_CODEWORD_BITS],
    bit_weights: &[f64; TEMP_CODEWORD_BITS],
    geom: &TemporalGeometry,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(
        bit_scores,
        bit_weights,
        TEMP_RS_NSYM,
        |rs_data, rs_corrected| {
            if rs_data.len() < TEMP_HDR_SIZE || &rs_data[0..4] != TEMP_MAGIC {
                return None;
            }
            if rs_data[4] != TEMP_VERSION
                || rs_data[5] != TEMP_PROFILE_ID
                || rs_data[6] as usize != TEMP_RS_NSYM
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

pub(crate) struct TemporalStreamAccumulator {
    geom: TemporalGeometry,
    plan: TemporalPlan,
    min_dry: usize,
    gop_buf: Vec<Vec<u8>>,
    gop_idx: usize,
    bit_scores: Box<[f64; TEMP_CODEWORD_BITS]>,
    bit_weights: Box<[f64; TEMP_CODEWORD_BITS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

impl TemporalStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = TemporalGeometry::new(width, height, TEMP_RS_NSYM).ok()?;
        let plan = build_plan(&geom, seed);
        let min_dry = min_dry_per_frame(&geom);
        Some(Self {
            geom,
            plan,
            min_dry,
            gop_buf: Vec::with_capacity(TEMP_GOP),
            gop_idx: 0,
            bit_scores: Box::new([0.0f64; TEMP_CODEWORD_BITS]),
            bit_weights: Box::new([0.0f64; TEMP_CODEWORD_BITS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
        })
    }

    pub(crate) fn push_y(&mut self, y_plane: &[u8]) {
        let dry = count_eligible_8x8(y_plane, &self.geom, TEMP_MIN_PIXEL_Y_DEC, TEMP_E_INTRA_LO);
        if dry < self.min_dry {
            return;
        }
        self.gop_buf.push(y_plane.to_vec());
        if self.gop_buf.len() < TEMP_GOP {
            return;
        }
        let refs: [&[u8]; 4] = [
            &self.gop_buf[0],
            &self.gop_buf[1],
            &self.gop_buf[2],
            &self.gop_buf[3],
        ];
        score_gop_v2(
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
            self.gop_idx = 0;
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        if let Some(tot) = self.expected_total {
            self.found.len() == tot as usize
        } else {
            false
        }
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, TemporalGeometry, usize, usize, usize)> {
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
pub fn encode_temporal_file(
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

    let geom = TemporalGeometry::new(width, height, TEMP_RS_NSYM)?;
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
                "Cover video is too short ({est} frames) for stego-temporal payload: \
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
    let target_embed_gops = unique_pkts * geom.gops_per_packet * repeats;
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

    let mut r_stdout = r_guard.child.stdout.take().expect("temp reader stdout");
    let mut r_stderr = r_guard.child.stderr.take().expect("temp reader stderr");
    let mut w_stdin = w_guard.child.stdin.take().expect("temp writer stdin");
    let mut w_stderr = w_guard.child.stderr.take().expect("temp writer stderr");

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
    let mut gop_slots: Vec<(bool, Vec<u8>)> = Vec::new(); // (is_eligible, frame)
    let mut eligible_in_buf = 0usize;
    let mut last_emit = Instant::now();
    let total_est = est_cover_frames.unwrap_or(min_frames_needed);

    loop {
        check_cancel(cancel)?;
        let mut buf = vec![0u8; frame_size];
        let n = read_exact_or_eof(&mut r_stdout, &mut buf)?;
        if n < frame_size {
            break;
        }
        let dry = count_eligible_8x8(&buf[..y_size], &geom, TEMP_MIN_PIXEL_Y, TEMP_E_INTRA_HI);
        let eligible = dry >= min_dry && embedded_gops < target_embed_gops;
        if !eligible && gop_slots.is_empty() {
            w_stdin.write_all(&buf)?;
        } else {
            if eligible {
                eligible_in_buf += 1;
            }
            gop_slots.push((eligible, buf));
            if eligible_in_buf == TEMP_GOP {
                let mut indices = [0usize; 4];
                let mut pos = 0usize;
                for (i, (el, _)) in gop_slots.iter().enumerate() {
                    if *el {
                        indices[pos] = i;
                        pos += 1;
                    }
                }
                let pkt_i = (embedded_gops / geom.gops_per_packet) % unique_pkts;
                let g_idx = embedded_gops % geom.gops_per_packet;
                // Extract mutable slices safely
                let mut y0 = gop_slots[indices[0]].1[..y_size].to_vec();
                let mut y1 = gop_slots[indices[1]].1[..y_size].to_vec();
                let mut y2 = gop_slots[indices[2]].1[..y_size].to_vec();
                let mut y3 = gop_slots[indices[3]].1[..y_size].to_vec();
                {
                    let mut refs: [&mut [u8]; 4] = [&mut y0, &mut y1, &mut y2, &mut y3];
                    embed_gop_v2(&mut refs, &packets[pkt_i], g_idx, &geom, &plan);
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
                    format!("Temporal embedding frame {frames_processed}/{total_est}"),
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
            "FFmpeg stego-temporal encode failed: {}",
            w_err.trim()
        )));
    }
    let min_gops_needed = unique_pkts * geom.gops_per_packet;
    if embedded_gops < min_gops_needed {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({} eligible, need {}) \
             for stego-temporal. Try a brighter/textured cover or use stego-sei / stego-audio.",
            embedded_gops * TEMP_GOP,
            min_gops_needed * TEMP_GOP
        )));
    }

    let embedded_frames = embedded_gops * TEMP_GOP;
    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let actual_repeats = (embedded_gops / min_gops_needed).max(1);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Temporal embedding complete."),
    );

    let mut out_cfg = preset_config("stego-temporal").unwrap_or_else(|_| config.clone());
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
        stego_mode: Some("stego-temporal".to_string()),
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

fn collect_temporal_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<(
    Vec<u8>,
    TemporalGeometry,
    BasicProbeInfo,
    usize,
    usize,
    usize,
)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc =
        TemporalStreamAccumulator::new(info.width, info.height, &seed).ok_or_else(|| {
            CoreError::Format(format!(
                "Frame resolution {}x{} unsupported for stego-temporal",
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
    let mut stdout = guard.child.stdout.take().expect("temp dec stdout");
    let mut stderr = guard.child.stderr.take().expect("temp dec stderr");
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
                ProgressEvent::simple("decoding", 50.0, "Decoding temporal GOPs..."),
            );
            last_emit = Instant::now();
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    let (blob, geom, rs_fixed, dupes, corrupt) = acc.finalize_blob().ok_or_else(|| {
        CoreError::Format("No valid stego-temporal payload found in video".to_string())
    })?;
    Ok((blob, geom, info, rs_fixed, dupes, corrupt))
}

pub fn inspect_temporal_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_temporal_blob(video_path, password, keyfile, stream_info, cancel, None)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_temporal(&info, &geom),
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
        stego_mode: Some("stego-temporal".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_temporal_video(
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
    let (blob, geom, info, rs_fixed, dupes, corrupt) = collect_temporal_blob(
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
        ProgressEvent::simple("finalizing", 100.0, "Temporal decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: out_file.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: elapsed,
        filename: safe_name,
        stream: stream_info_temporal(&info, &geom),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some("stego-temporal".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

pub(crate) fn stream_info_temporal(info: &BasicProbeInfo, geom: &TemporalGeometry) -> StreamInfo {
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
    fn test_temporal_zero_diff_in_dark_background() {
        let w = 1920usize;
        let h = 1080usize;
        let geom = TemporalGeometry::new(w as u32, h as u32, TEMP_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_plan(&geom, &seed);
        let payload = b"temporal v2 test!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        let mut base_y = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (220..860).contains(&r) && (640..1280).contains(&c) {
                    base_y[r * w + c] = (72 + ((r * 13 + c * 29) & 0x7F)) as u8;
                } else if r >= 540 {
                    base_y[r * w + c] = 29;
                }
            }
        }

        let mut acc = TemporalStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for g in 0..geom.gops_per_packet {
            let mut f0 = base_y.clone();
            let mut f1 = base_y.clone();
            let mut f2 = base_y.clone();
            let mut f3 = base_y.clone();
            {
                let mut refs: [&mut [u8]; 4] = [&mut f0, &mut f1, &mut f2, &mut f3];
                embed_gop_v2(&mut refs, &pkt, g, &geom, &plan);
            }
            for r in 0..h {
                for c in 0..w {
                    if !((220..860).contains(&r) && (640..1280).contains(&c)) {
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
        assert!(
            acc.is_complete(),
            "temporal v2 failed to decode on 80% dark frame"
        );
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

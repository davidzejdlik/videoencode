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
use crate::rs_codec::{decode_interleaved_rs_erasures, encode_interleaved_rs};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, pack_envelope, sanitize_output_filename,
    unpack_envelope,
};
use crate::tools::{
    bt709_color_args, bt709_decode_color_args, build_hwaccel_decode_args,
    build_video_encode_args_with_policy, configure_hidden, require_tool, EncodeMediaPolicy,
};

pub const JND_WP_MAGIC: &[u8; 4] = b"VSW1";
pub const JND_WP_VERSION: u8 = 1;
pub const JND_WP_PROFILE_ID: u8 = 0x11;
pub const JND_WP_HDR_SIZE: usize = 22;
pub const JND_WP_BLOCK_SIZE: usize = 16;
pub const JND_WP_QIM_DELTA: u32 = 128;
pub const JND_WP_RS_NSYM: usize = 116; // RS(255, 139) -> 117 B net payload
pub const JND_WP_FRAMES_PER_PKT: usize = 60;
const WP_NUM_STRIPES: usize = 255;
const WP_STRIPE_ROWS: usize = 8;
const WP_STRIPE_COLS: usize = 20;
const WP_NUM_VARS: usize = WP_NUM_STRIPES * WP_STRIPE_COLS; // 5,100
const WP_MIN_PIXEL_Y: u8 = 32;
const WP_MIN_PIXEL_Y_DEC: u8 = 30;
const WP_MIN_MEAN_HARD: f64 = 24.0;
const WP_E_COARSE_HI: f64 = 4.0;
const WP_E_COARSE_MID: f64 = 3.4;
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
fn splitmix_f64(seed_key: u64, a: u64) -> f64 {
    let mut z = seed_key.wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
}

#[derive(Debug, Clone, Copy)]
pub struct JndWpGeometry {
    pub width: u32,
    pub height: u32,
    pub cols: usize,
    pub rows: usize,
    pub num_blocks: usize,
    pub frames_per_packet: usize,
    pub rs_data_bytes: usize,
    pub payload_cap: usize,
}

impl JndWpGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let cols = (width as usize) / JND_WP_BLOCK_SIZE;
        let rows = (height as usize) / JND_WP_BLOCK_SIZE;
        let num_blocks = cols * rows;
        if num_blocks < 200 {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} too small for stego-jnd-wp"
            )));
        }
        let rs_data_bytes = 255 - rs_nsym;
        let payload_cap = rs_data_bytes.saturating_sub(JND_WP_HDR_SIZE);
        Ok(Self {
            width,
            height,
            cols,
            rows,
            num_blocks,
            frames_per_packet: JND_WP_FRAMES_PER_PKT,
            rs_data_bytes,
            payload_cap,
        })
    }
}

pub(crate) struct JndWpPlan {
    seed_key: u64,
    block_perm: Vec<usize>,
    frame_offsets: Vec<usize>,
    /// 8 rows x 20 cols bit-packed column-balanced parity matrix H_stripe (u32 bitmasks)
    h_rows: [u32; WP_STRIPE_ROWS],
}

fn build_h_stripe(seed: &[u8; 32]) -> [u32; WP_STRIPE_ROWS] {
    // Each column has weight 3 (balanced across 8 rows -> each row has ~7-8 ones)
    let mut rng = SplitMix64::from_seed(seed, b"jndwp_h", 0);
    let mut h_rows = [0u32; WP_STRIPE_ROWS];
    let mut rows_idx: [usize; WP_STRIPE_ROWS] = [0, 1, 2, 3, 4, 5, 6, 7];
    for c in 0..WP_STRIPE_COLS {
        rng.shuffle(&mut rows_idx);
        for &r in &rows_idx[..3] {
            h_rows[r] |= 1u32 << c;
        }
    }
    h_rows
}

fn build_plan(geom: &JndWpGeometry, seed: &[u8; 32]) -> JndWpPlan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"jndwp_v1_key");
    let d = h.finalize();
    let seed_key = u64::from_le_bytes(d[0..8].try_into().unwrap());
    let mut perm_rng = SplitMix64::from_seed(seed, b"jndwp_v1_perm", 0);
    let mut block_perm: Vec<usize> = (0..geom.num_blocks).collect();
    perm_rng.shuffle(&mut block_perm);
    let mut frame_rng = SplitMix64::from_seed(seed, b"jndwp_v1_frame", 0);
    let frame_offsets: Vec<usize> = (0..geom.frames_per_packet)
        .map(|_| (frame_rng.next_u64() as usize) % WP_NUM_VARS)
        .collect();
    let h_rows = build_h_stripe(seed);
    JndWpPlan {
        seed_key,
        block_perm,
        frame_offsets,
        h_rows,
    }
}

#[inline]
fn quad_walsh_16_sign(r: usize, c: usize) -> i32 {
    if (r < 8) == (c < 8) {
        1
    } else {
        -1
    }
}

#[inline]
fn block_coarse_stats_16(y: &[u8], base: usize, w: usize) -> (u8, f64, f64) {
    let mut mn = 255u8;
    let mut sy = 0u32;
    let mut cells = [0u32; 16];
    let mut ro = base;
    for r in 0..16 {
        let cr = (r / 4) * 4;
        let row = &y[ro..ro + 16];
        for c in 0..16 {
            let px = row[c];
            if px < mn {
                mn = px;
            }
            sy += u32::from(px);
            cells[cr + c / 4] += u32::from(px);
        }
        ro += w;
    }
    let grid: [f64; 16] = std::array::from_fn(|i| f64::from(cells[i]) * (1.0 / 16.0));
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
    (mn, f64::from(sy) * (1.0 / 256.0), grad * (1.0 / 12.0))
}

#[inline]
fn proj_walsh_16(y: &[u8], base: usize, w: usize) -> f64 {
    let mut acc = 0i32;
    let mut ro = base;
    for r in 0..16 {
        let row = &y[ro..ro + 16];
        for (c, &px) in row.iter().enumerate() {
            acc += i32::from(px) * quad_walsh_16_sign(r, c);
        }
        ro += w;
    }
    f64::from(acc) * (1.0 / 16.0)
}

fn apply_balanced_walsh_16(y: &mut [u8], base: usize, w: usize, delta_proj: f64) {
    let pairs_signed = (delta_proj * 8.0).round() as i32;
    if pairs_signed == 0 {
        return;
    }
    let dir = if pairs_signed > 0 { 1i32 } else { -1i32 };
    let total_pairs = pairs_signed.unsigned_abs() as usize;
    let q = (total_pairs / 128) as i32;
    let rem = total_pairs % 128;
    for k in 0..128 {
        let steps = q + if k < rem { 1 } else { 0 };
        if steps == 0 {
            continue;
        }
        let idx = (k * 73) % 128;
        let r0 = idx / 16;
        let c0 = idx % 16;
        let (rp, cp, rn, cn) = if c0 < 8 {
            (r0, c0, r0, c0 + 8)
        } else {
            (r0 + 8, c0, r0 + 8, c0 - 8)
        };
        let p_off = base + rp * w + cp;
        let n_off = base + rn * w + cn;
        let dp = dir * steps;
        y[p_off] = (i32::from(y[p_off]) + dp).clamp(TV_MIN, TV_MAX) as u8;
        y[n_off] = (i32::from(y[n_off]) - dp).clamp(TV_MIN, TV_MAX) as u8;
    }
}

#[inline]
fn quantize_dithered(x: f64, dither: f64, delta: f64, bit: u8) -> f64 {
    let shift = dither + if bit != 0 { delta * 0.5 } else { 0.0 };
    ((x - shift) / delta).round() * delta + shift
}

#[inline]
fn decode_qim_bit(x: f64, dither: f64, delta: f64) -> u8 {
    let d0 = (x - quantize_dithered(x, dither, delta, 0)).abs();
    let d1 = (x - quantize_dithered(x, dither, delta, 1)).abs();
    if d1 < d0 {
        1
    } else {
        0
    }
}

/// Exact GF(2) Gaussian elimination on an 8x20 stripe: solve `H_dry * dx = target_syn`
/// returning bitmask of dry variable indices `0..20` to flip (None if rank-deficient).
fn solve_stripe_gf2(h_rows: &[u32; WP_STRIPE_ROWS], dry_mask: u32, target_syn: u8) -> Option<u32> {
    let mut rows = [0u32; WP_STRIPE_ROWS];
    let mut rhs = [0u8; WP_STRIPE_ROWS];
    for r in 0..WP_STRIPE_ROWS {
        rows[r] = h_rows[r] & dry_mask;
        rhs[r] = (target_syn >> (7 - r)) & 1;
    }

    let mut pivot_col = [None; WP_STRIPE_ROWS];
    let mut cur_r = 0usize;
    for c in 0..WP_STRIPE_COLS {
        if (dry_mask & (1u32 << c)) == 0 {
            continue;
        }
        let bit = 1u32 << c;
        let mut found = None;
        for (r, &rv) in rows.iter().enumerate().skip(cur_r) {
            if (rv & bit) != 0 {
                found = Some(r);
                break;
            }
        }
        let Some(p_row) = found else { continue };
        rows.swap(cur_r, p_row);
        rhs.swap(cur_r, p_row);
        pivot_col[cur_r] = Some(c);
        let prow_val = rows[cur_r];
        let prhs_val = rhs[cur_r];
        for r in 0..WP_STRIPE_ROWS {
            if r != cur_r && (rows[r] & bit) != 0 {
                rows[r] ^= prow_val;
                rhs[r] ^= prhs_val;
            }
        }
        cur_r += 1;
        if cur_r == WP_STRIPE_ROWS {
            break;
        }
    }

    for &val in rhs.iter().take(WP_STRIPE_ROWS).skip(cur_r) {
        if val != 0 {
            return None;
        }
    }
    let mut flips = 0u32;
    for r in 0..cur_r {
        if rhs[r] != 0 {
            if let Some(c) = pivot_col[r] {
                flips |= 1u32 << c;
            }
        }
    }
    Some(flips)
}

#[inline]
fn count_eligible_16(y: &[u8], geom: &JndWpGeometry, min_y: u8, e_thr: f64) -> usize {
    let w = geom.width as usize;
    let mut cnt = 0usize;
    for br in 0..geom.rows {
        let rb = br * 16 * w;
        for bc in 0..geom.cols {
            let (mn, me, ec) = block_coarse_stats_16(y, rb + bc * 16, w);
            if mn >= min_y && me > WP_MIN_MEAN_HARD && ec >= e_thr {
                cnt += 1;
            }
        }
    }
    cnt
}

#[inline]
fn min_dry(geom: &JndWpGeometry) -> usize {
    (geom.num_blocks / 400).max(8)
}

pub(crate) fn embed_packet_window_jnd_wp(
    frames_y: &mut [Vec<u8>],
    packet_bytes: &[u8],
    geom: &JndWpGeometry,
    plan: &JndWpPlan,
    delta: f64,
) {
    let w = geom.width as usize;
    let cols = geom.cols;
    let key = plan.seed_key;

    let mut sum_proj = vec![0.0f64; WP_NUM_VARS];
    let mut counts = vec![0usize; WP_NUM_VARS];
    let mut slots: Vec<(usize, usize, usize)> = Vec::new();

    for (fi, y) in frames_y.iter().enumerate() {
        let f_off = plan.frame_offsets[fi];
        for (blk_idx, &perm_slot) in plan.block_perm.iter().enumerate() {
            let base = (blk_idx / cols) * 16 * w + (blk_idx % cols) * 16;
            let (mn, me, ec) = block_coarse_stats_16(y, base, w);
            if mn < WP_MIN_PIXEL_Y || me <= WP_MIN_MEAN_HARD || ec < WP_E_COARSE_HI {
                continue;
            }
            let var_i = (perm_slot + f_off) % WP_NUM_VARS;
            sum_proj[var_i] += proj_walsh_16(y, base, w);
            counts[var_i] += 1;
            slots.push((fi, blk_idx, var_i));
        }
    }

    // Current quantized host bits & projections for all 5,100 variables
    let mut host_bits = vec![0u8; WP_NUM_VARS];
    let mut mean_proj = vec![0.0f64; WP_NUM_VARS];
    for v in 0..WP_NUM_VARS {
        if counts[v] > 0 {
            let xb = sum_proj[v] / (counts[v] as f64);
            mean_proj[v] = xb;
            let dither = splitmix_f64(key, v as u64) * delta;
            host_bits[v] = decode_qim_bit(xb, dither, delta);
        }
    }

    // Solve each of the 255 RS-byte-aligned 8x20 stripes via exact GF(2) elimination
    let mut target_bits = host_bits.clone();
    let mut modified_var = vec![false; WP_NUM_VARS];
    for (s, &pkt_byte) in packet_bytes.iter().enumerate().take(WP_NUM_STRIPES) {
        let base_v = s * WP_STRIPE_COLS;
        let mut dry_mask = 0u32;
        let mut v_host = 0u32;
        for c in 0..WP_STRIPE_COLS {
            let v = base_v + c;
            if counts[v] > 0 {
                dry_mask |= 1u32 << c;
                if host_bits[v] != 0 {
                    v_host |= 1u32 << c;
                }
            }
        }
        let mut cur_syn = 0u8;
        for (r, &h_row) in plan.h_rows.iter().enumerate().take(WP_STRIPE_ROWS) {
            let parity = (h_row & v_host).count_ones() & 1;
            cur_syn |= (parity as u8) << (7 - r);
        }
        let diff_syn = cur_syn ^ pkt_byte;
        if let Some(flips) = solve_stripe_gf2(&plan.h_rows, dry_mask, diff_syn) {
            for c in 0..WP_STRIPE_COLS {
                let v = base_v + c;
                if counts[v] > 0 {
                    modified_var[v] = true;
                    if (flips & (1u32 << c)) != 0 {
                        target_bits[v] ^= 1;
                    }
                }
            }
        }
    }

    let mut deltas = vec![0.0f64; WP_NUM_VARS];
    for v in 0..WP_NUM_VARS {
        if counts[v] > 0 && modified_var[v] {
            let dither = splitmix_f64(key, v as u64) * delta;
            deltas[v] =
                quantize_dithered(mean_proj[v], dither, delta, target_bits[v]) - mean_proj[v];
        }
    }

    for (fi, blk_idx, var_i) in slots {
        let d = deltas[var_i];
        if d.abs() < 1e-9 {
            continue;
        }
        let base = (blk_idx / cols) * 16 * w + (blk_idx % cols) * 16;
        apply_balanced_walsh_16(&mut frames_y[fi], base, w, d);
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
    geom: &JndWpGeometry,
) -> Result<Vec<u8>> {
    let mut h = Crc32::new();
    h.update(payload);
    let crc = h.finalize();
    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(JND_WP_MAGIC);
    rs_data[4] = JND_WP_VERSION;
    rs_data[5] = JND_WP_PROFILE_ID;
    rs_data[6] = JND_WP_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);
    encode_interleaved_rs(&rs_data, 1, JND_WP_RS_NSYM)
}

fn try_decode_packet(
    proj_sums: &[f64; WP_NUM_VARS],
    proj_counts: &[u32; WP_NUM_VARS],
    plan: &JndWpPlan,
    delta: f64,
    geom: &JndWpGeometry,
) -> Option<DecodedPacket> {
    let mut raw = [0u8; WP_NUM_STRIPES];
    let mut erasures = [false; WP_NUM_STRIPES];
    for s in 0..WP_NUM_STRIPES {
        let base_v = s * WP_STRIPE_COLS;
        let mut v_hat = 0u32;
        let mut dry_mask = 0u32;
        for c in 0..WP_STRIPE_COLS {
            let v = base_v + c;
            if proj_counts[v] > 0 {
                dry_mask |= 1u32 << c;
                let xb = proj_sums[v] / f64::from(proj_counts[v]);
                let dither = splitmix_f64(plan.seed_key, v as u64) * delta;
                if decode_qim_bit(xb, dither, delta) != 0 {
                    v_hat |= 1u32 << c;
                }
            }
        }
        let mut syn = 0u8;
        let mut erased = false;
        for (r, &h_row) in plan.h_rows.iter().enumerate().take(WP_STRIPE_ROWS) {
            if (h_row & dry_mask) == 0 {
                erased = true;
            }
            let parity = (h_row & v_hat).count_ones() & 1;
            syn |= (parity as u8) << (7 - r);
        }
        raw[s] = syn;
        erasures[s] = erased;
    }

    let (rs_data, fixed) =
        decode_interleaved_rs_erasures(&raw, &erasures, 1, JND_WP_RS_NSYM).ok()?;
    if rs_data.len() < JND_WP_HDR_SIZE || &rs_data[0..4] != JND_WP_MAGIC {
        return None;
    }
    if rs_data[4] != JND_WP_VERSION
        || rs_data[5] != JND_WP_PROFILE_ID
        || rs_data[6] as usize != JND_WP_RS_NSYM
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
}

pub(crate) struct JndWpStreamAccumulator {
    geom: JndWpGeometry,
    plan: JndWpPlan,
    delta: f64,
    min_dry: usize,
    frame_in_pkt: usize,
    proj_sums: Box<[f64; WP_NUM_VARS]>,
    proj_counts: Box<[u32; WP_NUM_VARS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

impl JndWpStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = JndWpGeometry::new(width, height, JND_WP_RS_NSYM).ok()?;
        let plan = build_plan(&geom, seed);
        let min_dry = min_dry(&geom);
        Some(Self {
            geom,
            plan,
            delta: f64::from(JND_WP_QIM_DELTA),
            min_dry,
            frame_in_pkt: 0,
            proj_sums: Box::new([0.0f64; WP_NUM_VARS]),
            proj_counts: Box::new([0u32; WP_NUM_VARS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
        })
    }

    pub(crate) fn push_y(&mut self, y: &[u8]) {
        if count_eligible_16(y, &self.geom, WP_MIN_PIXEL_Y_DEC, WP_E_COARSE_MID) < self.min_dry {
            return;
        }
        let fi = self.frame_in_pkt;
        let f_off = self.plan.frame_offsets[fi];
        let w = self.geom.width as usize;
        let cols = self.geom.cols;
        for (blk_idx, &perm_slot) in self.plan.block_perm.iter().enumerate() {
            let base = (blk_idx / cols) * 16 * w + (blk_idx % cols) * 16;
            let (mn, me, ec) = block_coarse_stats_16(y, base, w);
            if mn < WP_MIN_PIXEL_Y_DEC || me < 30.0 || ec < WP_E_COARSE_MID {
                continue;
            }
            let var_i = (perm_slot + f_off) % WP_NUM_VARS;
            self.proj_sums[var_i] += proj_walsh_16(y, base, w);
            self.proj_counts[var_i] += 1;
        }
        self.frame_in_pkt += 1;
        if self.frame_in_pkt >= self.geom.frames_per_packet {
            match try_decode_packet(
                &self.proj_sums,
                &self.proj_counts,
                &self.plan,
                self.delta,
                &self.geom,
            ) {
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
            self.proj_sums.fill(0.0);
            self.proj_counts.fill(0);
            self.frame_in_pkt = 0;
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.expected_total
            .is_some_and(|t| self.found.len() == t as usize)
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, JndWpGeometry, usize, usize, usize)> {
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
pub fn encode_jnd_wp_file(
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
    let geom = JndWpGeometry::new(width, height, JND_WP_RS_NSYM)?;
    let repeats = repeats.max(1);
    let resolved_crf = crf.unwrap_or(config.crf);
    let delta = f64::from(JND_WP_QIM_DELTA);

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
    let min_frames_needed = unique_pkts * geom.frames_per_packet;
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
    let target_pkts = unique_pkts * repeats;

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

    let vcodec_args = build_video_encode_args_with_policy(
        &ffmpeg,
        &config.vcodec,
        resolved_crf,
        EncodeMediaPolicy::default(),
    );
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
    let mut embedded_pkts = 0usize;
    let mut win_frames: Vec<(bool, Vec<u8>)> = Vec::new();
    let mut win_dry_y: Vec<Vec<u8>> = Vec::with_capacity(geom.frames_per_packet);
    let mut win_dry_pos: Vec<usize> = Vec::with_capacity(geom.frames_per_packet);
    let mut last_emit = Instant::now();

    loop {
        check_cancel(cancel)?;
        let mut buf = vec![0u8; frame_size];
        if read_exact_or_eof(&mut r_stdout, &mut buf)? < frame_size {
            break;
        }
        let eligible = embedded_pkts < target_pkts
            && count_eligible_16(&buf[..y_size], &geom, WP_MIN_PIXEL_Y, WP_E_COARSE_HI) >= min_d;
        if !eligible && win_frames.is_empty() {
            w_stdin.write_all(&buf)?;
        } else {
            if eligible {
                win_dry_pos.push(win_frames.len());
                win_dry_y.push(buf[..y_size].to_vec());
            }
            win_frames.push((eligible, buf));
            if win_dry_y.len() == geom.frames_per_packet {
                let pkt_i = embedded_pkts % unique_pkts;
                embed_packet_window_jnd_wp(&mut win_dry_y, &packets[pkt_i], &geom, &plan, delta);
                for (pos, y_new) in win_dry_pos.drain(..).zip(win_dry_y.drain(..)) {
                    win_frames[pos].1[..y_size].copy_from_slice(&y_new);
                }
                for (_, fr) in win_frames.drain(..) {
                    w_stdin.write_all(&fr)?;
                }
                embedded_pkts += 1;
            }
        }
        frames_processed += 1;
        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
            emit_progress(
                progress_cb,
                ProgressEvent::simple(
                    "embedding",
                    round1(50.0),
                    format!("JND-WP frame {frames_processed}"),
                ),
            );
            last_emit = Instant::now();
        }
    }
    for (_, fr) in win_frames.drain(..) {
        w_stdin.write_all(&fr)?;
    }

    drop(w_stdin);
    let r_status = r_guard.wait()?;
    let w_status = w_guard.wait()?;
    let _ = r_err_t.join();
    let _ = w_err_t.join();
    if !r_status.success() || !w_status.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg failed during stego-jnd-wp encode".to_string(),
        ));
    }
    if embedded_pkts < unique_pkts {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({} eligible, need {min_frames_needed}) for stego-jnd-wp.",
            embedded_pkts * geom.frames_per_packet
        )));
    }

    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let mut out_cfg = preset_config("stego-jnd-wp").unwrap_or_else(|_| config.clone());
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
        stego_mode: Some("stego-jnd-wp".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_pkts),
        embedded_frames: Some(embedded_pkts * geom.frames_per_packet),
        repeats: Some((embedded_pkts / unique_pkts).max(1)),
        crf: Some(resolved_crf),
    })
}

fn collect_jnd_wp_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(Vec<u8>, JndWpGeometry, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc = JndWpStreamAccumulator::new(info.width, info.height, &seed)
        .ok_or_else(|| CoreError::Format("Resolution unsupported for stego-jnd-wp".to_string()))?;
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
        CoreError::Format("No valid stego-jnd-wp payload found in video".to_string())
    })?;
    Ok((blob, geom, info, fx, dp, cp))
}

pub fn inspect_jnd_wp_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_jnd_wp_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_jnd_wp(&info, &geom),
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
        stego_mode: Some("stego-jnd-wp".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_jnd_wp_video(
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
        collect_jnd_wp_blob(video_path, password, keyfile, stream_info, cancel)?;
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
        ProgressEvent::simple("finalizing", 100.0, "JND-WP decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        filename: safe_name,
        stream: stream_info_jnd_wp(&info, &geom),
        rs_corrected_bytes: Some(fx),
        duplicate_frames_skipped: Some(dp),
        corrupt_frames_skipped: Some(cp),
        stego_mode: Some("stego-jnd-wp".to_string()),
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

pub(crate) fn stream_info_jnd_wp(info: &BasicProbeInfo, geom: &JndWpGeometry) -> StreamInfo {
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
    fn test_jnd_wp_dark_bg_zero_diff_and_roundtrip() {
        let (w, h) = (1920usize, 1080usize);
        let geom = JndWpGeometry::new(w as u32, h as u32, JND_WP_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_plan(&geom, &seed);
        let payload = b"jnd-wp wet paper!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        let mut base_y = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (224..864).contains(&r) && (640..1280).contains(&c) {
                    base_y[r * w + c] = (70 + ((r * 19 + c * 37) & 0x7F)) as u8;
                } else if r >= 544 {
                    base_y[r * w + c] = 29;
                }
            }
        }
        let mut frames: Vec<Vec<u8>> = (0..geom.frames_per_packet)
            .map(|_| base_y.clone())
            .collect();
        embed_packet_window_jnd_wp(&mut frames, &pkt, &geom, &plan, f64::from(JND_WP_QIM_DELTA));

        let mut acc = JndWpStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for f in &frames {
            for r in 0..h {
                for c in 0..w {
                    if !((224..864).contains(&r) && (640..1280).contains(&c)) {
                        assert_eq!(f[r * w + c], base_y[r * w + c]);
                    }
                }
            }
            acc.push_y(f);
        }
        assert!(acc.is_complete(), "jnd-wp roundtrip failed");
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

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

pub const DWT_SVD_MAGIC: &[u8; 4] = b"VSDW";
pub const DWT_SVD_VERSION: u8 = 1;
pub const DWT_SVD_PROFILE_ID: u8 = 0x12;
pub const DWT_SVD_HDR_SIZE: usize = 22;
pub const DWT_SVD_QIM_DELTA: u32 = 64;
pub const DWT_SVD_RS_NSYM: usize = 116; // RS(255, 139) -> 117 B net payload
const DWT_CODEWORD_BITS: usize = 255 * 8;
const DWT_Y_MIN_GUARD: u8 = 32;
const DWT_Y_MIN_DEC: u8 = 30;
const DWT_Y_MEAN_GUARD: f64 = 36.0;
const DWT_Y_MEAN_DEC: f64 = 32.0;
const DWT_E_COARSE_HI: f64 = 4.0;
const DWT_E_COARSE_MID: f64 = 3.4;
const UV_MIN: f64 = 16.0;
const UV_MAX: f64 = 240.0;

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
pub fn dwt_svd_frames_per_packet(width: u32, height: u32) -> usize {
    let cw = (width as usize) / 2;
    let ch = (height as usize) / 2;
    let pairs = (cw / 16) * (ch / 8) * 2;
    if pairs >= 6_000 {
        48
    } else {
        60
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DwtSvdGeometry {
    pub width: u32,
    pub height: u32,
    pub chroma_w: usize,
    pub chroma_h: usize,
    pub pair_cols: usize, // each pair is 16x8 chroma (two adjacent 8x8 blocks)
    pub pair_rows: usize,
    pub pairs_per_plane: usize,
    pub num_pairs: usize, // Cb + Cr
    pub frames_per_packet: usize,
    pub rs_data_bytes: usize,
    pub payload_cap: usize,
}

impl DwtSvdGeometry {
    pub fn new(width: u32, height: u32, rs_nsym: usize) -> Result<Self> {
        let chroma_w = (width as usize) / 2;
        let chroma_h = (height as usize) / 2;
        let pair_cols = chroma_w / 16;
        let pair_rows = chroma_h / 8;
        let pairs_per_plane = pair_cols * pair_rows;
        let num_pairs = pairs_per_plane * 2;
        if num_pairs < 200 {
            return Err(CoreError::InvalidInput(format!(
                "Frame resolution {width}x{height} too small for stego-dwt-svd"
            )));
        }
        let frames_per_packet = dwt_svd_frames_per_packet(width, height);
        let rs_data_bytes = 255 - rs_nsym;
        let payload_cap = rs_data_bytes.saturating_sub(DWT_SVD_HDR_SIZE);
        Ok(Self {
            width,
            height,
            chroma_w,
            chroma_h,
            pair_cols,
            pair_rows,
            pairs_per_plane,
            num_pairs,
            frames_per_packet,
            rs_data_bytes,
            payload_cap,
        })
    }
}

struct DwtSvdPlan {
    seed_key: u64,
    pair_perm: Vec<usize>,
    frame_offsets: Vec<usize>,
}

fn build_plan(geom: &DwtSvdGeometry, seed: &[u8; 32]) -> DwtSvdPlan {
    let mut h = Sha256::new();
    h.update(seed);
    h.update(b"dwtsvd_v1_key");
    let d = h.finalize();
    let seed_key = u64::from_le_bytes(d[0..8].try_into().unwrap());
    let mut perm_rng = SplitMix64::from_seed(seed, b"dwtsvd_v1_perm", 0);
    let mut pair_perm: Vec<usize> = (0..geom.num_pairs).collect();
    perm_rng.shuffle(&mut pair_perm);
    let mut frame_rng = SplitMix64::from_seed(seed, b"dwtsvd_v1_frame", 0);
    let frame_offsets: Vec<usize> = (0..geom.frames_per_packet)
        .map(|_| (frame_rng.next_u64() as usize) % DWT_CODEWORD_BITS)
        .collect();
    DwtSvdPlan {
        seed_key,
        pair_perm,
        frame_offsets,
    }
}

// Block-local 8x8 orthonormal 2D Haar DWT -> returns 4x4 LL1 sub-block
#[inline]
fn haar_ll1_8x8(plane: &[u8], base: usize, cw: usize) -> [f64; 16] {
    let mut ll = [0.0f64; 16];
    for r in 0..4 {
        let r0 = base + (r * 2) * cw;
        let r1 = r0 + cw;
        for c in 0..4 {
            let cc = c * 2;
            let s = f64::from(plane[r0 + cc])
                + f64::from(plane[r0 + cc + 1])
                + f64::from(plane[r1 + cc])
                + f64::from(plane[r1 + cc + 1]);
            ll[r * 4 + c] = 0.5 * s;
        }
    }
    ll
}

// Apply delta LL1 directly back onto the 8x8 chroma block via inverse orthonormal Haar (0.5 per pixel)
#[inline]
fn apply_haar_ll1_delta(plane: &mut [u8], base: usize, cw: usize, delta_ll: &[f64; 16]) {
    for r in 0..4 {
        let r0 = base + (r * 2) * cw;
        let r1 = r0 + cw;
        for c in 0..4 {
            let cc = c * 2;
            let d = 0.5 * delta_ll[r * 4 + c];
            plane[r0 + cc] = (f64::from(plane[r0 + cc]) + d)
                .round()
                .clamp(UV_MIN, UV_MAX) as u8;
            plane[r0 + cc + 1] = (f64::from(plane[r0 + cc + 1]) + d)
                .round()
                .clamp(UV_MIN, UV_MAX) as u8;
            plane[r1 + cc] = (f64::from(plane[r1 + cc]) + d)
                .round()
                .clamp(UV_MIN, UV_MAX) as u8;
            plane[r1 + cc + 1] = (f64::from(plane[r1 + cc + 1]) + d)
                .round()
                .clamp(UV_MIN, UV_MAX) as u8;
        }
    }
}

/// 4x4 cyclic Jacobi SVD returning largest singular value and unit left/right singular vectors (sigma_1, u_1, v_1).
fn jacobi_top_svd_4x4(a: &[f64; 16]) -> (f64, [f64; 4], [f64; 4]) {
    // Form symmetric M = A^T A (4x4)
    let mut m = [[0.0f64; 4]; 4];
    for i in 0..4 {
        for j in i..4 {
            let mut s = 0.0f64;
            for k in 0..4 {
                s += a[k * 4 + i] * a[k * 4 + j];
            }
            m[i][j] = s;
            m[j][i] = s;
        }
    }
    let mut v = [[0.0f64; 4]; 4];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..8 {
        for p in 0..4 {
            for q in (p + 1)..4 {
                let apq = m[p][q];
                if apq.abs() < 1e-12 {
                    continue;
                }
                let app = m[p][p];
                let aqq = m[q][q];
                let tau = (aqq - app) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;
                m[p][p] = app - t * apq;
                m[q][q] = aqq + t * apq;
                m[p][q] = 0.0;
                m[q][p] = 0.0;
                for r in 0..4 {
                    if r != p && r != q {
                        let mrp = m[r][p];
                        let mrq = m[r][q];
                        m[r][p] = c * mrp - s * mrq;
                        m[p][r] = m[r][p];
                        m[r][q] = s * mrp + c * mrq;
                        m[q][r] = m[r][q];
                    }
                    let vrp = v[r][p];
                    let vrq = v[r][q];
                    v[r][p] = c * vrp - s * vrq;
                    v[r][q] = s * vrp + c * vrq;
                }
            }
        }
    }
    let mut best = 0usize;
    for i in 1..4 {
        if m[i][i] > m[best][best] {
            best = i;
        }
    }
    let sigma = m[best][best].max(0.0).sqrt();
    let mut v1 = [v[0][best], v[1][best], v[2][best], v[3][best]];
    let vn = v1.iter().map(|x| x * x).sum::<f64>().sqrt().max(1e-12);
    for x in &mut v1 {
        *x /= vn;
    }
    let mut u1 = [0.0f64; 4];
    if sigma > 1e-9 {
        for i in 0..4 {
            let mut s = 0.0f64;
            for j in 0..4 {
                s += a[i * 4 + j] * v1[j];
            }
            u1[i] = s / sigma;
        }
    } else {
        u1[0] = 1.0;
    }
    (sigma, u1, v1)
}

#[inline]
fn colocated_luma_stats_32x16(y: &[u8], pr: usize, pc: usize, yw: usize) -> (u8, f64, f64) {
    let base = pr * 16 * yw + pc * 32;
    let mut mn = 255u8;
    let mut sy = 0u32;
    let mut min_ec = f64::MAX;
    // Check both 16x16 luma halves covering the paired 8x8 chroma blocks
    for half in 0..2 {
        let hbase = base + half * 16;
        let mut cells = [0u32; 16];
        let mut ro = hbase;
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
            ro += yw;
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
        min_ec = min_ec.min(grad * (1.0 / 12.0));
    }
    (mn, f64::from(sy) * (1.0 / 512.0), min_ec)
}

#[inline]
fn uv_pair_margin_ok(plane: &[u8], base_a: usize, cw: usize, lo: u8, hi: u8) -> bool {
    let mut ro = base_a;
    for _ in 0..8 {
        for &px in &plane[ro..ro + 16] {
            if px < lo || px > hi {
                return false;
            }
        }
        ro += cw;
    }
    true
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
fn count_eligible(
    y: &[u8],
    geom: &DwtSvdGeometry,
    ym_min: u8,
    ymean_min: f64,
    e_thr: f64,
) -> usize {
    let yw = geom.width as usize;
    let mut cnt = 0usize;
    for pr in 0..geom.pair_rows {
        for pc in 0..geom.pair_cols {
            let (mn, me, ec) = colocated_luma_stats_32x16(y, pr, pc, yw);
            if mn >= ym_min && me >= ymean_min && ec >= e_thr {
                cnt += 1;
            }
        }
    }
    cnt * 2
}

#[inline]
fn min_dry(geom: &DwtSvdGeometry) -> usize {
    (geom.num_pairs / 400).max(8)
}

#[allow(clippy::too_many_arguments)]
fn embed_frame_dwt_svd(
    y: &[u8],
    cb: &mut [u8],
    cr: &mut [u8],
    packet_bytes: &[u8],
    frame_idx: usize,
    geom: &DwtSvdGeometry,
    plan: &DwtSvdPlan,
    delta: f64,
) {
    let yw = geom.width as usize;
    let cw = geom.chroma_w;
    let f_off = plan.frame_offsets[frame_idx];
    let key = plan.seed_key;

    for (pair_idx, &perm_slot) in plan.pair_perm.iter().enumerate() {
        let is_cr = pair_idx >= geom.pairs_per_plane;
        let local = if is_cr {
            pair_idx - geom.pairs_per_plane
        } else {
            pair_idx
        };
        let pr = local / geom.pair_cols;
        let pc = local % geom.pair_cols;
        let (mn, me, ec) = colocated_luma_stats_32x16(y, pr, pc, yw);
        if mn < DWT_Y_MIN_GUARD || me < DWT_Y_MEAN_GUARD || ec < DWT_E_COARSE_HI {
            continue;
        }
        let base_a = pr * 8 * cw + pc * 16;
        let base_b = base_a + 8;
        let plane = if is_cr { &mut *cr } else { &mut *cb };
        if !uv_pair_margin_ok(plane, base_a, cw, 22, 234) {
            continue;
        }

        let ll_a = haar_ll1_8x8(plane, base_a, cw);
        let ll_b = haar_ll1_8x8(plane, base_b, cw);
        let (s_a, u_a, v_a) = jacobi_top_svd_4x4(&ll_a);
        let (s_b, u_b, v_b) = jacobi_top_svd_4x4(&ll_b);
        let diff_s = s_a - s_b;

        let bit_i = (perm_slot + f_off) % DWT_CODEWORD_BITS;
        let bit = (packet_bytes[bit_i >> 3] >> (7 - (bit_i & 7))) & 1;
        let dither = splitmix_f64(key, frame_idx as u64, pair_idx as u64) * delta;
        let tgt = quantize_dithered(diff_s, dither, delta, bit);
        let d_half = 0.5 * (tgt - diff_s);

        let mut d_ll_a = [0.0f64; 16];
        let mut d_ll_b = [0.0f64; 16];
        for i in 0..4 {
            for j in 0..4 {
                d_ll_a[i * 4 + j] = d_half * u_a[i] * v_a[j];
                d_ll_b[i * 4 + j] = -d_half * u_b[i] * v_b[j];
            }
        }
        apply_haar_ll1_delta(plane, base_a, cw, &d_ll_a);
        apply_haar_ll1_delta(plane, base_b, cw, &d_ll_b);
    }
}

#[allow(clippy::too_many_arguments)]
fn score_frame_dwt_svd(
    y: &[u8],
    cb: &[u8],
    cr: &[u8],
    frame_idx: usize,
    geom: &DwtSvdGeometry,
    plan: &DwtSvdPlan,
    delta: f64,
    bit_scores: &mut [f64; DWT_CODEWORD_BITS],
    bit_weights: &mut [f64; DWT_CODEWORD_BITS],
) {
    let yw = geom.width as usize;
    let cw = geom.chroma_w;
    let f_off = plan.frame_offsets[frame_idx];
    let key = plan.seed_key;

    for (pair_idx, &perm_slot) in plan.pair_perm.iter().enumerate() {
        let is_cr = pair_idx >= geom.pairs_per_plane;
        let local = if is_cr {
            pair_idx - geom.pairs_per_plane
        } else {
            pair_idx
        };
        let pr = local / geom.pair_cols;
        let pc = local % geom.pair_cols;
        let (mn, me, ec) = colocated_luma_stats_32x16(y, pr, pc, yw);
        if mn < DWT_Y_MIN_DEC || me < DWT_Y_MEAN_DEC || ec < DWT_E_COARSE_MID {
            continue;
        }
        let base_a = pr * 8 * cw + pc * 16;
        let base_b = base_a + 8;
        let plane = if is_cr { cr } else { cb };
        if !uv_pair_margin_ok(plane, base_a, cw, 18, 238) {
            continue;
        }
        let ll_a = haar_ll1_8x8(plane, base_a, cw);
        let ll_b = haar_ll1_8x8(plane, base_b, cw);
        let (s_a, _, _) = jacobi_top_svd_4x4(&ll_a);
        let (s_b, _, _) = jacobi_top_svd_4x4(&ll_b);
        let dither = splitmix_f64(key, frame_idx as u64, pair_idx as u64) * delta;
        let bit_i = (perm_slot + f_off) % DWT_CODEWORD_BITS;
        bit_scores[bit_i] += qim_soft_score(s_a - s_b, dither, delta);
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
    geom: &DwtSvdGeometry,
) -> Result<Vec<u8>> {
    let mut h = Crc32::new();
    h.update(payload);
    let crc = h.finalize();
    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(DWT_SVD_MAGIC);
    rs_data[4] = DWT_SVD_VERSION;
    rs_data[5] = DWT_SVD_PROFILE_ID;
    rs_data[6] = DWT_SVD_RS_NSYM as u8;
    rs_data[7] = 0;
    rs_data[8..12].copy_from_slice(&pkt_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_pkts.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc.to_le_bytes());
    rs_data[22..22 + payload.len()].copy_from_slice(payload);
    encode_interleaved_rs(&rs_data, 1, DWT_SVD_RS_NSYM)
}

fn try_decode_packet_soft(
    bit_scores: &[f64; DWT_CODEWORD_BITS],
    bit_weights: &[f64; DWT_CODEWORD_BITS],
    geom: &DwtSvdGeometry,
) -> Option<DecodedPacket> {
    decode_soft_erasure_rs(
        bit_scores,
        bit_weights,
        DWT_SVD_RS_NSYM,
        |rs_data, fixed| {
            if rs_data.len() < DWT_SVD_HDR_SIZE || &rs_data[0..4] != DWT_SVD_MAGIC {
                return None;
            }
            if rs_data[4] != DWT_SVD_VERSION
                || rs_data[5] != DWT_SVD_PROFILE_ID
                || rs_data[6] as usize != DWT_SVD_RS_NSYM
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
        },
    )
}

pub(crate) struct DwtSvdStreamAccumulator {
    geom: DwtSvdGeometry,
    plan: DwtSvdPlan,
    delta: f64,
    min_dry: usize,
    frame_in_pkt: usize,
    bit_scores: Box<[f64; DWT_CODEWORD_BITS]>,
    bit_weights: Box<[f64; DWT_CODEWORD_BITS]>,
    found: HashMap<u32, DecodedPacket>,
    expected_total: Option<u32>,
    rs_fixed: usize,
    dupes: usize,
    corrupt: usize,
}

impl DwtSvdStreamAccumulator {
    pub(crate) fn new(width: u32, height: u32, seed: &[u8; 32]) -> Option<Self> {
        let geom = DwtSvdGeometry::new(width, height, DWT_SVD_RS_NSYM).ok()?;
        let plan = build_plan(&geom, seed);
        let min_dry = min_dry(&geom);
        Some(Self {
            geom,
            plan,
            delta: f64::from(DWT_SVD_QIM_DELTA),
            min_dry,
            frame_in_pkt: 0,
            bit_scores: Box::new([0.0f64; DWT_CODEWORD_BITS]),
            bit_weights: Box::new([0.0f64; DWT_CODEWORD_BITS]),
            found: HashMap::new(),
            expected_total: None,
            rs_fixed: 0,
            dupes: 0,
            corrupt: 0,
        })
    }

    pub(crate) fn push_yuv(&mut self, y: &[u8], cb: &[u8], cr: &[u8]) {
        if count_eligible(
            y,
            &self.geom,
            DWT_Y_MIN_DEC,
            DWT_Y_MEAN_DEC,
            DWT_E_COARSE_MID,
        ) < self.min_dry
        {
            return;
        }
        score_frame_dwt_svd(
            y,
            cb,
            cr,
            self.frame_in_pkt,
            &self.geom,
            &self.plan,
            self.delta,
            &mut self.bit_scores,
            &mut self.bit_weights,
        );
        self.frame_in_pkt += 1;
        if self.frame_in_pkt >= self.geom.frames_per_packet {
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
            self.frame_in_pkt = 0;
        }
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.expected_total
            .is_some_and(|t| self.found.len() == t as usize)
    }

    pub(crate) fn finalize_blob(&self) -> Option<(Vec<u8>, DwtSvdGeometry, usize, usize, usize)> {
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
pub fn encode_dwt_svd_file(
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
    let geom = DwtSvdGeometry::new(width, height, DWT_SVD_RS_NSYM)?;
    let repeats = repeats.max(1);
    let resolved_crf = crf.unwrap_or(config.crf);
    let delta = f64::from(DWT_SVD_QIM_DELTA);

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
    let uv_plane_size = geom.chroma_w * geom.chroma_h;
    let frame_size = y_size + uv_plane_size * 2;
    let min_d = min_dry(&geom);
    let target_frames = min_frames_needed * repeats;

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
    let mut embedded_frames = 0usize;
    let mut buf = vec![0u8; frame_size];
    let mut last_emit = Instant::now();

    loop {
        check_cancel(cancel)?;
        if read_exact_or_eof(&mut r_stdout, &mut buf)? < frame_size {
            break;
        }
        if embedded_frames < target_frames
            && count_eligible(
                &buf[..y_size],
                &geom,
                DWT_Y_MIN_GUARD,
                DWT_Y_MEAN_GUARD,
                DWT_E_COARSE_HI,
            ) >= min_d
        {
            let pkt_i = (embedded_frames / geom.frames_per_packet) % unique_pkts;
            let f_in = embedded_frames % geom.frames_per_packet;
            let (y_s, uv_s) = buf.split_at_mut(y_size);
            let (cb_s, cr_s) = uv_s.split_at_mut(uv_plane_size);
            embed_frame_dwt_svd(y_s, cb_s, cr_s, &packets[pkt_i], f_in, &geom, &plan, delta);
            embedded_frames += 1;
        }
        w_stdin.write_all(&buf)?;
        frames_processed += 1;
        if progress_cb.is_some() && last_emit.elapsed().as_millis() >= 150 {
            emit_progress(
                progress_cb,
                ProgressEvent::simple(
                    "embedding",
                    round1(50.0),
                    format!("DWT-SVD frame {frames_processed}"),
                ),
            );
            last_emit = Instant::now();
        }
    }

    drop(w_stdin);
    let r_status = r_guard.wait()?;
    let w_status = w_guard.wait()?;
    let _ = r_err_t.join();
    let _ = w_err_t.join();
    if !r_status.success() || !w_status.success() {
        return Err(CoreError::ProcessFailed(
            "FFmpeg failed during stego-dwt-svd encode".to_string(),
        ));
    }
    if embedded_frames < min_frames_needed {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video has insufficient textured/non-dark frames ({embedded_frames}/{min_frames_needed}) for stego-dwt-svd."
        )));
    }

    let duration_sec = (frames_processed as f64) / f64::from(fps.max(1));
    let net_bps = (env_meta.envelope_size as f64 * 8.0) / duration_sec.max(1e-6);
    let mut out_cfg = preset_config("stego-dwt-svd").unwrap_or_else(|_| config.clone());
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
        stego_mode: Some("stego-dwt-svd".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_pkts),
        embedded_frames: Some(embedded_frames),
        repeats: Some((embedded_frames / min_frames_needed).max(1)),
        crf: Some(resolved_crf),
    })
}

fn collect_dwt_svd_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<(Vec<u8>, DwtSvdGeometry, BasicProbeInfo, usize, usize, usize)> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let seed = derive_channel_seed(password, keyfile)?;
    let mut acc = DwtSvdStreamAccumulator::new(info.width, info.height, &seed)
        .ok_or_else(|| CoreError::Format("Resolution unsupported for stego-dwt-svd".to_string()))?;
    let y_size = (info.width as usize) * (info.height as usize);
    let uv_plane_size = acc.geom.chroma_w * acc.geom.chroma_h;
    let frame_size = y_size + uv_plane_size * 2;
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
        acc.push_yuv(
            &buf[..y_size],
            &buf[y_size..y_size + uv_plane_size],
            &buf[y_size + uv_plane_size..],
        );
        if acc.is_complete() {
            break;
        }
    }
    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    let (blob, geom, fx, dp, cp) = acc.finalize_blob().ok_or_else(|| {
        CoreError::Format("No valid stego-dwt-svd payload found in video".to_string())
    })?;
    Ok((blob, geom, info, fx, dp, cp))
}

pub fn inspect_dwt_svd_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _, _, _) =
        collect_dwt_svd_blob(video_path, password, keyfile, stream_info, cancel)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    Ok(InspectResult {
        stream: stream_info_dwt_svd(&info, &geom),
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
        stego_mode: Some("stego-dwt-svd".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_dwt_svd_video(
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
        collect_dwt_svd_blob(video_path, password, keyfile, stream_info, cancel)?;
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
        ProgressEvent::simple("finalizing", 100.0, "DWT-SVD decode complete."),
    );
    Ok(DecodeResult {
        video_path: video_path.to_string_lossy().into_owned(),
        output_path: dest.to_string_lossy().into_owned(),
        file_size: env.orig_size,
        sha256_hex: env.sha256_hex(),
        frames_read: blob.len().div_ceil(geom.payload_cap) * geom.frames_per_packet,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        filename: safe_name,
        stream: stream_info_dwt_svd(&info, &geom),
        rs_corrected_bytes: Some(fx),
        duplicate_frames_skipped: Some(dp),
        corrupt_frames_skipped: Some(cp),
        stego_mode: Some("stego-dwt-svd".to_string()),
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

pub(crate) fn stream_info_dwt_svd(info: &BasicProbeInfo, geom: &DwtSvdGeometry) -> StreamInfo {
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
    fn test_dwt_svd_y_untouched_and_dark_bg_roundtrip() {
        let (w, h) = (1920usize, 1080usize);
        let cw = w / 2;
        let ch = h / 2;
        let geom = DwtSvdGeometry::new(w as u32, h as u32, DWT_SVD_RS_NSYM).unwrap();
        let seed = derive_channel_seed(Some("pw"), None).unwrap();
        let plan = build_plan(&geom, &seed);
        let payload = b"dwt-svd test!";
        let pkt = encode_packet(payload, 0, 1, &geom).unwrap();

        let mut y = vec![18u8; w * h];
        for r in 0..h {
            for c in 0..w {
                if (224..864).contains(&r) && (640..1280).contains(&c) {
                    y[r * w + c] = (72 + ((r * 17 + c * 31) & 0x7F)) as u8;
                } else if r >= 544 {
                    y[r * w + c] = 29;
                }
            }
        }
        let y_orig = y.clone();
        let cb_orig = vec![128u8; cw * ch];
        let cr_orig = vec![128u8; cw * ch];

        let mut acc = DwtSvdStreamAccumulator::new(w as u32, h as u32, &seed).unwrap();
        for f in 0..geom.frames_per_packet {
            let mut cb = cb_orig.clone();
            let mut cr = cr_orig.clone();
            embed_frame_dwt_svd(
                &y,
                &mut cb,
                &mut cr,
                &pkt,
                f,
                &geom,
                &plan,
                f64::from(DWT_SVD_QIM_DELTA),
            );
            assert_eq!(y, y_orig);
            for r in 0..ch {
                for c in 0..cw {
                    if !((112..432).contains(&r) && (320..640).contains(&c)) {
                        assert_eq!(cb[r * cw + c], 128);
                        assert_eq!(cr[r * cw + c], 128);
                    }
                }
            }
            acc.push_yuv(&y, &cb, &cr);
        }
        assert!(acc.is_complete(), "dwt-svd roundtrip failed");
        let (blob, _, _, _, _) = acc.finalize_blob().unwrap();
        assert_eq!(&blob[..payload.len()], payload);
    }
}

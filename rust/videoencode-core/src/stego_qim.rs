use std::collections::{HashMap, VecDeque};
use std::f64::consts::{PI, TAU};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{ChildStdout, Command, Stdio};
use std::thread;
use std::time::Instant;

use crc32fast::Hasher as Crc32;
use rayon::prelude::*;
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::presets::{preset_config, EncodeConfig};
use crate::progress::{
    check_cancel, emit_progress, round1, round3, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, read_exact_or_eof, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo,
    InspectResult, StreamInfo,
};
use crate::rs_codec::{decode_interleaved_rs, encode_interleaved_rs};
use crate::stego_envelope::{
    atomic_write_bytes, derive_channel_seed, pack_envelope, sanitize_output_filename,
    unpack_envelope,
};
use crate::tools::{
    build_hwaccel_decode_args, build_video_encode_args, configure_hidden, require_tool,
};

pub const STG_FRAME_MAGIC: &[u8; 4] = b"VSTG";
pub const STG_FRAME_VERSION: u8 = 1;
pub const STG_FRAME_HDR_SIZE: usize = 22;

const TV_MIN: i32 = 16;
const TV_MAX: i32 = 235;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StegoProfile {
    pub name: &'static str,
    pub profile_id: u8,
    pub block_size: u32,
    pub bits_per_block: u32,
    pub qim_delta: u32,
    pub rs_nsym: u32,
    pub default_crf: u32,
    pub smooth: bool,
}

impl StegoProfile {
    pub fn for_dims(&self, width: u32, height: u32) -> StegoFrameGeometry {
        StegoFrameGeometry::new(*self, width, height)
    }
}

pub const STEGO_HIGH: StegoProfile = StegoProfile {
    name: "stego-high",
    profile_id: 1,
    block_size: 8,
    bits_per_block: 3,
    qim_delta: 22,
    rs_nsym: 48,
    default_crf: 17,
    smooth: false,
};

pub const STEGO_BALANCED: StegoProfile = StegoProfile {
    name: "stego-balanced",
    profile_id: 2,
    block_size: 16,
    bits_per_block: 3,
    qim_delta: 24,
    rs_nsym: 64,
    default_crf: 18,
    smooth: false,
};

pub const STEGO_ROBUST: StegoProfile = StegoProfile {
    name: "stego-robust",
    profile_id: 3,
    block_size: 16,
    bits_per_block: 2,
    qim_delta: 30,
    rs_nsym: 92,
    default_crf: 18,
    smooth: false,
};

pub const STEGO_STEALTH: StegoProfile = StegoProfile {
    name: "stego-stealth",
    profile_id: 4,
    block_size: 16,
    bits_per_block: 2,
    qim_delta: 12,
    rs_nsym: 96,
    default_crf: 16,
    smooth: true,
};

pub const PROFILE_ORDER: &[StegoProfile] =
    &[STEGO_BALANCED, STEGO_STEALTH, STEGO_HIGH, STEGO_ROBUST];

#[derive(Debug, Clone, Copy)]
pub struct StegoFrameGeometry {
    pub profile: StegoProfile,
    pub width: u32,
    pub height: u32,
    pub bs: usize,
    pub half: usize,
    pub q_pixels: usize,
    pub cols: usize,
    pub rows: usize,
    pub num_blocks: usize,
    pub total_bits: usize,
    pub total_bytes: usize,
    pub num_codewords: usize,
    pub data_per_cw: usize,
    pub rs_data_bytes: usize,
    pub rs_total_bytes: usize,
    pub payload_cap: usize,
}

impl StegoFrameGeometry {
    pub fn new(profile: StegoProfile, width: u32, height: u32) -> Self {
        let bs = profile.block_size as usize;
        let half = bs / 2;
        let q_pixels = half * half;
        let cols = (width as usize) / bs;
        let rows = (height as usize) / bs;
        let num_blocks = cols * rows;
        let total_bits = num_blocks * profile.bits_per_block as usize;
        let total_bytes = total_bits / 8;
        let num_codewords = total_bytes / 255;
        let data_per_cw = 255 - profile.rs_nsym as usize;
        let rs_data_bytes = num_codewords * data_per_cw;
        let rs_total_bytes = num_codewords * 255;
        let payload_cap = rs_data_bytes.saturating_sub(STG_FRAME_HDR_SIZE);

        Self {
            profile,
            width,
            height,
            bs,
            half,
            q_pixels,
            cols,
            rows,
            num_blocks,
            total_bits,
            total_bytes,
            num_codewords,
            data_per_cw,
            rs_data_bytes,
            rs_total_bytes,
            payload_cap,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StegoFramePacket {
    pub profile: StegoProfile,
    pub frame_idx: u32,
    pub total_frames: u32,
    pub payload: Vec<u8>,
    pub rs_corrected_bytes: usize,
}

// ---------------------------------------------------------------------------
// Exact CPython MT19937 implementation
// ---------------------------------------------------------------------------

const MT_N: usize = 624;
const MT_M: usize = 397;
const MATRIX_A: u32 = 0x9908_b0df;
const UPPER_MASK: u32 = 0x8000_0000;
const LOWER_MASK: u32 = 0x7fff_ffff;

pub struct PyMt19937 {
    mt: [u32; MT_N],
    mti: usize,
}

impl PyMt19937 {
    pub fn from_sha256_be_int(hash: &[u8; 32]) -> Self {
        let mut words = Vec::with_capacity(8);
        for i in 0..8 {
            let start = 28 - 4 * i;
            let w = u32::from_be_bytes(hash[start..start + 4].try_into().unwrap());
            words.push(w);
        }
        while words.len() > 1 && words.last() == Some(&0) {
            words.pop();
        }
        Self::from_init_by_array(&words)
    }

    pub fn from_init_by_array(init_key: &[u32]) -> Self {
        let mut rng = Self {
            mt: [0u32; MT_N],
            mti: MT_N + 1,
        };
        rng.init_genrand(19650218);

        let key_length = init_key.len();
        let mut i = 1usize;
        let mut j = 0usize;
        let mut k = MT_N.max(key_length);

        while k > 0 {
            let prev = rng.mt[i - 1];
            let mix = (prev ^ (prev >> 30)).wrapping_mul(1664525);
            rng.mt[i] = (rng.mt[i] ^ mix)
                .wrapping_add(init_key[j])
                .wrapping_add(j as u32);
            i += 1;
            j += 1;
            if i >= MT_N {
                rng.mt[0] = rng.mt[MT_N - 1];
                i = 1;
            }
            if j >= key_length {
                j = 0;
            }
            k -= 1;
        }

        for _ in 0..(MT_N - 1) {
            let prev = rng.mt[i - 1];
            let mix = (prev ^ (prev >> 30)).wrapping_mul(1566083941);
            rng.mt[i] = (rng.mt[i] ^ mix).wrapping_sub(i as u32);
            i += 1;
            if i >= MT_N {
                rng.mt[0] = rng.mt[MT_N - 1];
                i = 1;
            }
        }

        rng.mt[0] = 0x8000_0000;
        rng
    }

    fn init_genrand(&mut self, s: u32) {
        self.mt[0] = s;
        for mti in 1..MT_N {
            let prev = self.mt[mti - 1];
            self.mt[mti] = 1812433253u32
                .wrapping_mul(prev ^ (prev >> 30))
                .wrapping_add(mti as u32);
        }
        self.mti = MT_N;
    }

    pub fn genrand_uint32(&mut self) -> u32 {
        const MAG01: [u32; 2] = [0x0, MATRIX_A];
        let mut y: u32;

        if self.mti >= MT_N {
            for kk in 0..(MT_N - MT_M) {
                y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
                self.mt[kk] = self.mt[kk + MT_M] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
            }
            for kk in (MT_N - MT_M)..(MT_N - 1) {
                y = (self.mt[kk] & UPPER_MASK) | (self.mt[kk + 1] & LOWER_MASK);
                self.mt[kk] = self.mt[kk + MT_M - MT_N] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
            }
            y = (self.mt[MT_N - 1] & UPPER_MASK) | (self.mt[0] & LOWER_MASK);
            self.mt[MT_N - 1] = self.mt[MT_M - 1] ^ (y >> 1) ^ MAG01[(y & 1) as usize];
            self.mti = 0;
        }

        y = self.mt[self.mti];
        self.mti += 1;

        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    #[inline]
    pub fn getrandbits_32(&mut self, k: u32) -> u32 {
        if k == 0 {
            0
        } else {
            self.genrand_uint32() >> (32 - k)
        }
    }

    #[inline]
    pub fn randbelow(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        let k = usize::BITS - n.leading_zeros();
        loop {
            let r = self.getrandbits_32(k) as usize;
            if r < n {
                return r;
            }
        }
    }

    pub fn shuffle(&mut self, slice: &mut [usize]) {
        for i in (1..slice.len()).rev() {
            let j = self.randbelow(i + 1);
            slice.swap(i, j);
        }
    }

    #[inline]
    pub fn py_random(&mut self) -> f64 {
        let a = (self.genrand_uint32() >> 5) as f64;
        let b = (self.genrand_uint32() >> 6) as f64;
        (a * 67108864.0 + b) * (1.0 / 9007199254740992.0)
    }
}

#[derive(Debug, Clone)]
pub struct BlockPlan {
    pub block_offsets: Vec<usize>,
    pub dithers: Vec<f64>,
    pub norm_dithers: Vec<f64>,
}

pub fn build_block_plan(geom: &StegoFrameGeometry, channel_seed: &[u8; 32]) -> BlockPlan {
    let mut hasher = Sha256::new();
    hasher.update(channel_seed);
    hasher.update([geom.profile.profile_id]);
    hasher.update((geom.width as u16).to_le_bytes());
    hasher.update((geom.height as u16).to_le_bytes());
    let plan_hash: [u8; 32] = hasher.finalize().into();

    let mut rng = PyMt19937::from_sha256_be_int(&plan_hash);
    let mut all_blocks: Vec<usize> = (0..geom.num_blocks).collect();
    rng.shuffle(&mut all_blocks);

    let bpb = geom.profile.bits_per_block as usize;
    let needed_bits = geom.rs_total_bytes * 8;
    let needed_blocks = needed_bits.div_ceil(bpb);
    let cols = geom.cols;
    let bs = geom.bs;
    let width = geom.width as usize;
    let bs_stride = bs * width;

    let block_offsets: Vec<usize> = all_blocks
        .into_iter()
        .take(needed_blocks)
        .map(|blk| (blk / cols) * bs_stride + (blk % cols) * bs)
        .collect();

    let delta = f64::from(geom.profile.qim_delta);
    let inv_delta = 1.0 / delta;
    let total_dithers = needed_blocks * bpb;
    let mut dithers = Vec::with_capacity(total_dithers);
    let mut norm_dithers = Vec::with_capacity(total_dithers);
    for _ in 0..total_dithers {
        let d = rng.py_random() * delta;
        dithers.push(d);
        norm_dithers.push(d * inv_delta);
    }

    BlockPlan {
        block_offsets,
        dithers,
        norm_dithers,
    }
}

#[inline]
fn sum_slice(slice: &[u8]) -> i32 {
    slice.iter().map(|&b| i32::from(b)).sum()
}

#[inline]
fn quadrant_sums(plane: &[u8], base: usize, width: usize, half: usize) -> (i32, i32, i32, i32) {
    let bs = half * 2;
    let mut s00 = 0i32;
    let mut s01 = 0i32;
    let mut row_off = base;
    for _ in 0..half {
        s00 += sum_slice(&plane[row_off..row_off + half]);
        s01 += sum_slice(&plane[row_off + half..row_off + bs]);
        row_off += width;
    }
    let mut s10 = 0i32;
    let mut s11 = 0i32;
    for _ in 0..half {
        s10 += sum_slice(&plane[row_off..row_off + half]);
        s11 += sum_slice(&plane[row_off + half..row_off + bs]);
        row_off += width;
    }
    (s00, s01, s10, s11)
}

#[inline]
fn apply_quadrant_delta(plane: &mut [u8], base: usize, width: usize, half: usize, dm: [i32; 4]) {
    let [dm00, dm01, dm10, dm11] = dm;
    if dm00 != 0 || dm01 != 0 {
        let mut row_off = base;
        for _ in 0..half {
            if dm00 != 0 {
                for p in &mut plane[row_off..row_off + half] {
                    *p = (i32::from(*p) + dm00).clamp(TV_MIN, TV_MAX) as u8;
                }
            }
            if dm01 != 0 {
                let s = row_off + half;
                for p in &mut plane[s..s + half] {
                    *p = (i32::from(*p) + dm01).clamp(TV_MIN, TV_MAX) as u8;
                }
            }
            row_off += width;
        }
    }
    if dm10 != 0 || dm11 != 0 {
        let mut row_off = base + half * width;
        for _ in 0..half {
            if dm10 != 0 {
                for p in &mut plane[row_off..row_off + half] {
                    *p = (i32::from(*p) + dm10).clamp(TV_MIN, TV_MAX) as u8;
                }
            }
            if dm11 != 0 {
                let s = row_off + half;
                for p in &mut plane[s..s + half] {
                    *p = (i32::from(*p) + dm11).clamp(TV_MIN, TV_MAX) as u8;
                }
            }
            row_off += width;
        }
    }
}

struct SmoothBasis {
    w1: Vec<f64>,
    w2: Vec<f64>,
    inv_norm: f64,
}

impl SmoothBasis {
    fn new(bs: usize) -> Self {
        let bs_f = bs as f64;
        let w1: Vec<f64> = (0..bs)
            .map(|i| (PI * (i as f64 + 0.5) / bs_f).sin())
            .collect();
        let w2: Vec<f64> = (0..bs)
            .map(|i| (TAU * (i as f64 + 0.5) / bs_f).sin())
            .collect();
        let norm1: f64 = w1.iter().map(|v| v * v).sum();
        let norm2: f64 = w2.iter().map(|v| v * v).sum();
        Self {
            w1,
            w2,
            inv_norm: 1.0 / (norm1 * norm2),
        }
    }

    fn new_16() -> ([f64; 16], [f64; 16], f64) {
        let mut w1 = [0.0f64; 16];
        let mut w2 = [0.0f64; 16];
        let mut n1 = 0.0f64;
        let mut n2 = 0.0f64;
        for i in 0..16 {
            let x = i as f64 + 0.5;
            let a = (PI * x / 16.0).sin();
            let b = (TAU * x / 16.0).sin();
            w1[i] = a;
            w2[i] = b;
            n1 += a * a;
            n2 += b * b;
        }
        (w1, w2, 1.0 / (n1 * n2))
    }
}

#[inline]
fn dot16(row: &[u8], w: &[f64; 16]) -> f64 {
    let mut acc = 0.0f64;
    for c in 0..16 {
        acc += f64::from(row[c]) * w[c];
    }
    acc
}

pub fn embed_bytes_smooth_in_y_plane(
    y_plane: &[u8],
    packet_bytes: &[u8],
    geom: &StegoFrameGeometry,
    plan: &BlockPlan,
) -> Vec<u8> {
    let mut out = y_plane.to_vec();
    let width = geom.width as usize;
    let bs = geom.bs;
    let delta = f64::from(geom.profile.qim_delta);
    let inv_delta = 1.0 / delta;
    let half_delta = delta * 0.5;
    let total_bits = packet_bytes.len() * 8;
    let mut bit_pos = 0usize;
    let get_bit = |bp: usize| -> u8 { (packet_bytes[bp >> 3] >> (7 - (bp & 7))) & 1 };
    let tv_min_f = f64::from(TV_MIN);
    let tv_max_f = f64::from(TV_MAX);

    if bs == 16 {
        let (w1, w2, inv_norm) = SmoothBasis::new_16();
        let mut after_buf = [0.0f64; 256];
        for &base in &plan.block_offsets {
            if bit_pos >= total_bits {
                break;
            }
            let mut ph_sum = 0.0f64;
            let mut pv_sum = 0.0f64;
            let mut ro = base;
            for r in 0..16 {
                let row = &out[ro..ro + 16];
                ph_sum += w1[r] * dot16(row, &w2);
                pv_sum += w2[r] * dot16(row, &w1);
                ro += width;
            }
            let ph = ph_sum * inv_norm;
            let pv = pv_sum * inv_norm;

            let off0 = plan.dithers[bit_pos]
                + if get_bit(bit_pos) != 0 {
                    half_delta
                } else {
                    0.0
                };
            let dh = ((ph - off0) * inv_delta).round_ties_even() * delta + off0 - ph;
            bit_pos += 1;

            let dv = if bit_pos < total_bits {
                let off1 = plan.dithers[bit_pos]
                    + if get_bit(bit_pos) != 0 {
                        half_delta
                    } else {
                        0.0
                    };
                let val = ((pv - off1) * inv_delta).round_ties_even() * delta + off1 - pv;
                bit_pos += 1;
                val
            } else {
                0.0
            };

            if dh.abs() < 1e-6 && dv.abs() < 1e-6 {
                continue;
            }

            let mut min_after = f64::INFINITY;
            let mut max_after = f64::NEG_INFINITY;
            let mut ro = base;
            let mut idx = 0usize;
            for r in 0..16 {
                let a_h = dh * w1[r];
                let a_v = dv * w2[r];
                let row = &out[ro..ro + 16];
                for c in 0..16 {
                    let after = f64::from(row[c]) + (a_h * w2[c] + a_v * w1[c]);
                    after_buf[idx] = after;
                    if after < min_after {
                        min_after = after;
                    }
                    if after > max_after {
                        max_after = after;
                    }
                    idx += 1;
                }
                ro += width;
            }

            let dc = if min_after < tv_min_f {
                (tv_min_f - min_after).ceil()
            } else if max_after > tv_max_f {
                -(max_after - tv_max_f).ceil()
            } else {
                0.0
            };

            let mut ro = base;
            let mut idx = 0usize;
            for _ in 0..16 {
                let row = &mut out[ro..ro + 16];
                for px in row.iter_mut() {
                    let v = (after_buf[idx] + dc).round_ties_even() as i32;
                    *px = v.clamp(TV_MIN, TV_MAX) as u8;
                    idx += 1;
                }
                ro += width;
            }
        }
        return out;
    }

    let basis = SmoothBasis::new(bs);
    let mut after_buf = vec![0.0f64; bs * bs];
    for &base in &plan.block_offsets {
        if bit_pos >= total_bits {
            break;
        }
        let mut ph_sum = 0.0f64;
        let mut pv_sum = 0.0f64;
        let mut ro = base;
        for r in 0..bs {
            let row = &out[ro..ro + bs];
            let mut r_h = 0.0f64;
            let mut r_v = 0.0f64;
            for c in 0..bs {
                let p = f64::from(row[c]);
                r_h += p * basis.w2[c];
                r_v += p * basis.w1[c];
            }
            ph_sum += basis.w1[r] * r_h;
            pv_sum += basis.w2[r] * r_v;
            ro += width;
        }
        let ph = ph_sum * basis.inv_norm;
        let pv = pv_sum * basis.inv_norm;

        let off0 = plan.dithers[bit_pos]
            + if get_bit(bit_pos) != 0 {
                half_delta
            } else {
                0.0
            };
        let dh = ((ph - off0) * inv_delta).round_ties_even() * delta + off0 - ph;
        bit_pos += 1;

        let dv = if bit_pos < total_bits {
            let off1 = plan.dithers[bit_pos]
                + if get_bit(bit_pos) != 0 {
                    half_delta
                } else {
                    0.0
                };
            let val = ((pv - off1) * inv_delta).round_ties_even() * delta + off1 - pv;
            bit_pos += 1;
            val
        } else {
            0.0
        };

        if dh.abs() < 1e-6 && dv.abs() < 1e-6 {
            continue;
        }

        let mut min_after = f64::INFINITY;
        let mut max_after = f64::NEG_INFINITY;
        let mut ro = base;
        let mut idx = 0usize;
        for r in 0..bs {
            let a_h = dh * basis.w1[r];
            let a_v = dv * basis.w2[r];
            let row = &out[ro..ro + bs];
            for c in 0..bs {
                let after = f64::from(row[c]) + (a_h * basis.w2[c] + a_v * basis.w1[c]);
                after_buf[idx] = after;
                if after < min_after {
                    min_after = after;
                }
                if after > max_after {
                    max_after = after;
                }
                idx += 1;
            }
            ro += width;
        }

        let dc = if min_after < tv_min_f {
            (tv_min_f - min_after).ceil()
        } else if max_after > tv_max_f {
            -(max_after - tv_max_f).ceil()
        } else {
            0.0
        };

        let mut ro = base;
        let mut idx = 0usize;
        for _ in 0..bs {
            let row = &mut out[ro..ro + bs];
            for px in row.iter_mut() {
                let v = (after_buf[idx] + dc).round_ties_even() as i32;
                *px = v.clamp(TV_MIN, TV_MAX) as u8;
                idx += 1;
            }
            ro += width;
        }
    }
    out
}

pub fn extract_phases_smooth_from_y_plane(
    y_plane: &[u8],
    geom: &StegoFrameGeometry,
    plan: &BlockPlan,
) -> Vec<f64> {
    let width = geom.width as usize;
    let bs = geom.bs;
    let inv_delta = 1.0 / f64::from(geom.profile.qim_delta);
    let total_bits = geom.rs_total_bytes * 8;
    let mut phases = vec![0.0f64; total_bits];
    let mut bit_pos = 0usize;

    if bs == 16 {
        let (w1, w2, inv_norm) = SmoothBasis::new_16();
        let scale = inv_norm * inv_delta;
        for &base in &plan.block_offsets {
            if bit_pos >= total_bits {
                break;
            }
            let mut ph_sum = 0.0f64;
            let mut pv_sum = 0.0f64;
            let mut ro = base;
            for r in 0..16 {
                let row = &y_plane[ro..ro + 16];
                ph_sum += w1[r] * dot16(row, &w2);
                pv_sum += w2[r] * dot16(row, &w1);
                ro += width;
            }
            phases[bit_pos] = (ph_sum * scale - plan.norm_dithers[bit_pos]).rem_euclid(1.0);
            bit_pos += 1;
            if bit_pos < total_bits {
                phases[bit_pos] = (pv_sum * scale - plan.norm_dithers[bit_pos]).rem_euclid(1.0);
                bit_pos += 1;
            }
        }
        return phases;
    }

    let basis = SmoothBasis::new(bs);
    let scale = basis.inv_norm * inv_delta;
    for &base in &plan.block_offsets {
        if bit_pos >= total_bits {
            break;
        }
        let mut ph_sum = 0.0f64;
        let mut pv_sum = 0.0f64;
        let mut ro = base;
        for r in 0..bs {
            let row = &y_plane[ro..ro + bs];
            let mut r_h = 0.0f64;
            let mut r_v = 0.0f64;
            for c in 0..bs {
                let p = f64::from(row[c]);
                r_h += p * basis.w2[c];
                r_v += p * basis.w1[c];
            }
            ph_sum += basis.w1[r] * r_h;
            pv_sum += basis.w2[r] * r_v;
            ro += width;
        }
        phases[bit_pos] = (ph_sum * scale - plan.norm_dithers[bit_pos]).rem_euclid(1.0);
        bit_pos += 1;
        if bit_pos < total_bits {
            phases[bit_pos] = (pv_sum * scale - plan.norm_dithers[bit_pos]).rem_euclid(1.0);
            bit_pos += 1;
        }
    }
    phases
}

pub fn phases_to_bytes(phases: &[f64], total_bytes: usize) -> Vec<u8> {
    let mut out = vec![0u8; total_bytes];
    let total_bits = total_bytes * 8;
    for (bit_pos, &ph) in phases.iter().take(total_bits).enumerate() {
        if (0.25..0.75).contains(&ph) {
            out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
        }
    }
    out
}

pub fn soft_combine_phases_to_bytes(phase_frames: &[&[f64]], total_bytes: usize) -> Vec<u8> {
    let mut out = vec![0u8; total_bytes];
    let total_bits = total_bytes * 8;
    for bit_pos in 0..total_bits {
        let mut score = 0.0f64;
        for pf in phase_frames {
            score += (TAU * pf[bit_pos]).cos();
        }
        if score < 0.0 {
            out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
        }
    }
    out
}

pub fn embed_bytes_in_y_plane(
    y_plane: &[u8],
    packet_bytes: &[u8],
    geom: &StegoFrameGeometry,
    plan: &BlockPlan,
) -> Vec<u8> {
    if geom.profile.smooth {
        return embed_bytes_smooth_in_y_plane(y_plane, packet_bytes, geom, plan);
    }
    let mut out = y_plane.to_vec();
    let width = geom.width as usize;
    let half = geom.half;
    let q_inv = 1.0 / (geom.q_pixels as f64);
    let half_q_inv = 0.5 * q_inv;
    let delta = f64::from(geom.profile.qim_delta);
    let inv_delta = 1.0 / delta;
    let half_delta = delta * 0.5;
    let bpb = geom.profile.bits_per_block;

    let total_bits = packet_bytes.len() * 8;
    let mut bit_pos = 0usize;

    let get_bit = |bp: usize| -> u8 { (packet_bytes[bp >> 3] >> (7 - (bp & 7))) & 1 };

    for &base in &plan.block_offsets {
        if bit_pos >= total_bits {
            break;
        }
        let (s00, s01, s10, s11) = quadrant_sums(&out, base, width, half);
        let h = f64::from(s00 - s01 + s10 - s11) * half_q_inv;
        let v = f64::from(s00 + s01 - s10 - s11) * half_q_inv;

        let off0 = plan.dithers[bit_pos]
            + if get_bit(bit_pos) != 0 {
                half_delta
            } else {
                0.0
            };
        let dh = ((h - off0) * inv_delta).round_ties_even() * delta + off0 - h;
        bit_pos += 1;

        let dv = if bit_pos < total_bits {
            let off1 = plan.dithers[bit_pos]
                + if get_bit(bit_pos) != 0 {
                    half_delta
                } else {
                    0.0
                };
            let val = ((v - off1) * inv_delta).round_ties_even() * delta + off1 - v;
            bit_pos += 1;
            val
        } else {
            0.0
        };

        let dd = if bpb == 3 && bit_pos < total_bits {
            let d_proj = f64::from(s00 - s01 - s10 + s11) * half_q_inv;
            let off2 = plan.dithers[bit_pos]
                + if get_bit(bit_pos) != 0 {
                    half_delta
                } else {
                    0.0
                };
            let val = ((d_proj - off2) * inv_delta).round_ties_even() * delta + off2 - d_proj;
            bit_pos += 1;
            val
        } else {
            0.0
        };

        let mut dm00 = ((dh + dv + dd) * 0.5).round_ties_even() as i32;
        let mut dm01 = ((-dh + dv - dd) * 0.5).round_ties_even() as i32;
        let mut dm10 = ((dh - dv - dd) * 0.5).round_ties_even() as i32;
        let mut dm11 = ((-dh - dv + dd) * 0.5).round_ties_even() as i32;

        if dm00 == 0 && dm01 == 0 && dm10 == 0 && dm11 == 0 {
            continue;
        }

        let a00 = f64::from(s00) * q_inv + f64::from(dm00);
        let a01 = f64::from(s01) * q_inv + f64::from(dm01);
        let a10 = f64::from(s10) * q_inv + f64::from(dm10);
        let a11 = f64::from(s11) * q_inv + f64::from(dm11);
        let min_after = a00.min(a01).min(a10).min(a11);
        let max_after = a00.max(a01).max(a10).max(a11);
        let dc = if min_after < f64::from(TV_MIN) {
            (f64::from(TV_MIN) - min_after).ceil() as i32
        } else if max_after > f64::from(TV_MAX) {
            -((max_after - f64::from(TV_MAX)).ceil() as i32)
        } else {
            0
        };
        if dc != 0 {
            dm00 += dc;
            dm01 += dc;
            dm10 += dc;
            dm11 += dc;
        }

        dm00 = dm00.clamp(-128, 128);
        dm01 = dm01.clamp(-128, 128);
        dm10 = dm10.clamp(-128, 128);
        dm11 = dm11.clamp(-128, 128);

        if dm00 == 0 && dm01 == 0 && dm10 == 0 && dm11 == 0 {
            continue;
        }

        apply_quadrant_delta(&mut out, base, width, half, [dm00, dm01, dm10, dm11]);
    }

    out
}

pub fn extract_bytes_from_y_plane(
    y_plane: &[u8],
    geom: &StegoFrameGeometry,
    plan: &BlockPlan,
) -> Vec<u8> {
    if geom.profile.smooth {
        let phases = extract_phases_smooth_from_y_plane(y_plane, geom, plan);
        return phases_to_bytes(&phases, geom.rs_total_bytes);
    }
    let width = geom.width as usize;
    let half = geom.half;
    let scale = 0.5 / ((geom.q_pixels as f64) * f64::from(geom.profile.qim_delta));
    let bpb = geom.profile.bits_per_block;
    let total_bytes = geom.rs_total_bytes;
    let total_bits = total_bytes * 8;

    let mut out = vec![0u8; total_bytes];
    let mut bit_pos = 0usize;

    for &base in &plan.block_offsets {
        if bit_pos >= total_bits {
            break;
        }
        let (s00, s01, s10, s11) = quadrant_sums(y_plane, base, width, half);

        let ph0 =
            (f64::from(s00 - s01 + s10 - s11) * scale - plan.norm_dithers[bit_pos]).rem_euclid(1.0);
        if (0.25..0.75).contains(&ph0) {
            out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
        }
        bit_pos += 1;

        if bit_pos < total_bits {
            let ph1 = (f64::from(s00 + s01 - s10 - s11) * scale - plan.norm_dithers[bit_pos])
                .rem_euclid(1.0);
            if (0.25..0.75).contains(&ph1) {
                out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
            }
            bit_pos += 1;
        }

        if bpb == 3 && bit_pos < total_bits {
            let ph2 = (f64::from(s00 - s01 - s10 + s11) * scale - plan.norm_dithers[bit_pos])
                .rem_euclid(1.0);
            if (0.25..0.75).contains(&ph2) {
                out[bit_pos >> 3] |= 1u8 << (7 - (bit_pos & 7));
            }
            bit_pos += 1;
        }
    }

    out
}

pub fn encode_stego_packet(
    payload: &[u8],
    frame_idx: u32,
    total_frames: u32,
    geom: &StegoFrameGeometry,
) -> Result<Vec<u8>> {
    if payload.len() > geom.payload_cap {
        return Err(CoreError::InvalidInput(format!(
            "Stego frame payload ({} B) exceeds capacity ({} B)",
            payload.len(),
            geom.payload_cap
        )));
    }
    let mut crc = Crc32::new();
    crc.update(payload);
    let crc_val = crc.finalize();

    let mut rs_data = vec![0u8; geom.rs_data_bytes];
    rs_data[0..4].copy_from_slice(STG_FRAME_MAGIC);
    rs_data[4] = STG_FRAME_VERSION;
    rs_data[5] = geom.profile.profile_id;
    rs_data[6] = geom.profile.rs_nsym as u8;
    rs_data[7] = 0; // flags
    rs_data[8..12].copy_from_slice(&frame_idx.to_le_bytes());
    rs_data[12..16].copy_from_slice(&total_frames.to_le_bytes());
    rs_data[16..18].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    rs_data[18..22].copy_from_slice(&crc_val.to_le_bytes());
    rs_data[STG_FRAME_HDR_SIZE..STG_FRAME_HDR_SIZE + payload.len()].copy_from_slice(payload);

    encode_interleaved_rs(&rs_data, geom.num_codewords, geom.profile.rs_nsym as usize)
}

pub fn decode_stego_packet(
    raw_bytes: &[u8],
    geom: &StegoFrameGeometry,
) -> Result<StegoFramePacket> {
    let (rs_data, total_corrected) =
        decode_interleaved_rs(raw_bytes, geom.num_codewords, geom.profile.rs_nsym as usize)?;

    if rs_data.len() < STG_FRAME_HDR_SIZE {
        return Err(CoreError::Format(
            "Stego RS frame data too short".to_string(),
        ));
    }
    if &rs_data[0..4] != STG_FRAME_MAGIC {
        return Err(CoreError::Format(format!(
            "Bad stego frame magic: {:?}",
            &rs_data[0..4]
        )));
    }
    let version = rs_data[4];
    if version != STG_FRAME_VERSION {
        return Err(CoreError::Format(format!(
            "Unsupported stego frame version: {version}"
        )));
    }
    let profile_id = rs_data[5];
    let hdr_nsym = rs_data[6];
    if profile_id != geom.profile.profile_id || u32::from(hdr_nsym) != geom.profile.rs_nsym {
        return Err(CoreError::Format(
            "Stego frame profile mismatch".to_string(),
        ));
    }

    let frame_idx = u32::from_le_bytes(rs_data[8..12].try_into().unwrap());
    let total_frames = u32::from_le_bytes(rs_data[12..16].try_into().unwrap());
    let payload_len = u16::from_le_bytes(rs_data[16..18].try_into().unwrap()) as usize;
    let expected_crc = u32::from_le_bytes(rs_data[18..22].try_into().unwrap());

    if total_frames == 0 || frame_idx >= total_frames {
        return Err(CoreError::Format(format!(
            "Invalid stego frame index {frame_idx}/{total_frames}"
        )));
    }
    if payload_len > geom.payload_cap {
        return Err(CoreError::Format(format!(
            "Stego frame payload_len ({payload_len}) exceeds capacity ({})",
            geom.payload_cap
        )));
    }

    let payload = rs_data[STG_FRAME_HDR_SIZE..STG_FRAME_HDR_SIZE + payload_len].to_vec();
    let mut crc = Crc32::new();
    crc.update(&payload);
    let actual_crc = crc.finalize();
    if actual_crc != expected_crc {
        return Err(CoreError::Format(format!(
            "Stego frame {frame_idx} CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )));
    }

    Ok(StegoFramePacket {
        profile: geom.profile,
        frame_idx,
        total_frames,
        payload,
        rs_corrected_bytes: total_corrected,
    })
}

fn profile_from_config(config: &EncodeConfig) -> StegoProfile {
    for prof in [STEGO_HIGH, STEGO_BALANCED, STEGO_ROBUST, STEGO_STEALTH] {
        if prof.block_size == config.block_size
            && prof.bits_per_block == config.bits_per_block
            && prof.rs_nsym == config.rs_nsym
            && prof.smooth == config.smooth
        {
            if config.qim_delta != 0 && config.qim_delta != prof.qim_delta {
                return StegoProfile {
                    name: prof.name,
                    profile_id: prof.profile_id,
                    block_size: prof.block_size,
                    bits_per_block: prof.bits_per_block,
                    qim_delta: config.qim_delta,
                    rs_nsym: prof.rs_nsym,
                    default_crf: if config.crf != 0 {
                        config.crf
                    } else {
                        prof.default_crf
                    },
                    smooth: prof.smooth,
                };
            }
            return prof;
        }
    }
    StegoProfile {
        name: "custom",
        profile_id: if config.smooth { 4 } else { 2 },
        block_size: config.block_size,
        bits_per_block: config.bits_per_block,
        qim_delta: if config.qim_delta != 0 {
            config.qim_delta
        } else if config.smooth {
            12
        } else {
            18
        },
        rs_nsym: config.rs_nsym,
        default_crf: if config.crf != 0 {
            config.crf
        } else if config.smooth {
            16
        } else {
            18
        },
        smooth: config.smooth,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn encode_perceptual_file(
    input_path: Option<&Path>,
    cover_path: &Path,
    output_path: &Path,
    config: &EncodeConfig,
    text_data: Option<&str>,
    filename: Option<&str>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    repeats: usize,
    crf: Option<u32>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    if text_data.is_none() && input_path.is_none() {
        return Err(CoreError::InvalidInput(
            "Provide either an input file or text payload".to_string(),
        ));
    }
    if repeats < 1 {
        return Err(CoreError::InvalidInput(format!(
            "repeats must be >= 1, got {repeats}"
        )));
    }

    let t0 = Instant::now();
    let ffmpeg = require_tool("ffmpeg")?;
    let info = probe_basic_video(cover_path)?;
    let width = info.width;
    let height = info.height;
    let fps = info.fps;

    let profile = profile_from_config(config);
    let geom = profile.for_dims(width, height);
    if geom.num_codewords < 1 || geom.payload_cap == 0 {
        return Err(CoreError::InvalidInput(format!(
            "Cover video ({width}x{height}) is too small for perceptual preset {:?}",
            profile.name
        )));
    }

    let channel_seed = derive_channel_seed(password, keyfile)?;
    let plan = build_block_plan(&geom, &channel_seed);
    let resolved_crf = crf.unwrap_or(if config.crf != 0 {
        config.crf
    } else {
        profile.default_crf
    });

    emit_progress(
        progress_cb,
        ProgressEvent::simple(
            "packaging",
            5.0,
            "Compressing and packaging stego envelope...",
        ),
    );

    let (raw_payload, is_text, in_label, in_display) = if let Some(txt) = text_data {
        (
            txt.as_bytes().to_vec(),
            true,
            filename.unwrap_or("message.txt").to_string(),
            "<inline text>".to_string(),
        )
    } else {
        let in_p = input_path.unwrap();
        if !in_p.is_file() {
            return Err(CoreError::NotFound(in_p.to_path_buf()));
        }
        let bytes = fs::read(in_p)?;
        let label = filename.map(ToString::to_string).unwrap_or_else(|| {
            in_p.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "payload.bin".to_string())
        });
        (bytes, false, label, in_p.to_string_lossy().into_owned())
    };

    let (envelope_blob, env_meta) =
        pack_envelope(&raw_payload, &in_label, is_text, password, keyfile)?;

    let unique_frames = envelope_blob.len().div_ceil(geom.payload_cap).max(1);
    let est_cover_frames: Option<usize> = info.nb_frames.map(|n| n as usize).or_else(|| {
        info.duration_sec
            .map(|d| (d * f64::from(fps)).floor().max(1.0) as usize)
    });

    if let Some(est) = est_cover_frames {
        if unique_frames > est {
            let need_sec = unique_frames as f64 / f64::from(fps.max(1));
            let have_sec = est as f64 / f64::from(fps.max(1));
            return Err(CoreError::InvalidInput(format!(
                "Payload ({} B after compression/encryption) requires {unique_frames} frames (~{need_sec:.1} s) at {}, but cover video only has ~{est} frames (~{have_sec:.1} s). Use a longer cover video, switch to stego-high, or use stego-sei.",
                envelope_blob.len(),
                profile.name
            )));
        }
    }

    let packets: Vec<Vec<u8>> = (0..unique_frames)
        .map(|i| {
            let start = i * geom.payload_cap;
            let end = (start + geom.payload_cap).min(envelope_blob.len());
            encode_stego_packet(
                &envelope_blob[start..end],
                i as u32,
                unique_frames as u32,
                &geom,
            )
        })
        .collect::<Result<Vec<_>>>()?;

    let mut target_embed_frames = unique_frames * repeats;
    if let Some(est) = est_cover_frames {
        target_embed_frames = target_embed_frames.min(est);
    }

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
        .args([
            "-map", "0:v:0", "-f", "rawvideo", "-pix_fmt", "yuv420p", "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut reader_cmd);

    let vcodec_args = build_video_encode_args(&ffmpeg, &config.vcodec, resolved_crf);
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
            "-i",
            "pipe:0",
            "-i",
        ])
        .arg(cover_path)
        .args(["-map", "0:v:0", "-map", "1:a?"])
        .args(&vcodec_args)
        .args([
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-c:a",
            "copy",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(output_path)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut writer_cmd);

    let r_child = reader_cmd.spawn()?;
    let mut r_guard = ChildGuard::new(r_child, cancel);
    let w_child = writer_cmd.spawn()?;
    let mut w_guard = ChildGuard::new(w_child, cancel);

    let mut r_stdout = r_guard.child.stdout.take().expect("qim reader stdout");
    let mut r_stderr = r_guard.child.stderr.take().expect("qim reader stderr");
    let mut w_stdin = w_guard.child.stdin.take().expect("qim writer stdin");
    let mut w_stderr = w_guard.child.stderr.take().expect("qim writer stderr");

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
    let mut last_emit = Instant::now();
    let total_est = est_cover_frames.unwrap_or(target_embed_frames);
    let batch_size = (rayon::current_num_threads() * 2).clamp(4, 16);

    let emit_embed_progress = |fp: usize, last_emit_ref: &mut Instant| {
        if progress_cb.is_none() {
            return;
        }
        if last_emit_ref.elapsed().as_millis() >= 100 || fp == total_est {
            *last_emit_ref = Instant::now();
            let pct = 10.0 + 85.0 * (fp as f64 / total_est.max(1) as f64).min(1.0);
            let msg = if fp <= target_embed_frames {
                format!("Embedding QIM frame {fp}/{total_est}")
            } else {
                format!("Copying cover frame {fp}/{total_est}")
            };
            emit_progress(
                progress_cb,
                ProgressEvent {
                    phase: "embedding".to_string(),
                    message: msg,
                    percent: Some(round1(pct)),
                    frame: Some(fp),
                    total_frames: Some(total_est),
                    bytes_done: None,
                    total_bytes: None,
                    elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                    throughput_bytes_per_sec: None,
                },
            );
        }
    };

    let pipe_res: Result<()> = (|| {
        // Embed frames in parallel batches using rayon
        while frames_processed < target_embed_frames {
            check_cancel(cancel)?;
            let want = (target_embed_frames - frames_processed).min(batch_size);
            let mut batch: Vec<(Vec<u8>, usize)> = Vec::with_capacity(want);
            for i in 0..want {
                let mut raw_frame = vec![0u8; frame_size];
                let n = read_exact_or_eof(&mut r_stdout, &mut raw_frame)?;
                if n < frame_size {
                    break;
                }
                let idx = frames_processed + i;
                let pkt_idx = if profile.smooth {
                    (idx * unique_frames) / target_embed_frames
                } else {
                    idx % unique_frames
                };
                batch.push((raw_frame, pkt_idx));
            }
            if batch.is_empty() {
                break;
            }

            let modified_y: Vec<Vec<u8>> = batch
                .par_iter()
                .map(|(raw_frame, pkt_idx)| {
                    embed_bytes_in_y_plane(&raw_frame[..y_size], &packets[*pkt_idx], &geom, &plan)
                })
                .collect();

            for ((raw_frame, _), y_mod) in batch.iter().zip(modified_y.iter()) {
                check_cancel(cancel)?;
                w_stdin.write_all(y_mod)?;
                w_stdin.write_all(&raw_frame[y_size..])?;
                embedded_frames += 1;
                frames_processed += 1;
                emit_embed_progress(frames_processed, &mut last_emit);
            }
        }

        // Copy remaining pass-through cover frames verbatim
        let mut raw_frame = vec![0u8; frame_size];
        loop {
            check_cancel(cancel)?;
            let n = read_exact_or_eof(&mut r_stdout, &mut raw_frame)?;
            if n < frame_size {
                break;
            }
            w_stdin.write_all(&raw_frame)?;
            frames_processed += 1;
            emit_embed_progress(frames_processed, &mut last_emit);
        }
        w_stdin.flush()?;
        Ok(())
    })();

    drop(w_stdin);
    drop(r_stdout);
    r_guard.terminate_and_wait();
    if pipe_res.is_err() {
        w_guard.terminate_and_wait();
    }
    let w_status = w_guard.wait()?;
    let _ = r_err_t.join();
    let w_err_bytes = w_err_t.join().unwrap_or_default();

    check_cancel(cancel)?;
    if let Err(e) = pipe_res {
        let w_msg = String::from_utf8_lossy(&w_err_bytes).trim().to_string();
        return Err(CoreError::ProcessFailed(format!(
            "Perceptual QIM embed failed: {e}\n{w_msg}"
        )));
    }
    if !w_status.success() {
        let w_msg = String::from_utf8_lossy(&w_err_bytes).trim().to_string();
        return Err(CoreError::ProcessFailed(format!(
            "ffmpeg QIM encode exited with code {}: {w_msg}",
            w_status.code().unwrap_or(-1)
        )));
    }
    if frames_processed < unique_frames {
        let _ = fs::remove_file(output_path);
        return Err(CoreError::InvalidInput(format!(
            "Cover video ended after {frames_processed} frames, but payload needed {unique_frames} frames."
        )));
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = frames_processed as f64 / f64::from(fps.max(1));
    let net_bps = (geom.payload_cap * fps as usize * 8) as f64;
    let actual_repeats = (embedded_frames / unique_frames).max(1);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "Perceptual embedding complete."),
    );

    let mut out_cfg = preset_config(profile.name).unwrap_or_else(|_| config.clone());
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
        stego_mode: Some(profile.name.to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: None,
        sei_bytes: None,
        unique_payload_frames: Some(unique_frames),
        embedded_frames: Some(embedded_frames),
        repeats: Some(actual_repeats),
        crf: Some(resolved_crf),
    })
}

fn stream_info_perceptual(info: &BasicProbeInfo, geom: &StegoFrameGeometry) -> StreamInfo {
    let prof = geom.profile;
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
        sample_rate: info.sample_rate,
        channels: info.channels,
        pcm_fmt: format!(
            "{}-{}x{}-{}b/d{}/rs{}",
            if prof.smooth { "smooth-qim" } else { "qim" },
            prof.block_size,
            prof.block_size,
            prof.bits_per_block,
            prof.qim_delta,
            prof.rs_nsym
        ),
        acodec: Some(info.acodec.clone()),
        v_frame_bytes: geom.payload_cap as u64,
        a_frame_bytes: 0,
    }
}

fn open_perceptual_y_reader<'a>(
    ffmpeg: &Path,
    video_path: &Path,
    cancel: Option<&'a CancelToken>,
) -> Result<(ChildGuard<'a>, ChildStdout, thread::JoinHandle<()>)> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error"])
        .args(build_hwaccel_decode_args(ffmpeg))
        .arg("-i")
        .arg(video_path)
        .args([
            "-map",
            "0:v:0",
            "-vf",
            "extractplanes=y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let stdout = guard.child.stdout.take().expect("qim y stdout");
    let mut stderr = guard.child.stderr.take().expect("qim y stderr");
    let err_t = thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink);
    });
    Ok((guard, stdout, err_t))
}

type DetectedPerceptualStream<'a> = (
    StegoFrameGeometry,
    BlockPlan,
    StegoFramePacket,
    BasicProbeInfo,
    ChildGuard<'a>,
    ChildStdout,
    thread::JoinHandle<()>,
);

fn open_and_detect_perceptual<'a>(
    video_path: &Path,
    channel_seed: &[u8; 32],
    max_probe_frames: usize,
    stream_info: Option<BasicProbeInfo>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    cancel: Option<&'a CancelToken>,
) -> Result<DetectedPerceptualStream<'a>> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    let width = info.width;
    let height = info.height;

    let candidates: Vec<(StegoFrameGeometry, BlockPlan)> = PROFILE_ORDER
        .iter()
        .map(|p| p.for_dims(width, height))
        .filter(|g| g.num_codewords >= 1 && g.payload_cap > 0)
        .map(|g| {
            let plan = build_block_plan(&g, channel_seed);
            (g, plan)
        })
        .collect();

    if candidates.is_empty() {
        return Err(CoreError::Format(format!(
            "Video dimensions {width}x{height} are too small for perceptual QIM"
        )));
    }

    let y_size = (width as usize) * (height as usize);
    let (mut guard, mut stdout, err_t) = open_perceptual_y_reader(&ffmpeg, video_path, cancel)?;
    let mut y_plane = vec![0u8; y_size];
    let mut smooth_rings: HashMap<u8, VecDeque<Vec<f64>>> = HashMap::new();

    for _ in 0..max_probe_frames {
        if check_cancel(cancel).is_err() {
            drop(stdout);
            guard.terminate_and_wait();
            let _ = err_t.join();
            return Err(CoreError::Cancelled);
        }
        let n = read_exact_or_eof(&mut stdout, &mut y_plane)?;
        if n < y_size {
            break;
        }
        for (geom, plan) in &candidates {
            if geom.profile.smooth {
                let phases = extract_phases_smooth_from_y_plane(&y_plane, geom, plan);
                let raw_bytes = phases_to_bytes(&phases, geom.rs_total_bytes);
                if let Ok(pkt) = decode_stego_packet(&raw_bytes, geom) {
                    return Ok((*geom, plan.clone(), pkt, info, guard, stdout, err_t));
                }
                let ring = smooth_rings
                    .entry(geom.profile.profile_id)
                    .or_insert_with(|| VecDeque::with_capacity(3));
                if ring.len() == 3 {
                    ring.pop_front();
                }
                ring.push_back(phases);
                let len = ring.len();
                for k in [2usize, 3usize] {
                    if len >= k {
                        let refs: Vec<&[f64]> =
                            ring.iter().skip(len - k).map(Vec::as_slice).collect();
                        let comb = soft_combine_phases_to_bytes(&refs, geom.rs_total_bytes);
                        if let Ok(pkt) = decode_stego_packet(&comb, geom) {
                            return Ok((*geom, plan.clone(), pkt, info, guard, stdout, err_t));
                        }
                    }
                }
            } else {
                let raw_bytes = extract_bytes_from_y_plane(&y_plane, geom, plan);
                if let Ok(pkt) = decode_stego_packet(&raw_bytes, geom) {
                    return Ok((*geom, plan.clone(), pkt, info, guard, stdout, err_t));
                }
            }
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    check_cancel(cancel)?;

    let has_secret = password.is_some_and(|p| !p.is_empty()) || keyfile.is_some();
    let hint = if !has_secret {
        " (if it was encrypted with a passphrase or keyfile, provide --password or --keyfile)"
    } else {
        ""
    };
    Err(CoreError::Format(format!(
        "No valid VideoEncode perceptual QIM payload detected in {}{hint}",
        video_path.display()
    )))
}

#[allow(clippy::type_complexity)]
fn collect_perceptual_blob(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<(
    Vec<u8>,
    StegoFrameGeometry,
    BasicProbeInfo,
    usize,
    usize,
    usize,
)> {
    let channel_seed = derive_channel_seed(password, keyfile)?;
    let (geom, plan, first_pkt, info, mut guard, mut stdout, err_t) = open_and_detect_perceptual(
        video_path,
        &channel_seed,
        12,
        stream_info,
        password,
        keyfile,
        cancel,
    )?;

    let expected_total = first_pkt.total_frames as usize;
    let mut packets: HashMap<u32, Vec<u8>> = HashMap::with_capacity(expected_total);
    packets.insert(first_pkt.frame_idx, first_pkt.payload);
    let mut rs_corrected = first_pkt.rs_corrected_bytes;
    let mut dupes_skipped = 0usize;
    let mut corrupt_skipped = 0usize;

    let collect_res: Result<()> = (|| {
        if packets.len() < expected_total {
            let y_size = (info.width as usize) * (info.height as usize);
            let mut y_plane = vec![0u8; y_size];
            let mut last_emit = Instant::now();
            let mut smooth_ring: VecDeque<Vec<f64>> = VecDeque::with_capacity(3);
            let is_smooth = geom.profile.smooth;
            while packets.len() < expected_total {
                check_cancel(cancel)?;
                let n = read_exact_or_eof(&mut stdout, &mut y_plane)?;
                if n < y_size {
                    break;
                }
                let pkt = if is_smooth {
                    let phases = extract_phases_smooth_from_y_plane(&y_plane, &geom, &plan);
                    let raw_bytes = phases_to_bytes(&phases, geom.rs_total_bytes);
                    if let Ok(p) = decode_stego_packet(&raw_bytes, &geom) {
                        smooth_ring.clear();
                        p
                    } else {
                        if smooth_ring.len() == 3 {
                            smooth_ring.pop_front();
                        }
                        smooth_ring.push_back(phases);
                        let len = smooth_ring.len();
                        let mut found = None;
                        for k in [2usize, 3usize] {
                            if len >= k {
                                let refs: Vec<&[f64]> = smooth_ring
                                    .iter()
                                    .skip(len - k)
                                    .map(Vec::as_slice)
                                    .collect();
                                let comb = soft_combine_phases_to_bytes(&refs, geom.rs_total_bytes);
                                if let Ok(p) = decode_stego_packet(&comb, &geom) {
                                    smooth_ring.clear();
                                    found = Some(p);
                                    break;
                                }
                            }
                        }
                        match found {
                            Some(p) => p,
                            None => {
                                corrupt_skipped += 1;
                                continue;
                            }
                        }
                    }
                } else {
                    let raw_bytes = extract_bytes_from_y_plane(&y_plane, &geom, &plan);
                    match decode_stego_packet(&raw_bytes, &geom) {
                        Ok(p) => p,
                        Err(_) => {
                            corrupt_skipped += 1;
                            continue;
                        }
                    }
                };
                if pkt.total_frames as usize != expected_total {
                    corrupt_skipped += 1;
                    continue;
                }
                if packets.contains_key(&pkt.frame_idx) {
                    dupes_skipped += 1;
                    continue;
                }
                rs_corrected += pkt.rs_corrected_bytes;
                packets.insert(pkt.frame_idx, pkt.payload);
                if progress_cb.is_some()
                    && (last_emit.elapsed().as_millis() >= 100 || packets.len() >= expected_total)
                {
                    last_emit = Instant::now();
                    let pct = 10.0 + 82.0 * (packets.len() as f64 / expected_total as f64);
                    emit_progress(
                        progress_cb,
                        ProgressEvent {
                            phase: "decoding".to_string(),
                            message: format!(
                                "Decoded QIM frame {}/{}",
                                packets.len(),
                                expected_total
                            ),
                            percent: Some(round1(pct)),
                            frame: Some(packets.len()),
                            total_frames: Some(expected_total),
                            bytes_done: None,
                            total_bytes: None,
                            elapsed_sec: None,
                            throughput_bytes_per_sec: None,
                        },
                    );
                }
            }
        }
        Ok(())
    })();

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();

    check_cancel(cancel)?;
    collect_res?;

    if packets.len() != expected_total {
        return Err(CoreError::Format(format!(
            "Incomplete perceptual stego payload: recovered {}/{expected_total} unique frames (corrupt skipped: {corrupt_skipped})",
            packets.len()
        )));
    }

    let mut blob = Vec::new();
    for i in 0..expected_total as u32 {
        blob.extend_from_slice(&packets[&i]);
    }
    Ok((
        blob,
        geom,
        info,
        rs_corrected,
        dupes_skipped,
        corrupt_skipped,
    ))
}

pub fn inspect_perceptual_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let (blob, geom, info, _rs_fixed, _dupes, _corrupt) =
        collect_perceptual_blob(video_path, password, keyfile, stream_info, cancel, None)?;
    let env = unpack_envelope(&blob, password, keyfile)?;
    let stream = stream_info_perceptual(&info, &geom);
    Ok(InspectResult {
        header: HeaderInfo {
            version: 1,
            flags: u16::from(env.flags),
            file_size: env.orig_size,
            v_frame_bytes: stream.v_frame_bytes,
            a_frame_bytes: 0,
            sha256_hex: env.sha256_hex(),
            filename: env.filename.clone(),
            header_len: 0,
        },
        stream,
        stego_mode: Some(geom.profile.name.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_perceptual_video(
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
    let (blob, geom, info, rs_fixed, dupes, corrupt) = collect_perceptual_blob(
        video_path,
        password,
        keyfile,
        stream_info,
        cancel,
        progress_cb,
    )?;

    emit_progress(
        progress_cb,
        ProgressEvent::simple(
            "verifying",
            95.0,
            "Decrypting, decompressing, and verifying SHA-256...",
        ),
    );
    let env = unpack_envelope(&blob, password, keyfile)?;
    let default_name = if env.is_text {
        "message.txt"
    } else {
        "extracted.bin"
    };
    let safe_name = sanitize_output_filename(&env.filename, default_name);
    let dest = match output_path {
        None => std::env::current_dir()?.join(&safe_name),
        Some(cand) => {
            if cand.is_dir() {
                cand.join(&safe_name)
            } else {
                cand.to_path_buf()
            }
        }
    };

    atomic_write_bytes(&dest, &env.payload, force)?;
    let elapsed = t0.elapsed().as_secs_f64();
    let frames_read = if geom.payload_cap > 0 {
        blob.len().div_ceil(geom.payload_cap).max(1)
    } else {
        0
    };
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
        frames_read,
        elapsed_sec: elapsed,
        filename: safe_name,
        stream: stream_info_perceptual(&info, &geom),
        rs_corrected_bytes: Some(rs_fixed),
        duplicate_frames_skipped: Some(dupes),
        corrupt_frames_skipped: Some(corrupt),
        stego_mode: Some(geom.profile.name.to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

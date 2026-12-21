use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use crc32fast::Hasher as Crc32;
use tempfile::NamedTempFile;

use crate::error::{CoreError, Result};
use crate::presets::preset_config;
use crate::progress::{
    check_cancel, emit_progress, round1, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::raw_codec::{
    probe_basic_video, BasicProbeInfo, DecodeResult, EncodeResult, HeaderInfo, InspectResult,
    StreamInfo,
};
use crate::stego_envelope::{
    atomic_write_bytes, pack_envelope, sanitize_output_filename, unpack_envelope,
};
use crate::tools::{configure_hidden, require_tool};

pub const SEI_UUID: &[u8; 16] = b"VENCSEI1\x9f\x07\x0c\xfc\x20\x26\x01\x00";
pub const SEI_CHUNK_MAGIC: &[u8; 4] = b"VSEI";
pub const SEI_CHUNK_HDR_SIZE: usize = 16;
pub const DEFAULT_CHUNK_SIZE: usize = 32768;
pub const MAX_CHUNK_SIZE: usize = 65536;

fn is_container_box(btype: &[u8; 4]) -> bool {
    matches!(
        btype,
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"dinf" | b"udta"
    )
}

fn is_supported_vcodec(codec: &str) -> bool {
    matches!(codec, "h264" | "hevc")
}

pub fn add_epb(rbsp: &[u8]) -> Vec<u8> {
    let n = rbsp.len();
    let mut out = Vec::with_capacity(n + 8);
    let mut pos = 0usize;
    while pos < n {
        if let Some(rel) = rbsp[pos..].windows(2).position(|w| w == [0, 0]) {
            let idx = pos + rel;
            if idx + 2 >= n {
                out.extend_from_slice(&rbsp[pos..]);
                break;
            }
            if rbsp[idx + 2] <= 3 {
                out.extend_from_slice(&rbsp[pos..idx + 2]);
                out.push(3);
                pos = idx + 2;
            } else {
                out.extend_from_slice(&rbsp[pos..idx + 3]);
                pos = idx + 3;
            }
        } else {
            out.extend_from_slice(&rbsp[pos..]);
            break;
        }
    }
    out
}

pub fn remove_epb(ebsp: &[u8]) -> Vec<u8> {
    let n = ebsp.len();
    let mut out = Vec::with_capacity(n);
    let mut pos = 0usize;
    while pos < n {
        if let Some(rel) = ebsp[pos..].windows(3).position(|w| w == [0, 0, 3]) {
            let idx = pos + rel;
            if idx + 3 < n && ebsp[idx + 3] <= 3 {
                out.extend_from_slice(&ebsp[pos..idx + 2]);
                pos = idx + 3;
            } else {
                out.extend_from_slice(&ebsp[pos..idx + 3]);
                pos = idx + 3;
            }
        } else {
            out.extend_from_slice(&ebsp[pos..]);
            break;
        }
    }
    out
}

fn encode_sei_int(value: usize) -> Vec<u8> {
    let q = value / 255;
    let r = (value % 255) as u8;
    let mut out = vec![0xFFu8; q + 1];
    out[q] = r;
    out
}

pub fn build_sei_nalu(
    codec: &str,
    chunk_idx: u32,
    total_chunks: u32,
    chunk_data: &[u8],
) -> Result<Vec<u8>> {
    let mut crc = Crc32::new();
    crc.update(chunk_data);
    let crc_val = crc.finalize();

    let mut user_payload = Vec::with_capacity(16 + SEI_CHUNK_HDR_SIZE + chunk_data.len());
    user_payload.extend_from_slice(SEI_UUID);
    user_payload.extend_from_slice(SEI_CHUNK_MAGIC);
    user_payload.extend_from_slice(&chunk_idx.to_le_bytes());
    user_payload.extend_from_slice(&total_chunks.to_le_bytes());
    user_payload.extend_from_slice(&crc_val.to_le_bytes());
    user_payload.extend_from_slice(chunk_data);

    let size_bytes = encode_sei_int(user_payload.len());
    let mut rbsp = Vec::with_capacity(1 + size_bytes.len() + user_payload.len() + 1);
    rbsp.push(0x05);
    rbsp.extend_from_slice(&size_bytes);
    rbsp.extend_from_slice(&user_payload);
    rbsp.push(0x80);

    let ebsp = add_epb(&rbsp);
    match codec {
        "h264" => {
            let mut nalu = Vec::with_capacity(1 + ebsp.len());
            nalu.push(0x06);
            nalu.extend_from_slice(&ebsp);
            Ok(nalu)
        }
        "hevc" => {
            let mut nalu = Vec::with_capacity(2 + ebsp.len());
            nalu.push(0x4E);
            nalu.push(0x01);
            nalu.extend_from_slice(&ebsp);
            Ok(nalu)
        }
        _ => Err(CoreError::InvalidInput(format!(
            "Unsupported codec for SEI embedding: {codec:?}"
        ))),
    }
}

#[derive(Debug, Clone)]
struct MP4Box {
    box_type: [u8; 4],
    payload: Vec<u8>,
    children: Option<Vec<MP4Box>>,
    uuid: Option<[u8; 16]>,
}

impl MP4Box {
    fn serialize(&self) -> Vec<u8> {
        let body: Vec<u8> = match &self.children {
            Some(ch) => {
                let mut b = Vec::new();
                for c in ch {
                    b.extend_from_slice(&c.serialize());
                }
                b
            }
            None => self.payload.clone(),
        };

        let mut total = 8u64 + body.len() as u64;
        if &self.box_type == b"uuid" && self.uuid.is_some() {
            total += 16;
        }
        let mut out = Vec::with_capacity(total as usize + 8);
        if total <= u64::from(u32::MAX) {
            out.extend_from_slice(&(total as u32).to_be_bytes());
            out.extend_from_slice(&self.box_type);
        } else {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(&self.box_type);
            out.extend_from_slice(&(total + 8).to_be_bytes());
        }
        if &self.box_type == b"uuid" {
            if let Some(u) = self.uuid {
                out.extend_from_slice(&u);
            }
        }
        out.extend_from_slice(&body);
        out
    }

    fn find_child(&self, box_type: &[u8; 4]) -> Option<&MP4Box> {
        self.children
            .as_ref()?
            .iter()
            .find(|c| &c.box_type == box_type)
    }

    fn find_child_mut(&mut self, box_type: &[u8; 4]) -> Option<&mut MP4Box> {
        self.children
            .as_mut()?
            .iter_mut()
            .find(|c| &c.box_type == box_type)
    }
}

fn parse_boxes(data: &[u8]) -> Result<Vec<MP4Box>> {
    let mut boxes = Vec::new();
    let mut pos = 0usize;
    let end = data.len();
    while pos + 8 <= end {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as u64;
        let btype: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let mut hdr_len = 8usize;
        let size = if size32 == 1 {
            if pos + 16 > end {
                return Err(CoreError::Format(
                    "Truncated MP4 extended box header".to_string(),
                ));
            }
            hdr_len = 16;
            let size64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
            usize::try_from(size64).map_err(|_| {
                CoreError::Format("MP4 extended box size overflows usize".to_string())
            })?
        } else if size32 == 0 {
            end - pos
        } else {
            size32 as usize
        };

        let box_end = pos
            .checked_add(size)
            .ok_or_else(|| CoreError::Format("MP4 box offset overflow".to_string()))?;
        if size < hdr_len || box_end > end {
            return Err(CoreError::Format(format!(
                "Invalid MP4 box size {size} for {:?} at offset {pos}",
                std::str::from_utf8(&btype).unwrap_or("????")
            )));
        }

        let mut uuid_opt = None;
        if &btype == b"uuid" {
            if hdr_len + 16 > size {
                return Err(CoreError::Format("Truncated MP4 uuid box".to_string()));
            }
            let mut u = [0u8; 16];
            u.copy_from_slice(&data[pos + hdr_len..pos + hdr_len + 16]);
            uuid_opt = Some(u);
            hdr_len += 16;
        }

        let payload = &data[pos + hdr_len..box_end];
        if is_container_box(&btype) {
            boxes.push(MP4Box {
                box_type: btype,
                payload: Vec::new(),
                children: Some(parse_boxes(payload)?),
                uuid: None,
            });
        } else {
            boxes.push(MP4Box {
                box_type: btype,
                payload: payload.to_vec(),
                children: None,
                uuid: uuid_opt,
            });
        }
        pos = box_end;
    }
    Ok(boxes)
}

type TopLevelBoxEntry = ([u8; 4], u64, usize, u64);

fn scan_top_level_boxes(f: &mut File) -> Result<Vec<TopLevelBoxEntry>> {
    let file_len = f.seek(SeekFrom::End(0))?;
    let mut pos = 0u64;
    let mut out = Vec::new();
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        f.seek(SeekFrom::Start(pos))?;
        let avail = (file_len - pos).min(16) as usize;
        f.read_exact(&mut hdr[..avail])?;
        if avail < 8 {
            break;
        }
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap()) as u64;
        let btype: [u8; 4] = hdr[4..8].try_into().unwrap();
        let mut hdr_len = 8usize;
        let size = if size32 == 1 {
            if avail < 16 {
                return Err(CoreError::Format(
                    "Truncated MP4 extended header".to_string(),
                ));
            }
            hdr_len = 16;
            u64::from_be_bytes(hdr[8..16].try_into().unwrap())
        } else if size32 == 0 {
            file_len - pos
        } else {
            size32
        };

        let box_end = pos
            .checked_add(size)
            .ok_or_else(|| CoreError::Format("Top-level MP4 box offset overflow".to_string()))?;
        if size < hdr_len as u64 || box_end > file_len {
            return Err(CoreError::Format(format!(
                "Invalid top-level MP4 box {:?} size={size} at {pos}",
                std::str::from_utf8(&btype).unwrap_or("????")
            )));
        }
        out.push((btype, pos, hdr_len, size));
        pos = box_end;
    }
    Ok(out)
}

fn read_nal_length_size(stsd_box: &MP4Box) -> usize {
    let payload = &stsd_box.payload;
    if payload.len() < 8 {
        return 4;
    }
    let entry_count = u32::from_be_bytes(payload[4..8].try_into().unwrap()) as usize;
    let mut pos = 8usize;
    for _ in 0..entry_count {
        if pos + 8 > payload.len() {
            break;
        }
        let entry_size = u32::from_be_bytes(payload[pos..pos + 4].try_into().unwrap()) as usize;
        let entry_type: [u8; 4] = payload[pos + 4..pos + 8].try_into().unwrap();
        let entry_end = pos + entry_size;
        if entry_size < 8 || entry_end > payload.len() {
            break;
        }
        if matches!(&entry_type, b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"encv") {
            let mut sub_pos = pos + 8 + 78;
            while sub_pos + 8 <= entry_end {
                let sub_size =
                    u32::from_be_bytes(payload[sub_pos..sub_pos + 4].try_into().unwrap()) as usize;
                let sub_type: [u8; 4] = payload[sub_pos + 4..sub_pos + 8].try_into().unwrap();
                if sub_size < 8 || sub_pos + sub_size > entry_end {
                    break;
                }
                let cfg = &payload[sub_pos + 8..sub_pos + sub_size];
                if &sub_type == b"avcC" && cfg.len() >= 5 {
                    return ((cfg[4] & 0x03) + 1) as usize;
                }
                if &sub_type == b"hvcC" && cfg.len() >= 22 {
                    return ((cfg[21] & 0x03) + 1) as usize;
                }
                sub_pos += sub_size;
            }
        }
        pos = entry_end;
    }
    4
}

struct TrackLayout {
    is_video: bool,
    sample_sizes: Vec<u32>,
    chunk_offsets: Vec<u64>,
    chunk_sample_counts: Vec<u32>,
    use_co64: bool,
    new_chunk_offsets: Vec<u64>,
}

fn parse_track_layout(trak: &MP4Box) -> Result<Option<TrackLayout>> {
    let Some(mdia) = trak.find_child(b"mdia") else {
        return Ok(None);
    };
    let hdlr = mdia.find_child(b"hdlr");
    let is_video = hdlr.is_some_and(|h| h.payload.len() >= 12 && &h.payload[8..12] == b"vide");
    let Some(minf) = mdia.find_child(b"minf") else {
        return Ok(None);
    };
    let Some(stbl) = minf.find_child(b"stbl") else {
        return Ok(None);
    };
    let Some(stsz) = stbl.find_child(b"stsz") else {
        return Ok(None);
    };
    let Some(stsc) = stbl.find_child(b"stsc") else {
        return Ok(None);
    };
    let stco = stbl.find_child(b"stco");
    let co64 = stbl.find_child(b"co64");
    if stco.is_none() && co64.is_none() {
        return Ok(None);
    }

    if stsz.payload.len() < 12 {
        return Err(CoreError::Format("Truncated stsz box".to_string()));
    }
    let uniform_size = u32::from_be_bytes(stsz.payload[4..8].try_into().unwrap());
    let sample_count = u32::from_be_bytes(stsz.payload[8..12].try_into().unwrap()) as usize;
    let sample_sizes = if uniform_size != 0 {
        if sample_count > 100_000_000 {
            return Err(CoreError::Format(format!(
                "Unreasonable stsz uniform sample_count {sample_count}"
            )));
        }
        vec![uniform_size; sample_count]
    } else {
        let needed = sample_count
            .checked_mul(4)
            .and_then(|n| 12usize.checked_add(n))
            .ok_or_else(|| CoreError::Format("stsz sample_count overflow".to_string()))?;
        if stsz.payload.len() < needed {
            return Err(CoreError::Format("Truncated stsz entries".to_string()));
        }
        (0..sample_count)
            .map(|i| {
                let off = 12 + i * 4;
                u32::from_be_bytes(stsz.payload[off..off + 4].try_into().unwrap())
            })
            .collect()
    };

    let (use_co64, chunk_offsets) = if let Some(b) = stco {
        if b.payload.len() < 8 {
            return Err(CoreError::Format("Truncated stco box".to_string()));
        }
        let cnt = u32::from_be_bytes(b.payload[4..8].try_into().unwrap()) as usize;
        let needed = cnt
            .checked_mul(4)
            .and_then(|n| 8usize.checked_add(n))
            .ok_or_else(|| CoreError::Format("stco entry count overflow".to_string()))?;
        if b.payload.len() < needed {
            return Err(CoreError::Format("Truncated stco entries".to_string()));
        }
        let offsets = (0..cnt)
            .map(|i| {
                let off = 8 + i * 4;
                u64::from(u32::from_be_bytes(
                    b.payload[off..off + 4].try_into().unwrap(),
                ))
            })
            .collect();
        (false, offsets)
    } else {
        let b = co64.unwrap();
        if b.payload.len() < 8 {
            return Err(CoreError::Format("Truncated co64 box".to_string()));
        }
        let cnt = u32::from_be_bytes(b.payload[4..8].try_into().unwrap()) as usize;
        let needed = cnt
            .checked_mul(8)
            .and_then(|n| 8usize.checked_add(n))
            .ok_or_else(|| CoreError::Format("co64 entry count overflow".to_string()))?;
        if b.payload.len() < needed {
            return Err(CoreError::Format("Truncated co64 entries".to_string()));
        }
        let offsets: Vec<u64> = (0..cnt)
            .map(|i| {
                let off = 8 + i * 8;
                u64::from_be_bytes(b.payload[off..off + 8].try_into().unwrap())
            })
            .collect();
        (true, offsets)
    };

    let chunk_count = chunk_offsets.len();
    if stsc.payload.len() < 8 {
        return Err(CoreError::Format("Truncated stsc box".to_string()));
    }
    let stsc_count = u32::from_be_bytes(stsc.payload[4..8].try_into().unwrap()) as usize;
    let stsc_needed = stsc_count
        .checked_mul(12)
        .and_then(|n| 8usize.checked_add(n))
        .ok_or_else(|| CoreError::Format("stsc entry count overflow".to_string()))?;
    if stsc.payload.len() < stsc_needed {
        return Err(CoreError::Format("Truncated stsc entries".to_string()));
    }
    let entries: Vec<(usize, u32)> = (0..stsc_count)
        .map(|i| {
            let off = 8 + i * 12;
            let first = u32::from_be_bytes(stsc.payload[off..off + 4].try_into().unwrap()) as usize;
            let spc = u32::from_be_bytes(stsc.payload[off + 4..off + 8].try_into().unwrap());
            (first, spc)
        })
        .collect();

    let mut chunk_sample_counts = vec![0u32; chunk_count];
    for idx in 0..entries.len() {
        let (first_chunk, samples_per_chunk) = entries[idx];
        if first_chunk == 0 {
            return Err(CoreError::Format(
                "Invalid MP4 stsc entry with first_chunk == 0".to_string(),
            ));
        }
        let start_c = first_chunk - 1;
        let end_c = if idx + 1 < entries.len() {
            entries[idx + 1].0.saturating_sub(1)
        } else {
            chunk_count
        };
        for item in chunk_sample_counts
            .iter_mut()
            .take(end_c.min(chunk_count))
            .skip(start_c)
        {
            *item = samples_per_chunk;
        }
    }

    let mut total_mapped: usize = 0;
    for &sc in &chunk_sample_counts {
        total_mapped = total_mapped
            .checked_add(sc as usize)
            .ok_or_else(|| CoreError::Format("MP4 stsc sample count overflow".to_string()))?;
    }
    if total_mapped > sample_sizes.len() {
        return Err(CoreError::Format(format!(
            "MP4 stsc maps {total_mapped} samples, exceeding stsz sample count {}",
            sample_sizes.len()
        )));
    }

    Ok(Some(TrackLayout {
        is_video,
        sample_sizes,
        chunk_offsets,
        chunk_sample_counts,
        use_co64,
        new_chunk_offsets: vec![0; chunk_count],
    }))
}

fn set_offset_box(stbl: &mut MP4Box, offsets: &[u64], use_co64: bool) {
    let mut payload = Vec::with_capacity(8 + offsets.len() * if use_co64 { 8 } else { 4 });
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
    if use_co64 {
        for &o in offsets {
            payload.extend_from_slice(&o.to_be_bytes());
        }
    } else {
        for &o in offsets {
            payload.extend_from_slice(&(o as u32).to_be_bytes());
        }
    }
    let new_box = MP4Box {
        box_type: if use_co64 { *b"co64" } else { *b"stco" },
        payload,
        children: None,
        uuid: None,
    };
    if let Some(children) = &mut stbl.children {
        for child in children.iter_mut() {
            if &child.box_type == b"stco" || &child.box_type == b"co64" {
                *child = new_box;
                return;
            }
        }
        children.push(new_box);
    }
}

fn set_stsz_box(stbl: &mut MP4Box, sample_sizes: &[u32]) {
    let mut payload = Vec::with_capacity(12 + sample_sizes.len() * 4);
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.extend_from_slice(&(sample_sizes.len() as u32).to_be_bytes());
    for &s in sample_sizes {
        payload.extend_from_slice(&s.to_be_bytes());
    }
    let new_box = MP4Box {
        box_type: *b"stsz",
        payload,
        children: None,
        uuid: None,
    };
    if let Some(children) = &mut stbl.children {
        for child in children.iter_mut() {
            if &child.box_type == b"stsz" {
                *child = new_box;
                return;
            }
        }
    }
}

fn find_trak_stbl_mut(trak: &mut MP4Box) -> Option<&mut MP4Box> {
    trak.find_child_mut(b"mdia")?
        .find_child_mut(b"minf")?
        .find_child_mut(b"stbl")
}

fn find_trak_stsd(trak: &MP4Box) -> Option<&MP4Box> {
    trak.find_child(b"mdia")?
        .find_child(b"minf")?
        .find_child(b"stbl")?
        .find_child(b"stsd")
}

struct PatchStats {
    video_samples: usize,
    sei_chunks: usize,
    sei_bytes: usize,
}

fn inject_sei_into_mp4(
    mp4_in: &Path,
    mp4_out: &Path,
    codec: &str,
    chunks: &[Vec<u8>],
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<PatchStats> {
    let mut src = File::open(mp4_in)?;
    let file_len = src.seek(SeekFrom::End(0))?;
    src.seek(SeekFrom::Start(0))?;
    let top_boxes = scan_top_level_boxes(&mut src)?;
    let moov_entry = top_boxes
        .iter()
        .find(|b| &b.0 == b"moov")
        .copied()
        .ok_or_else(|| CoreError::Format("MP4 file is missing a 'moov' box".to_string()))?;

    let mut prefix_bytes = Vec::new();
    for &(btype, offset, _hdr_len, size) in &top_boxes {
        if &btype == b"ftyp" {
            let sz = usize::try_from(size)
                .map_err(|_| CoreError::Format("MP4 ftyp box size overflows usize".to_string()))?;
            src.seek(SeekFrom::Start(offset))?;
            let mut buf = vec![0u8; sz];
            src.read_exact(&mut buf)?;
            prefix_bytes.extend_from_slice(&buf);
        }
    }

    let (_btype, moov_off, moov_hdr, moov_size) = moov_entry;
    let moov_payload_len = usize::try_from(moov_size - moov_hdr as u64)
        .map_err(|_| CoreError::Format("MP4 moov box size overflows usize".to_string()))?;
    src.seek(SeekFrom::Start(moov_off + moov_hdr as u64))?;
    let mut moov_raw = vec![0u8; moov_payload_len];
    src.read_exact(&mut moov_raw)?;
    let mut moov_box = MP4Box {
        box_type: *b"moov",
        payload: Vec::new(),
        children: Some(parse_boxes(&moov_raw)?),
        uuid: None,
    };

    // Map track layouts back to their child index inside moov_box.children
    let moov_children = moov_box.children.as_mut().unwrap();
    let mut trak_child_indices: Vec<usize> = Vec::new();
    let mut tracks: Vec<TrackLayout> = Vec::new();
    let mut video_track_idx: Option<usize> = None;

    for (ci, child) in moov_children.iter().enumerate() {
        if &child.box_type == b"trak" {
            if let Some(layout) = parse_track_layout(child)? {
                let ti = tracks.len();
                if layout.is_video && video_track_idx.is_none() {
                    video_track_idx = Some(ti);
                }
                tracks.push(layout);
                trak_child_indices.push(ci);
            }
        }
    }

    let video_track_idx = video_track_idx.ok_or_else(|| {
        CoreError::Format("No supported video track table found in MP4".to_string())
    })?;
    let num_video_samples = tracks[video_track_idx].sample_sizes.len();
    if num_video_samples == 0 {
        return Err(CoreError::Format(
            "Cover video contains 0 video samples".to_string(),
        ));
    }

    let stsd = find_trak_stsd(&moov_children[trak_child_indices[video_track_idx]])
        .ok_or_else(|| CoreError::Format("Video track missing 'stsd' box".to_string()))?;
    let mut nal_len_size = read_nal_length_size(stsd);
    if !matches!(nal_len_size, 1 | 2 | 4) {
        nal_len_size = 4;
    }

    let total_chunks = chunks.len();
    let mut sample_prefixes: HashMap<usize, Vec<u8>> = HashMap::new();
    let mut sei_bytes_total = 0usize;

    for (ci, chunk_data) in chunks.iter().enumerate() {
        let nalu = build_sei_nalu(codec, ci as u32, total_chunks as u32, chunk_data)?;
        if nal_len_size == 1 && nalu.len() > 0xFF {
            return Err(CoreError::InvalidInput(
                "Cover video uses 1-byte NAL length prefix; too small for SEI chunk".to_string(),
            ));
        }
        if nal_len_size == 2 && nalu.len() > 0xFFFF {
            return Err(CoreError::InvalidInput(
                "Cover video uses 2-byte NAL length prefix; too small for SEI chunk".to_string(),
            ));
        }
        let len_be = (nalu.len() as u32).to_be_bytes();
        let target_sample = (ci * num_video_samples) / total_chunks;
        let entry = sample_prefixes.entry(target_sample).or_default();
        entry.extend_from_slice(&len_be[4 - nal_len_size..]);
        entry.extend_from_slice(&nalu);
        sei_bytes_total += nal_len_size + nalu.len();
    }

    // Build list of all chunks across all tracks sorted by original file offset
    let mut all_chunks: Vec<(u64, usize, usize, usize, usize)> = Vec::new();
    for (ti, tr) in tracks.iter().enumerate() {
        let mut s_cursor = 0usize;
        for (ci, (&off, &scount)) in tr
            .chunk_offsets
            .iter()
            .zip(tr.chunk_sample_counts.iter())
            .enumerate()
        {
            let scount_usize = scount as usize;
            let end_s = s_cursor
                .checked_add(scount_usize)
                .ok_or_else(|| CoreError::Format("MP4 chunk sample cursor overflow".to_string()))?;
            if end_s > tr.sample_sizes.len() {
                return Err(CoreError::Format(format!(
                    "MP4 stsc chunk {ci} maps samples {s_cursor}..{end_s}, exceeding stsz sample count {}",
                    tr.sample_sizes.len()
                )));
            }
            if off > file_len {
                return Err(CoreError::Format(format!(
                    "MP4 chunk {ci} offset {off} exceeds file length {file_len}"
                )));
            }
            all_chunks.push((off, ti, ci, s_cursor, scount_usize));
            s_cursor = end_s;
        }
    }
    all_chunks.sort_by_key(|item| item.0);

    let mut new_video_sizes = tracks[video_track_idx].sample_sizes.clone();
    let mut rel_cursor = 0u64;
    for &(_orig_off, ti, ci, first_s, scount) in &all_chunks {
        tracks[ti].new_chunk_offsets[ci] = rel_cursor;
        if ti == video_track_idx {
            for si in first_s..first_s + scount {
                let extra = sample_prefixes.get(&si).map_or(0, |v| v.len() as u32);
                let new_size = tracks[ti].sample_sizes[si]
                    .checked_add(extra)
                    .ok_or_else(|| CoreError::Format("MP4 sample size overflow".to_string()))?;
                new_video_sizes[si] = new_size;
                rel_cursor = rel_cursor
                    .checked_add(u64::from(new_size))
                    .ok_or_else(|| CoreError::Format("MP4 mdat size overflow".to_string()))?;
            }
        } else {
            for &sz in tracks[ti].sample_sizes.iter().skip(first_s).take(scount) {
                rel_cursor = rel_cursor
                    .checked_add(u64::from(sz))
                    .ok_or_else(|| CoreError::Format("MP4 mdat size overflow".to_string()))?;
            }
        }
    }

    let mdat_payload_size = rel_cursor;
    let mdat_hdr_size: u64 = if 8 + mdat_payload_size > u64::from(u32::MAX) {
        16
    } else {
        8
    };

    if let Some(stbl) = find_trak_stbl_mut(&mut moov_children[trak_child_indices[video_track_idx]])
    {
        set_stsz_box(stbl, &new_video_sizes);
    }

    let mut use_co64: Vec<bool> = tracks.iter().map(|tr| tr.use_co64).collect();
    for (ti, tr) in tracks.iter().enumerate() {
        if let Some(stbl) = find_trak_stbl_mut(&mut moov_children[trak_child_indices[ti]]) {
            set_offset_box(stbl, &tr.new_chunk_offsets, use_co64[ti]);
        }
    }

    let mut moov_bytes = Vec::new();
    for _ in 0..4 {
        moov_bytes = moov_box.serialize();
        let mdat_data_start = prefix_bytes.len() as u64 + moov_bytes.len() as u64 + mdat_hdr_size;
        let mut changed = false;
        let moov_children = moov_box.children.as_mut().unwrap();
        for (ti, tr) in tracks.iter().enumerate() {
            let abs_offsets: Vec<u64> = tr
                .new_chunk_offsets
                .iter()
                .map(|&r| mdat_data_start + r)
                .collect();
            let max_off = abs_offsets.iter().copied().max().unwrap_or(0);
            let need_64 = use_co64[ti] || max_off > u64::from(u32::MAX);
            if need_64 != use_co64[ti] {
                use_co64[ti] = need_64;
                changed = true;
            }
            if let Some(stbl) = find_trak_stbl_mut(&mut moov_children[trak_child_indices[ti]]) {
                set_offset_box(stbl, &abs_offsets, use_co64[ti]);
            }
        }
        if !changed {
            moov_bytes = moov_box.serialize();
            break;
        }
    }

    if let Some(parent) = mp4_out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let out_parent = mp4_out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(out_parent)?;

    {
        let mut dst = BufWriter::with_capacity(1024 * 1024, tmp.as_file_mut());
        dst.write_all(&prefix_bytes)?;
        dst.write_all(&moov_bytes)?;
        if mdat_hdr_size == 16 {
            dst.write_all(&1u32.to_be_bytes())?;
            dst.write_all(b"mdat")?;
            dst.write_all(&(16 + mdat_payload_size).to_be_bytes())?;
        } else {
            dst.write_all(&((8 + mdat_payload_size) as u32).to_be_bytes())?;
            dst.write_all(b"mdat")?;
        }

        let total_all = all_chunks.len();
        let mut last_emit = Instant::now();
        let mut scratch = Vec::new();

        for (idx, &(orig_off, ti, _ci, first_s, scount)) in all_chunks.iter().enumerate() {
            check_cancel(cancel)?;
            src.seek(SeekFrom::Start(orig_off))?;
            if ti == video_track_idx {
                let mut si = first_s;
                let end_s = first_s + scount;
                while si < end_s {
                    if let Some(prefix) = sample_prefixes.get(&si) {
                        dst.write_all(prefix)?;
                        let sz = tracks[ti].sample_sizes[si] as usize;
                        scratch.resize(sz, 0);
                        src.read_exact(&mut scratch).map_err(|_| {
                            CoreError::Format(format!(
                                "Truncated MP4 video sample {si} at offset {orig_off}"
                            ))
                        })?;
                        dst.write_all(&scratch)?;
                        si += 1;
                    } else {
                        let run_start = si;
                        let mut run_len = 0usize;
                        while si < end_s && !sample_prefixes.contains_key(&si) {
                            run_len += tracks[ti].sample_sizes[si] as usize;
                            si += 1;
                        }
                        scratch.resize(run_len, 0);
                        src.read_exact(&mut scratch).map_err(|_| {
                            CoreError::Format(format!(
                                "Truncated MP4 video samples {run_start}..{} at offset {orig_off}",
                                si - 1
                            ))
                        })?;
                        dst.write_all(&scratch)?;
                    }
                }
            } else {
                let chunk_bytes: usize = tracks[ti].sample_sizes[first_s..first_s + scount]
                    .iter()
                    .map(|&s| s as usize)
                    .sum();
                scratch.resize(chunk_bytes, 0);
                src.read_exact(&mut scratch).map_err(|_| {
                    CoreError::Format(format!("Truncated MP4 chunk at offset {orig_off}"))
                })?;
                dst.write_all(&scratch)?;
            }

            if progress_cb.is_some()
                && (last_emit.elapsed().as_millis() >= 100 || idx + 1 == total_all)
            {
                last_emit = Instant::now();
                let pct = 20.0 + 75.0 * ((idx + 1) as f64 / total_all.max(1) as f64);
                emit_progress(
                    progress_cb,
                    ProgressEvent {
                        phase: "embedding".to_string(),
                        message: format!("Injecting SEI NALUs ({}/{total_all} chunks)...", idx + 1),
                        percent: Some(round1(pct)),
                        frame: Some(idx + 1),
                        total_frames: Some(total_all),
                        bytes_done: None,
                        total_bytes: None,
                        elapsed_sec: None,
                        throughput_bytes_per_sec: None,
                    },
                );
            }
        }
        dst.flush()?;
    }

    drop(src);
    tmp.as_file().sync_all()?;
    tmp.persist(mp4_out).map_err(|e| CoreError::Io(e.error))?;

    Ok(PatchStats {
        video_samples: num_video_samples,
        sei_chunks: total_chunks,
        sei_bytes: sei_bytes_total,
    })
}

pub fn parse_sei_nalu_for_chunks(codec: &str, nalu: &[u8]) -> Vec<(u32, u32, Vec<u8>)> {
    let ebsp = match codec {
        "h264" => {
            if nalu.len() < 2 || (nalu[0] & 0x1F) != 6 {
                return Vec::new();
            }
            &nalu[1..]
        }
        "hevc" => {
            if nalu.len() < 3 || ((nalu[0] >> 1) & 0x3F) != 39 {
                return Vec::new();
            }
            &nalu[2..]
        }
        _ => return Vec::new(),
    };

    let rbsp = remove_epb(ebsp);
    let n = rbsp.len();
    let mut pos = 0usize;
    let mut found = Vec::new();
    let uuid_len = SEI_UUID.len();

    while pos < n {
        if pos == n - 1 && rbsp[pos] == 0x80 {
            break;
        }
        let mut payload_type = 0usize;
        while pos < n && rbsp[pos] == 0xFF {
            payload_type += 255;
            pos += 1;
        }
        if pos >= n {
            break;
        }
        payload_type += rbsp[pos] as usize;
        pos += 1;

        let mut payload_size = 0usize;
        while pos < n && rbsp[pos] == 0xFF {
            payload_size += 255;
            pos += 1;
        }
        if pos >= n {
            break;
        }
        payload_size += rbsp[pos] as usize;
        pos += 1;

        if pos + payload_size > n {
            break;
        }
        let body = &rbsp[pos..pos + payload_size];
        pos += payload_size;

        if payload_type == 5
            && payload_size >= uuid_len + SEI_CHUNK_HDR_SIZE
            && &body[..uuid_len] == SEI_UUID
        {
            let hdr = &body[uuid_len..uuid_len + SEI_CHUNK_HDR_SIZE];
            if &hdr[0..4] == SEI_CHUNK_MAGIC {
                let chunk_idx = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                let total_chunks = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
                let expected_crc = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
                if total_chunks > 0 && chunk_idx < total_chunks {
                    let chunk_data = &body[uuid_len + SEI_CHUNK_HDR_SIZE..];
                    let mut crc = Crc32::new();
                    crc.update(chunk_data);
                    if crc.finalize() == expected_crc {
                        found.push((chunk_idx, total_chunks, chunk_data.to_vec()));
                    }
                }
            }
        }
    }
    found
}

fn find_start_code(buf: &[u8], from: usize) -> Option<usize> {
    if buf.len() < from + 3 {
        return None;
    }
    buf[from..]
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|rel| from + rel)
}

fn is_sei_nalu_header(codec: &str, nalu: &[u8]) -> bool {
    match codec {
        "h264" => nalu.len() >= 2 && (nalu[0] & 0x1F) == 6,
        "hevc" => nalu.len() >= 3 && ((nalu[0] >> 1) & 0x3F) == 39,
        _ => true,
    }
}

fn extract_sei_blob(
    video_path: &Path,
    probe_only: bool,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<Option<(Vec<u8>, BasicProbeInfo, usize)>> {
    let ffmpeg = require_tool("ffmpeg")?;
    let info = match stream_info {
        Some(i) => i,
        None => probe_basic_video(video_path)?,
    };
    if !is_supported_vcodec(&info.vcodec) {
        return Ok(None);
    }

    let (bsf, out_fmt) = if info.vcodec == "h264" {
        ("h264_mp4toannexb", "h264")
    } else {
        ("hevc_mp4toannexb", "hevc")
    };

    let mut cmd = Command::new(&ffmpeg);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map", "0:v:0", "-c:v", "copy", "-bsf:v", bsf, "-f", out_fmt, "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let mut stdout = guard.child.stdout.take().expect("sei stdout");
    let mut stderr = guard.child.stderr.take().expect("sei stderr");
    let err_t = thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink);
    });

    let mut buf: Vec<u8> = Vec::new();
    let mut read_buf = vec![0u8; 1024 * 1024];
    let max_bytes = if probe_only {
        Some(8 * 1024 * 1024usize)
    } else {
        None
    };
    let mut total_read = 0usize;

    let mut chunks: HashMap<u32, Vec<u8>> = HashMap::new();
    let mut expected_total: Option<u32> = None;
    let mut found_any = false;
    let mut probe_matched = false;

    let mut process_nalu = |nalu: &[u8]| -> bool {
        if !is_sei_nalu_header(&info.vcodec, nalu) {
            return false;
        }
        for (c_idx, c_total, c_data) in parse_sei_nalu_for_chunks(&info.vcodec, nalu) {
            found_any = true;
            if probe_only {
                probe_matched = true;
                return true;
            }
            if expected_total.is_none() {
                expected_total = Some(c_total);
            } else if expected_total != Some(c_total) {
                continue;
            }
            if let std::collections::hash_map::Entry::Vacant(e) = chunks.entry(c_idx) {
                e.insert(c_data);
                let tot = expected_total.unwrap() as usize;
                let pct = 10.0 + 80.0 * (chunks.len() as f64 / tot as f64);
                emit_progress(
                    progress_cb,
                    ProgressEvent {
                        phase: "scanning".to_string(),
                        message: format!("Extracted SEI chunk {}/{tot}", chunks.len()),
                        percent: Some(round1(pct)),
                        frame: Some(chunks.len()),
                        total_frames: Some(tot),
                        bytes_done: None,
                        total_bytes: None,
                        elapsed_sec: None,
                        throughput_bytes_per_sec: None,
                    },
                );
            }
            if let Some(tot) = expected_total {
                if chunks.len() >= tot as usize {
                    return true;
                }
            }
        }
        false
    };

    let mut done = false;
    while !done {
        if check_cancel(cancel).is_err() {
            drop(stdout);
            guard.terminate_and_wait();
            let _ = err_t.join();
            return Err(CoreError::Cancelled);
        }
        let n = stdout.read(&mut read_buf)?;
        if n == 0 {
            break;
        }
        total_read += n;
        buf.extend_from_slice(&read_buf[..n]);

        let mut pos = 0usize;
        while let Some(idx3) = find_start_code(&buf, pos) {
            let sc_start = if idx3 > 0 && buf[idx3 - 1] == 0 {
                idx3 - 1
            } else {
                idx3
            };
            let sc_len = if sc_start != idx3 { 4 } else { 3 };
            let nal_start = sc_start + sc_len;
            if let Some(next3) = find_start_code(&buf, nal_start) {
                let next_start = if next3 > nal_start && buf[next3 - 1] == 0 {
                    next3 - 1
                } else {
                    next3
                };
                if process_nalu(&buf[nal_start..next_start]) {
                    done = true;
                    break;
                }
                pos = next_start;
            } else {
                buf.drain(..sc_start);
                pos = 0;
                break;
            }
        }
        if pos > 0 {
            buf.drain(..pos);
        }
        if !done {
            if let Some(limit) = max_bytes {
                if total_read >= limit {
                    break;
                }
            }
        }
    }

    if !done && !buf.is_empty() {
        if let Some(idx3) = find_start_code(&buf, 0) {
            let sc_start = if idx3 > 0 && buf[idx3 - 1] == 0 {
                idx3 - 1
            } else {
                idx3
            };
            let sc_len = if sc_start != idx3 { 4 } else { 3 };
            let nal_start = sc_start + sc_len;
            if nal_start < buf.len() {
                let _ = process_nalu(&buf[nal_start..]);
            }
        }
    }

    drop(stdout);
    guard.terminate_and_wait();
    let _ = err_t.join();
    check_cancel(cancel)?;

    if probe_only {
        return Ok(if probe_matched {
            Some((Vec::new(), info, 0))
        } else {
            None
        });
    }

    if !found_any || expected_total.is_none() {
        return Ok(None);
    }
    let tot = expected_total.unwrap() as usize;
    if chunks.len() != tot {
        return Err(CoreError::Format(format!(
            "Incomplete SEI payload: recovered {}/{tot} chunks (the video may have been truncated or re-encoded)",
            chunks.len()
        )));
    }

    let mut blob = Vec::new();
    for i in 0..tot as u32 {
        blob.extend_from_slice(&chunks[&i]);
    }
    Ok(Some((blob, info, tot)))
}

pub fn has_sei_payload(video_path: &Path, stream_info: Option<BasicProbeInfo>) -> bool {
    matches!(
        extract_sei_blob(video_path, true, stream_info, None, None),
        Ok(Some(_))
    )
}

#[allow(clippy::too_many_arguments)]
pub fn encode_sei_file(
    input_path: Option<&Path>,
    cover_path: &Path,
    output_path: &Path,
    text_data: Option<&str>,
    filename: Option<&str>,
    password: Option<&str>,
    keyfile: Option<&Path>,
    chunk_size: usize,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<EncodeResult> {
    if text_data.is_none() && input_path.is_none() {
        return Err(CoreError::InvalidInput(
            "Provide either an input file or text payload".to_string(),
        ));
    }
    if !(1024..=MAX_CHUNK_SIZE).contains(&chunk_size) {
        return Err(CoreError::InvalidInput(format!(
            "chunk_size must be in 1024..{MAX_CHUNK_SIZE}, got {chunk_size}"
        )));
    }

    let t0 = Instant::now();
    let info = probe_basic_video(cover_path)?;
    if !is_supported_vcodec(&info.vcodec) {
        return Err(CoreError::InvalidInput(format!(
            "SEI bitstream mode requires an H.264 or HEVC cover video, got {:?}. Use a perceptual preset (e.g. stego-balanced) instead.",
            info.vcodec
        )));
    }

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

    let chunks: Vec<Vec<u8>> = envelope_blob
        .chunks(chunk_size)
        .map(|c| c.to_vec())
        .collect();

    let container_lower = info.container.to_ascii_lowercase();
    let is_mp4_like = ["mp4", "mov", "m4a", "m4v"]
        .iter()
        .any(|ext| container_lower.contains(ext));

    let patch_stats = if is_mp4_like {
        inject_sei_into_mp4(
            cover_path,
            output_path,
            &info.vcodec,
            &chunks,
            cancel,
            progress_cb,
        )?
    } else {
        let ffmpeg = require_tool("ffmpeg")?;
        let td = tempfile::Builder::new().prefix("venc_sei_").tempdir()?;
        let remuxed = td.path().join("cover.mp4");
        emit_progress(
            progress_cb,
            ProgressEvent::simple(
                "remuxing",
                12.0,
                "Losslessly remuxing cover container to MP4...",
            ),
        );
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(cover_path)
            .args(["-c", "copy", "-movflags", "+faststart", "-y"])
            .arg(&remuxed)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        configure_hidden(&mut cmd);
        let child = cmd.spawn()?;
        let mut guard = ChildGuard::new(child, cancel);
        let mut stderr = guard.child.stderr.take().expect("remux stderr");
        let err_t = thread::spawn(move || {
            let mut b = Vec::new();
            let _ = stderr.read_to_end(&mut b);
            b
        });
        let status = guard.wait()?;
        let err_bytes = err_t.join().unwrap_or_default();
        check_cancel(cancel)?;
        if !status.success() {
            let msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
            return Err(CoreError::ProcessFailed(format!(
                "Failed to remux cover to MP4: {msg}"
            )));
        }
        inject_sei_into_mp4(
            &remuxed,
            output_path,
            &info.vcodec,
            &chunks,
            cancel,
            progress_cb,
        )?
    };

    let elapsed = t0.elapsed().as_secs_f64();
    let output_size = fs::metadata(output_path)?.len();
    let duration_sec = info
        .duration_sec
        .unwrap_or_else(|| patch_stats.video_samples as f64 / f64::from(info.fps.max(1)));
    let effective_bps = (raw_payload.len() as f64 * 8.0) / duration_sec.max(1e-6);

    emit_progress(
        progress_cb,
        ProgressEvent::simple("finalizing", 100.0, "SEI embedding complete."),
    );

    let cfg = preset_config("stego-sei")?;
    Ok(EncodeResult {
        input_path: in_display,
        output_path: output_path.to_string_lossy().into_owned(),
        cover_path: Some(cover_path.to_string_lossy().into_owned()),
        input_size: env_meta.original_size,
        output_size,
        sha256_hex: env_meta.sha256_hex,
        header_bytes: (env_meta.envelope_size - env_meta.stored_size) as usize,
        frames: patch_stats.video_samples as u64,
        duration_sec,
        video_payload_bytes: env_meta.envelope_size,
        audio_payload_bytes: 0,
        video_bps: effective_bps,
        audio_bps: 0.0,
        total_bps: effective_bps,
        elapsed_sec: elapsed,
        config: cfg,
        stego_mode: Some("stego-sei".to_string()),
        encrypted: Some(env_meta.encrypted),
        compression: Some(env_meta.compression),
        stored_size: Some(env_meta.stored_size),
        envelope_size: Some(env_meta.envelope_size),
        is_text: Some(env_meta.is_text),
        sei_chunks: Some(patch_stats.sei_chunks),
        sei_bytes: Some(patch_stats.sei_bytes),
        unique_payload_frames: None,
        embedded_frames: None,
        repeats: None,
        crf: None,
    })
}

fn stream_info_sei(info: &BasicProbeInfo) -> StreamInfo {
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
        pcm_fmt: "sei-bitstream".to_string(),
        acodec: Some(info.acodec.clone()),
        v_frame_bytes: 0,
        a_frame_bytes: 0,
    }
}

pub fn inspect_sei_video(
    video_path: &Path,
    password: Option<&str>,
    keyfile: Option<&Path>,
    stream_info: Option<BasicProbeInfo>,
    cancel: Option<&CancelToken>,
) -> Result<InspectResult> {
    let Some((blob, info, _chunks)) =
        extract_sei_blob(video_path, false, stream_info, cancel, None)?
    else {
        return Err(CoreError::Format(format!(
            "No VideoEncode SEI stego payload found in {}",
            video_path.display()
        )));
    };
    let env = unpack_envelope(&blob, password, keyfile)?;
    let stream = stream_info_sei(&info);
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
        stego_mode: Some("stego-sei".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn decode_sei_video(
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
    let Some((blob, info, sei_chunks)) =
        extract_sei_blob(video_path, false, stream_info, cancel, progress_cb)?
    else {
        return Err(CoreError::Format(format!(
            "No VideoEncode SEI stego payload found in {}",
            video_path.display()
        )));
    };

    emit_progress(
        progress_cb,
        ProgressEvent::simple(
            "verifying",
            94.0,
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
        frames_read: sei_chunks,
        elapsed_sec: elapsed,
        filename: safe_name,
        stream: stream_info_sei(&info),
        rs_corrected_bytes: None,
        duplicate_frames_skipped: None,
        corrupt_frames_skipped: None,
        stego_mode: Some("stego-sei".to_string()),
        encrypted: Some(env.is_encrypted),
        compression: Some(env.compression),
        stored_size: Some(env.stored_size),
        is_text: Some(env.is_text),
        text_preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_box(btype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(btype);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn test_malformed_mp4_size64_overflow_returns_format_err() {
        // 1. parse_boxes with extended 64-bit box size == u64::MAX (overflows pos + size)
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(b"free");
        data.extend_from_slice(&u64::MAX.to_be_bytes());
        let err = parse_boxes(&data).unwrap_err();
        assert!(matches!(err, CoreError::Format(_)), "got {err:?}");

        // 2. parse_boxes with extended 64-bit box size at non-zero pos overflowing usize
        let mut data2 = make_box(b"free", &[0u8; 4]);
        data2.extend_from_slice(&1u32.to_be_bytes());
        data2.extend_from_slice(b"free");
        data2.extend_from_slice(&(u64::MAX - 4).to_be_bytes());
        let err2 = parse_boxes(&data2).unwrap_err();
        assert!(matches!(err2, CoreError::Format(_)), "got {err2:?}");

        // 3. scan_top_level_boxes on file with extended 64-bit size == u64::MAX
        let dir = tempdir().unwrap();
        let bad_mp4 = dir.path().join("overflow.mp4");
        let mut f_data = make_box(b"ftyp", b"isom\x00\x00\x02\x00");
        f_data.extend_from_slice(&1u32.to_be_bytes());
        f_data.extend_from_slice(b"mdat");
        f_data.extend_from_slice(&(u64::MAX - 8).to_be_bytes());
        fs::write(&bad_mp4, &f_data).unwrap();
        let mut f = File::open(&bad_mp4).unwrap();
        let err3 = scan_top_level_boxes(&mut f).unwrap_err();
        assert!(matches!(err3, CoreError::Format(_)), "got {err3:?}");
    }

    #[test]
    fn test_malformed_mp4_stsc_exceeding_stsz_returns_format_err() {
        // Build a minimal MP4 where stsz has 1 sample, but stsc claims 5 samples in 1 chunk
        let mut hdlr_payload = vec![0u8; 12];
        hdlr_payload[8..12].copy_from_slice(b"vide");
        let hdlr = make_box(b"hdlr", &hdlr_payload);

        // stsz: version/flags(4)=0, uniform_size(4)=0, sample_count(4)=1, entry[0]=4
        let mut stsz_payload = Vec::new();
        stsz_payload.extend_from_slice(&0u32.to_be_bytes());
        stsz_payload.extend_from_slice(&0u32.to_be_bytes());
        stsz_payload.extend_from_slice(&1u32.to_be_bytes());
        stsz_payload.extend_from_slice(&4u32.to_be_bytes());
        let stsz = make_box(b"stsz", &stsz_payload);

        // stco: version/flags(4)=0, count(4)=1, offset[0]=0
        let mut stco_payload = Vec::new();
        stco_payload.extend_from_slice(&0u32.to_be_bytes());
        stco_payload.extend_from_slice(&1u32.to_be_bytes());
        stco_payload.extend_from_slice(&0u32.to_be_bytes());
        let stco = make_box(b"stco", &stco_payload);

        // stsc: version/flags(4)=0, count(4)=1, entry=(first_chunk=1, samples_per_chunk=5, sdi=1)
        let mut stsc_payload = Vec::new();
        stsc_payload.extend_from_slice(&0u32.to_be_bytes());
        stsc_payload.extend_from_slice(&1u32.to_be_bytes());
        stsc_payload.extend_from_slice(&1u32.to_be_bytes());
        stsc_payload.extend_from_slice(&5u32.to_be_bytes());
        stsc_payload.extend_from_slice(&1u32.to_be_bytes());
        let stsc = make_box(b"stsc", &stsc_payload);

        let stsd = make_box(b"stsd", &[0u8; 8]);
        let mut stbl_inner = Vec::new();
        stbl_inner.extend_from_slice(&stsd);
        stbl_inner.extend_from_slice(&stsz);
        stbl_inner.extend_from_slice(&stsc);
        stbl_inner.extend_from_slice(&stco);
        let stbl = make_box(b"stbl", &stbl_inner);
        let minf = make_box(b"minf", &stbl);
        let mut mdia_inner = Vec::new();
        mdia_inner.extend_from_slice(&hdlr);
        mdia_inner.extend_from_slice(&minf);
        let mdia = make_box(b"mdia", &mdia_inner);
        let trak = make_box(b"trak", &mdia);
        let moov = make_box(b"moov", &trak);

        // 1. Direct parse_track_layout test
        let parsed = parse_boxes(&moov).unwrap();
        let err = parse_track_layout(parsed[0].find_child(b"trak").unwrap())
            .err()
            .unwrap();
        assert!(matches!(err, CoreError::Format(_)), "got {err:?}");

        // 2. Full inject_sei_into_mp4 file test
        let dir = tempdir().unwrap();
        let in_mp4 = dir.path().join("bad_stsc.mp4");
        let out_mp4 = dir.path().join("out.mp4");
        let mut mp4_bytes = make_box(b"ftyp", b"isom\x00\x00\x02\x00");
        mp4_bytes.extend_from_slice(&moov);
        mp4_bytes.extend_from_slice(&make_box(b"mdat", &[0u8; 16]));
        fs::write(&in_mp4, &mp4_bytes).unwrap();

        let err2 = inject_sei_into_mp4(&in_mp4, &out_mp4, "h264", &[b"hello".to_vec()], None, None)
            .err()
            .unwrap();
        assert!(matches!(err2, CoreError::Format(_)), "got {err2:?}");
    }
}

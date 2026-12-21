# videoencode

Pure-Python 3 + FFmpeg CLI for packing arbitrary binary files into video and audio streams, with two modes:

1. **Raw lossless maximum-bitrate mode** (`.nut` / `.mkv`) — packs bytes into raw/FFV1 video + uncompressed PCM audio for 100% bit-exact local storage.
2. **YouTube-resilient mode** (`.mp4`) — packs bytes into luma-only macroblocks with byte-interleaved Reed-Solomon FEC, CRC32 per frame, deduplication, and silent AAC audio to survive YouTube's lossy H.264/VP9/AV1 re-encoding, chroma subsampling, metadata stripping, frame drops/duplicates, and even 360p downscaling. Supports direct decoding and inspection from YouTube URLs via `yt-dlp`.
3. **Cover-video steganography modes** (`.mp4`) — hide files (e.g., photos) or inline secret text inside existing, watchable videos with auto-compression (`zlib`/`lzma`) and optional **AES-256-GCM** encryption:
   - **Bitstream SEI (`stego-sei`)**: zero re-encoding H.264/HEVC `user_data_unregistered` SEI injection (instant, bit-identical video, survives MP4/MKV remuxing).
   - **Perceptual QIM (`stego-high`, `stego-balanced`, `stego-robust`)**: key-dithered Walsh-Hadamard QIM on luma (`Y`) blocks + Reed-Solomon FEC to survive lossy H.264 re-encoding (up to CRF 28).

## Requirements

- Python 3.10+
- `cryptography` Python package *(for AES-256-GCM steganography encryption, e.g. `pip install cryptography`)*
- `ffmpeg` and `ffprobe` on `PATH`
- `yt-dlp` on `PATH` *(optional, for decoding/inspecting YouTube URLs directly)*

## Presets & Bitrates

| Preset | Resolution & FPS | Pixel Format | Video Codec / Container | Audio Stream | Combined Rate |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `max` *(default)* | 3840x2160 @ 60 fps | `rgba64le` (8 B/px) | `rawvideo` / `.nut` | 192 kHz, 8 ch, `s32le` | **~31.90 Gbps (~3.99 GB/s)** |
| `8k-max` | 7680x4320 @ 60 fps | `rgba64le` (8 B/px) | `rawvideo` / `.nut` | 192 kHz, 8 ch, `s32le` | **~127.45 Gbps (~15.93 GB/s)** |
| `1080p-raw` | 1920x1080 @ 60 fps | `rgba64le` (8 B/px) | `rawvideo` / `.nut` | 192 kHz, 8 ch, `s32le` | **~8.01 Gbps (~1.00 GB/s)** |
| `mkv-lossless` | 3840x2160 @ 60 fps | `rgba64le` (8 B/px) | `ffv1` / `.mkv` | 192 kHz, 8 ch, `s32le` | **~31.90 Gbps raw equivalent** |
| `playable` | 1920x1080 @ 60 fps | `rgb24` (3 B/px) | `ffv1` / `.mkv` | 48 kHz, 2 ch, `s16le` | **~2.99 Gbps (~373.44 MB/s)** |
| `youtube` | 1920x1080 @ 30 fps | `yuv420p` (8×8 luma) | `libx264` / `.mp4` + RS(255,223) | silent 48 kHz AAC | **~798 kbps (~99.7 KB/s)** |
| `youtube-4k` | 3840x2160 @ 30 fps | `yuv420p` (8×8 luma) | `libx264` / `.mp4` + RS(255,223) | silent 48 kHz AAC | **~3.37 Mbps (~420.8 KB/s)** |
| `youtube-safe` | 1920x1080 @ 30 fps | `yuv420p` (16×16 luma) | `libx264` / `.mp4` + RS(255,191) | silent 48 kHz AAC | **~132 kbps (~16.5 KB/s)** |
| `stego-sei` | Matches cover | H.264/HEVC SEI NALUs | Stream copy (no transcode) | copied untouched | **1–10+ MB/s** *(nominal)* |
| `stego-high` | Matches cover (1080p ref) | `yuv420p` (8×8 QIM, 3 b/blk) | `libx264` / `.mp4` + RS(255,207) | copied untouched | **~2.33 Mbps (~291 KB/s)** |
| `stego-balanced` | Matches cover (1080p ref) | `yuv420p` (16×16 QIM, 3 b/blk) | `libx264` / `.mp4` + RS(255,191) | copied untouched | **~499 kbps (~62.4 KB/s)** |
| `stego-robust` | Matches cover (1080p ref) | `yuv420p` (16×16 QIM, 2 b/blk) | `libx264` / `.mp4` + RS(255,163) | copied untouched | **~269 kbps (~33.6 KB/s)** |

## Usage

```bash
# Check raw capacity for a preset and duration
python3 videoencode.py capacity --preset max --duration 60

# Encode a file into raw video + PCM audio
python3 videoencode.py encode secret.bin -o secret.nut --preset max

# Encode with a custom smaller geometry or FFV1 lossless Matroska
python3 videoencode.py encode secret.bin -o secret.mkv --preset mkv-lossless

# Inspect container streams and embedded header (reads Frame 0 only)
python3 videoencode.py info secret.nut

# Decode and verify SHA-256 checksum (auto-detects raw vs. YouTube format)
python3 videoencode.py decode secret.nut -o restored.bin

# Encode for YouTube upload (H.264 MP4 + luma blocks + Reed-Solomon FEC + silent AAC)
python3 videoencode.py encode secret.bin -o secret_yt.mp4 --preset youtube

# Extra-resilient YouTube mode (survives 360p/480p downscale)
python3 videoencode.py encode secret.bin -o secret_safe.mp4 --preset youtube-safe

# Inspect or decode directly from a YouTube URL (downloads via yt-dlp to temp dir)
python3 videoencode.py info "https://www.youtube.com/watch?v=VIDEO_ID"
python3 videoencode.py decode "https://www.youtube.com/watch?v=VIDEO_ID" -o restored.bin

# Generate a 256-bit random keyfile (chmod 0600) for safe out-of-band sharing
python3 videoencode.py keygen -o secret.key

# Hide a file inside an existing H.264/HEVC video with zero re-encoding (SEI mode)
python3 videoencode.py encode photo.jpg --cover holiday.mp4 -o holiday_sei.mp4 --preset stego-sei --password "strong-passphrase"

# Hide inline text in a cover video that survives H.264 CRF 25 re-encoding (QIM mode)
python3 videoencode.py encode --text "Meet at 18:00" --cover holiday.mp4 -o holiday_qim.mp4 --preset stego-balanced --keyfile secret.key

# Safely inspect before extracting (verifies AES-256-GCM tag without writing files)
python3 videoencode.py info holiday_qim.mp4 --keyfile secret.key

# Extract, verify SHA-256 + GCM tag, sanitize filename, and write atomically
python3 videoencode.py decode holiday_qim.mp4 -o ./out_dir --keyfile secret.key
```

## Safe Recipient Decoding (Steganography Modes)

1. **Out-of-band key exchange:** Send the video over any normal channel and send the passphrase or generated `secret.key` (`chmod 0600`) over a separate secure channel.
2. **AES-256-GCM authentication:** Passphrases use `scrypt` (`N=32768, r=8, p=1`, random 16-byte salt); keyfiles use a raw 256-bit key. Both payload and filename/SHA-256 stay encrypted. In perceptual QIM modes, the key also seeds block permutation and dithering.
3. **Inspect before extracting:** `videoencode info <video> --password/--keyfile` reveals the hidden filename, size, compression, and SHA-256 without touching disk.
4. **Path traversal protection & atomic writes:** Embedded names containing `../`, drive prefixes, or control characters are sanitized, and files are only atomically written after Reed-Solomon, AES-GCM, and SHA-256 checks succeed.
5. **Omitting encryption:** If neither `--password` nor `--keyfile` is given, `videoencode` prints a warning to stderr and still embeds the payload cleanly for local testing.

## Binary Layout

Each frame period carries both uncompressed PCM audio bytes and raw video bytes:

- **Frame 0**
  - Audio stream: payload bytes `[0 .. a_frame_bytes)` (zero-padded if EOF)
  - Video stream: `PayloadHeader` followed by payload bytes `[a_frame_bytes .. a_frame_bytes + v_frame_bytes - header_len)`
- **Frame k >= 1**
  - Audio stream: next `a_frame_bytes` payload bytes (zero-padded if EOF)
  - Video stream: next `v_frame_bytes` payload bytes (zero-padded if EOF)

`PayloadHeader` (little-endian, 70 bytes + UTF-8 filename):

```text
magic:         8s  = b"VENC0001"
version:       H   = 1
flags:         H   = 0
file_size:     Q   (original byte length)
v_frame_bytes: Q   (raw bytes per video frame)
a_frame_bytes: Q   (raw bytes per audio frame period)
sha256:        32s (SHA-256 digest of original file)
name_len:      H   (UTF-8 basename length)
filename:      <name_len>s
```

Custom container metadata (`venc_pix_fmt`, `venc_pcm_fmt`, `venc_fps`) is stored alongside the streams so codecs like `ffv1` (which may use planar internal formats) round-trip bit-exactly back to the original packed pixel format on decode.

## macOS SwiftUI App

A lightweight native macOS SwiftUI wrapper lives in `macos-app/` and calls `videoencode.py --json` directly (requires macOS 14+; `build-app.sh` automatically uses `/Applications/Xcode.app` when present for `SwiftUIMacros`):

```bash
cd macos-app
./build-app.sh
open VideoEncode.app
```

Features:
- Drag-and-drop file selection across **Encode**, **Decode**, and **Inspect** modes.
- Built-in **How It Works** guide sheet and per-preset collapsible explanations covering Raw, YouTube, Stego SEI, and Stego QIM modes plus Safe Recipient Decoding.
- Steganography controls in Encode mode: **File / Secret Text** payload toggle, **Cover Video** picker, **Frame Repeats**, **AES-256-GCM passphrase / keyfile** picker with one-click **Generate Keyfile…**, and an inline warning when unencrypted.
- Optional **Stego Key** (passphrase / keyfile) row in Decode & Inspect modes.
- YouTube presets (`youtube`, `youtube-4k`, `youtube-safe`) plus a **YouTube URL** input field in Decode & Inspect modes.
- Live preset bitrate/frame-capacity readout, progress bar, collapsible activity log, and bottom status bar.
- Auto-inspects Frame 0 metadata when dropping an encoded `.nut`/`.mkv`/`.mp4` file in Inspect mode.
- One-click **Copy SHA-256**, **Reveal in Finder**, encryption/compression status, and FEC repair counts for YouTube/QIM decodes.

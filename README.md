# videoencode

Fast native Rust core engine, CLI (`videoencode`), and cross-platform Windows & Linux desktop GUI (`videoencode-gui`) — alongside the pure-Python 3 reference implementation (`videoencode.py`) and native macOS SwiftUI app (`macos-app/`) — for packing arbitrary binary files into video and audio streams:

1. **Raw lossless maximum-bitrate mode** (`.nut` / `.mkv`) — packs bytes into raw/FFV1 video + uncompressed PCM audio for 100% bit-exact local storage.
2. **YouTube-resilient mode** (`.mp4`) — packs bytes into luma-only macroblocks with byte-interleaved Reed-Solomon FEC, CRC32 per frame, deduplication, and silent AAC audio to survive YouTube's lossy H.264/VP9/AV1 re-encoding, chroma subsampling, metadata stripping, frame drops/duplicates, and even 360p downscaling. Supports direct decoding and inspection from YouTube URLs via `yt-dlp`.
3. **Cover-video steganography modes** (`.mp4`) — hide files (e.g., photos) or inline secret text inside existing, watchable videos with auto-compression (`zlib`/`xz`) and optional **AES-256-GCM** encryption:
   - **Bitstream SEI (`stego-sei`)**: zero re-encoding H.264/HEVC `user_data_unregistered` SEI injection (instant, bit-identical video, survives MP4/MKV remuxing).
   - **Perceptual QIM (`stego-stealth`, `stego-high`, `stego-balanced`, `stego-robust`)**: key-dithered Walsh-Hadamard QIM (and zero-seam 2D sine-windowed smooth QIM in `stego-stealth` with circular-mean multi-frame soft-combining) on luma (`Y`) blocks + Reed-Solomon FEC to survive lossy H.264 re-encoding (up to CRF 28).

All Rust and Python implementations are 100% wire- and file-format compatible (`VENC0001`, `VYTB`, `VSTE`, `VENCSEI1`, `VSTG`).

---

## External Tool Requirements (`PATH`)

Release archives ship **only** the native `videoencode` binaries and assets — **`ffmpeg`, `ffprobe`, and `yt-dlp` are NOT bundled**. You must have them available on your system `PATH`:

- **Required** for encoding, decoding, and inspecting videos: `ffmpeg` and `ffprobe`
- **Optional** (only needed to decode or inspect `http://` / `https://` YouTube URLs directly): `yt-dlp`

The desktop GUI (`videoencode-gui`) automatically probes `PATH` at startup and displays install hints if `ffmpeg` or `ffprobe` is missing.

### Installing External Tools

**Windows (PowerShell via `winget` or `choco`):**

```powershell
# Using winget (Windows 10/11 built-in)
winget install Gyan.FFmpeg
winget install yt-dlp.yt-dlp

# Or using Chocolatey
choco install ffmpeg yt-dlp
```

*(Restart your terminal or log out/in after installing so the updated `PATH` takes effect.)*

**Linux (`apt`, `dnf`, or `pacman`):**

```bash
# Debian / Ubuntu
sudo apt-get update && sudo apt-get install -y ffmpeg yt-dlp

# Fedora
sudo dnf install -y ffmpeg yt-dlp

# Arch Linux
sudo pacman -S --needed ffmpeg yt-dlp
```

*(For Python reference / cross-compatibility tests only: Python 3.10+ and `pip install cryptography`.)*

---

## Portable Release Packages (Windows & Linux)

Download the portable archive for your platform from the GitHub Releases page:

### Windows (`videoencode-windows-x86_64.zip`)

Extracting `videoencode-windows-x86_64.zip` creates `videoencode-v0.1.0-windows-x86_64/` containing:

- `videoencode-gui.exe` — Native desktop application (with embedded application icon)
- `videoencode.exe` — Native CLI binary
- `videoencode.ico` — Multi-resolution application icon
- `README.md` — Documentation

Double-click `videoencode-gui.exe` to launch the desktop app, or add the extracted folder to your `PATH` to run `videoencode.exe` from any terminal.

### Linux (`videoencode-linux-x86_64.tar.gz`)

Extracting `videoencode-linux-x86_64.tar.gz` creates `videoencode-v0.1.0-linux-x86_64/` containing:

```text
videoencode-v0.1.0-linux-x86_64/
├── videoencode-gui
├── videoencode
├── videoencode.desktop
├── README.md
└── share/
    ├── applications/videoencode.desktop
    └── icons/hicolor/
        ├── scalable/apps/videoencode.svg
        └── 512x512/apps/videoencode.png
```

Run `./videoencode-gui` or `./videoencode` directly from the extracted directory, or install the binaries, `.desktop` launcher, and FreeDesktop icons for your user account:

```bash
tar -xzf videoencode-linux-x86_64.tar.gz
cd videoencode-v0.1.0-linux-x86_64

mkdir -p ~/.local/bin ~/.local/share/applications \
         ~/.local/share/icons/hicolor/scalable/apps \
         ~/.local/share/icons/hicolor/512x512/apps

install -m 755 videoencode videoencode-gui ~/.local/bin/
install -m 644 share/applications/videoencode.desktop ~/.local/share/applications/
install -m 644 share/icons/hicolor/scalable/apps/videoencode.svg ~/.local/share/icons/hicolor/scalable/apps/
install -m 644 share/icons/hicolor/512x512/apps/videoencode.png ~/.local/share/icons/hicolor/512x512/apps/

update-desktop-database ~/.local/share/applications 2>/dev/null || true
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor 2>/dev/null || true
```

---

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
| `stego-stealth` | Matches cover (1080p ref) | `yuv420p` (smooth 16×16 sine QIM, 2 b/blk) | `libx264` / `.mp4` + RS(255,159) | copied untouched | **~262 kbps (~32.7 KB/s)** |
| `stego-high` | Matches cover (1080p ref) | `yuv420p` (8×8 QIM, 3 b/blk) | `libx264` / `.mp4` + RS(255,207) | copied untouched | **~2.33 Mbps (~291 KB/s)** |
| `stego-balanced` | Matches cover (1080p ref) | `yuv420p` (16×16 QIM, 3 b/blk) | `libx264` / `.mp4` + RS(255,191) | copied untouched | **~499 kbps (~62.4 KB/s)** |
| `stego-robust` | Matches cover (1080p ref) | `yuv420p` (16×16 QIM, 2 b/blk) | `libx264` / `.mp4` + RS(255,163) | copied untouched | **~269 kbps (~33.6 KB/s)** |

---

## CLI Usage

Examples below use the native `videoencode` binary (you can substitute `python3 videoencode.py` for identical behavior):

```bash
# Check raw capacity for a preset and duration
videoencode capacity --preset max --duration 60

# Encode a file into raw video + PCM audio
videoencode encode secret.bin -o secret.nut --preset max

# Encode with FFV1 lossless Matroska
videoencode encode secret.bin -o secret.mkv --preset mkv-lossless

# Inspect container streams and embedded header (reads Frame 0 only)
videoencode info secret.nut

# Decode and verify SHA-256 checksum (auto-detects raw vs. YouTube vs. stego format)
videoencode decode secret.nut -o restored.bin

# Encode for YouTube upload (H.264 MP4 + luma blocks + Reed-Solomon FEC + silent AAC)
videoencode encode secret.bin -o secret_yt.mp4 --preset youtube

# Extra-resilient YouTube mode (survives 360p/480p downscale)
videoencode encode secret.bin -o secret_safe.mp4 --preset youtube-safe

# Inspect or decode directly from a YouTube URL (downloads via yt-dlp to temp dir)
videoencode info "https://www.youtube.com/watch?v=VIDEO_ID"
videoencode decode "https://www.youtube.com/watch?v=VIDEO_ID" -o restored.bin

# Generate a 256-bit random keyfile (chmod 0600 on Unix) for safe out-of-band sharing
videoencode keygen -o secret.key

# Hide a file inside an existing H.264/HEVC video with zero re-encoding (SEI mode)
videoencode encode photo.jpg --cover holiday.mp4 -o holiday_sei.mp4 --preset stego-sei --password "strong-passphrase"

# Hide inline text in a cover video that survives H.264 CRF 25 re-encoding (QIM mode)
videoencode encode --text "Meet at 18:00" --cover holiday.mp4 -o holiday_qim.mp4 --preset stego-balanced --keyfile secret.key

# Safely inspect before extracting (verifies AES-256-GCM tag without writing files)
videoencode info holiday_qim.mp4 --keyfile secret.key

# Extract, verify SHA-256 + GCM tag, sanitize filename, and write atomically
videoencode decode holiday_qim.mp4 -o ./out_dir --keyfile secret.key
```

---

## Building & Testing from Source

### Prerequisites

- **Rust toolchain** (1.80+ recommended, via [rustup](https://rustup.rs/))
- **C compiler** (for statically building `liblzma` via `xz2`): `build-essential` / GCC / Clang on Linux; Visual Studio Build Tools (MSVC) on Windows
- **`ffmpeg` & `ffprobe`** on `PATH` (for integration tests)
- **Linux GUI runtime/X11 libs** (for launching `videoencode-gui` on X11/Wayland): `libgl1`, `libegl1`, `libxkbcommon0`, `libxkbcommon-x11-0`, `libxcursor1`, `libxi6`, `libxrandr2` (note: `rfd` uses pure-Rust `ashpd` XDG Desktop Portal on Linux, so `libgtk-3-dev` is not required)

### Build & Test the Rust Workspace

```bash
cd rust

# Build release CLI (target/release/videoencode) and GUI (target/release/videoencode-gui)
cargo build --release --workspace

# Format, lint, and run all Rust unit & integration tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Run the native Rust encode/decode benchmark smoke test
cargo test --release -p videoencode-core --test bench_smoke -- --nocapture
```

### Run Python Reference & Python <-> Rust Cross-Compatibility Tests

From the repository root (requires Python 3.10+ and `pip install cryptography`):

```bash
# Optionally point VIDEOENCODE_BIN to a specific Rust CLI binary
export VIDEOENCODE_BIN="$PWD/rust/target/release/videoencode"

python3 -B -m unittest discover -s tests -p "test_*.py" -v
```

---

## Safe Recipient Decoding (Steganography Modes)

1. **Out-of-band key exchange:** Send the video over any normal channel and send the passphrase or generated `secret.key` (`chmod 0600`) over a separate secure channel.
2. **AES-256-GCM authentication:** Passphrases use `scrypt` (`N=32768, r=8, p=1`, random 16-byte salt); keyfiles use a raw 256-bit key. Both payload and filename/SHA-256 stay encrypted. In perceptual QIM modes, the key also seeds block permutation and dithering.
3. **Inspect before extracting:** `videoencode info <video> --password/--keyfile` reveals the hidden filename, size, compression, and SHA-256 without touching disk.
4. **Path traversal protection & atomic writes:** Embedded names containing `../`, drive prefixes, or control characters are sanitized, and files are only atomically written after Reed-Solomon, AES-GCM, and SHA-256 checks succeed.
5. **Omitting encryption:** If neither `--password` nor `--keyfile` is given, `videoencode` prints a warning to stderr and still embeds the payload cleanly for local testing.

---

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

---

## Desktop GUI & macOS SwiftUI App

The cross-platform Rust desktop app (`videoencode-gui`) and the macOS SwiftUI wrapper (`macos-app/`, requiring macOS 14+) share full feature parity:

- Drag-and-drop file selection across **Encode**, **Decode**, and **Inspect** modes.
- Built-in **How It Works** guide sheet and per-preset collapsible explanations covering Raw, YouTube, Stego SEI, and Stego QIM modes plus Safe Recipient Decoding.
- Steganography controls in Encode mode: **File / Secret Text** payload toggle, **Cover Video** picker, **Frame Repeats**, **AES-256-GCM passphrase / keyfile** picker with one-click **Generate Keyfile…**, and an inline warning when unencrypted.
- Optional **Stego Key** (passphrase / keyfile) row in Decode & Inspect modes.
- YouTube presets (`youtube`, `youtube-4k`, `youtube-safe`) plus a **YouTube URL** input field in Decode & Inspect modes.
- Live preset bitrate/frame-capacity readout, progress bar, collapsible activity log, and bottom status bar.
- Auto-inspects Frame 0 metadata when dropping an encoded `.nut`/`.mkv`/`.mp4` file in Inspect mode.
- One-click **Copy SHA-256**, **Open Containing Folder / Reveal**, encryption/compression status, and FEC repair counts for YouTube/QIM decodes.

To build the macOS SwiftUI app from source:

```bash
cd macos-app
./build-app.sh
open VideoEncode.app
```

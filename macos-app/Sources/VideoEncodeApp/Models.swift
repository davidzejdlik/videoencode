import Foundation

enum AppMode: String, CaseIterable, Identifiable {
    case encode = "Encode"
    case decode = "Decode"
    case inspect = "Inspect"

    var id: String { rawValue }

    var symbolName: String {
        switch self {
        case .encode: return "arrow.up.doc"
        case .decode: return "arrow.down.doc"
        case .inspect: return "info.circle"
        }
    }
}

enum PresetOption: String, CaseIterable, Identifiable {
    case max = "max"
    case eightKMax = "8k-max"
    case p1080Raw = "1080p-raw"
    case mkvLossless = "mkv-lossless"
    case playable = "playable"
    case youtube = "youtube"
    case youtube4k = "youtube-4k"
    case youtubeSafe = "youtube-safe"
    case stegoSei = "stego-sei"
    case stegoDsss = "stego-dsss"
    case stegoJnd = "stego-jnd"
    case stegoChroma = "stego-chroma"
    case stegoTemporal = "stego-temporal"
    case stegoStdm = "stego-stdm"
    case stegoJndWp = "stego-jnd-wp"
    case stegoDwtSvd = "stego-dwt-svd"
    case stegoIss = "stego-iss"
    case stegoAudio = "stego-audio"
    case stegoStealth = "stego-stealth"
    case stegoHigh = "stego-high"
    case stegoBalanced = "stego-balanced"
    case stegoRobust = "stego-robust"
    case stegoVideoseal = "stego-videoseal"
    case stegoPixelseal = "stego-pixelseal"

    var id: String { rawValue }

    var isTier2Neural: Bool {
        self == .stegoVideoseal || self == .stegoPixelseal
    }

    var modelId: String? {
        switch self {
        case .stegoVideoseal: return "videoseal-1.0"
        case .stegoPixelseal: return "pixelseal"
        default: return nil
        }
    }

    var isStego: Bool {
        switch self {
        case .stegoSei, .stegoDsss, .stegoJnd, .stegoChroma, .stegoTemporal,
             .stegoStdm, .stegoJndWp, .stegoDwtSvd, .stegoIss, .stegoAudio,
             .stegoStealth, .stegoHigh, .stegoBalanced, .stegoRobust,
             .stegoVideoseal, .stegoPixelseal:
            return true
        default:
            return false
        }
    }

    var isStegoSEI: Bool { self == .stegoSei }

    var category: String {
        switch self {
        case .max, .eightKMax, .p1080Raw, .mkvLossless, .playable:
            return "Raw Lossless"
        case .youtube, .youtube4k, .youtubeSafe:
            return "YouTube Synthetic"
        case .stegoSei, .stegoDsss, .stegoJnd, .stegoChroma, .stegoTemporal,
             .stegoStdm, .stegoJndWp, .stegoDwtSvd, .stegoIss, .stegoAudio,
             .stegoStealth, .stegoHigh, .stegoBalanced, .stegoRobust:
            return "Steganography — Tier 1 (Built-in DSP)"
        case .stegoVideoseal, .stegoPixelseal:
            return "Steganography — Tier 2 (Neural / On-Demand)"
        }
    }

    var title: String {
        switch self {
        case .max: return "Max 4K60 (.nut)"
        case .eightKMax: return "8K60 Max (.nut)"
        case .p1080Raw: return "1080p60 Raw (.nut)"
        case .mkvLossless: return "4K60 FFV1 (.mkv)"
        case .playable: return "1080p60 Playable (.mkv)"
        case .youtube: return "YouTube 1080p30 (.mp4)"
        case .youtube4k: return "YouTube 4K30 (.mp4)"
        case .youtubeSafe: return "YouTube Safe 1080p (.mp4)"
        case .stegoSei: return "Stego SEI — Zero Re-encode (.mp4)"
        case .stegoDsss: return "Stego DSSS — Spread-Spectrum (.mp4)"
        case .stegoJnd: return "Stego JND — Texture-Masked (.mp4)"
        case .stegoChroma: return "Stego Chroma — Cb/Cr Color Only (.mp4)"
        case .stegoTemporal: return "Stego Temporal — Inter-Frame (.mp4)"
        case .stegoStdm: return "Stego STDM — Spread-Transform QIM (.mp4)"
        case .stegoJndWp: return "Stego JND-WP — Wet-Paper Syndrome (.mp4)"
        case .stegoDwtSvd: return "Stego DWT-SVD — Chroma Haar/SVD (.mp4)"
        case .stegoIss: return "Stego ISS — Spatiotemporal 8×8×4 (.mp4)"
        case .stegoAudio: return "Stego Audio — Audio Track Only (.mp4)"
        case .stegoHigh: return "Stego High — QIM 8×8 (.mp4)"
        case .stegoBalanced: return "Stego Balanced — QIM 16×16 3b (.mp4)"
        case .stegoRobust: return "Stego Robust — QIM 16×16 2b (.mp4)"
        case .stegoStealth: return "Stego Stealth — Smooth QIM 16×16 (.mp4)"
        case .stegoVideoseal: return "Stego VideoSeal v1.0 — Neural 256-bit (.mp4)"
        case .stegoPixelseal: return "Stego PixelSeal — Neural Anti-Artifact (.mp4)"
        }
    }

    var fileExtension: String {
        switch self {
        case .max, .eightKMax, .p1080Raw:
            return ".nut"
        case .mkvLossless, .playable:
            return ".mkv"
        case .youtube, .youtube4k, .youtubeSafe,
             .stegoSei, .stegoDsss, .stegoJnd, .stegoChroma, .stegoTemporal,
             .stegoStdm, .stegoJndWp, .stegoDwtSvd, .stegoIss, .stegoAudio,
             .stegoStealth, .stegoHigh, .stegoBalanced, .stegoRobust,
             .stegoVideoseal, .stegoPixelseal:
            return ".mp4"
        }
    }

    var subtitle: String {
        switch self {
        case .max:
            return "4K60 rgba64le raw + 192 kHz 8ch s32le PCM (~31.9 Gbps)"
        case .eightKMax:
            return "8K60 rgba64le raw + 192 kHz 8ch s32le PCM (~127.5 Gbps)"
        case .p1080Raw:
            return "1080p60 rgba64le raw + 192 kHz 8ch s32le PCM (~8.0 Gbps)"
        case .mkvLossless:
            return "4K60 rgba64le FFV1 lossless + 192 kHz 8ch s32le PCM"
        case .playable:
            return "1080p60 rgb24 FFV1 lossless + 48 kHz 2ch s16le PCM (~3.0 Gbps)"
        case .youtube:
            return "1080p30 luma 8×8 blocks + RS(255,223) + H.264/AAC (~99.7 KB/s)"
        case .youtube4k:
            return "4K30 luma 8×8 blocks + RS(255,223) + H.264/AAC (~420.8 KB/s)"
        case .youtubeSafe:
            return "1080p30 luma 16×16 blocks + RS(255,191) — survives 360p downscale (~16.5 KB/s)"
        case .stegoSei:
            return "Zero re-encoding H.264/HEVC SEI NALUs — 100% identical video (1–10+ MB/s)"
        case .stegoDsss:
            return "Spatial + temporal ISS spread-spectrum (±2 luma, T=4) — near-invisible (~1.0 KB/s @ 1080p)"
        case .stegoJnd:
            return "Content-adaptive texture-masked smooth QIM — leaves flat dark areas untouched (~4.1 KB/s @ 1080p)"
        case .stegoChroma:
            return "Cb/Cr chrominance smooth QIM — luma (Y) plane 100% untouched (~13.6 KB/s @ 1080p)"
        case .stegoTemporal:
            return "Inter-frame 8×8×4 dual-Walsh modulation — minimal spatial contrast noise (~85 B/s @ 1080p)"
        case .stegoStdm:
            return "16×16 3-mode quadrant-Walsh STDM (Δ=128, RS 159) — strong CRF survival & zero dark leakage"
        case .stegoJndWp:
            return "16×16 JND wet-paper GF(2) striped syndrome coding (RS 139) — zero change on wet/dark blocks"
        case .stegoDwtSvd:
            return "Cb/Cr 8×8 Haar DWT + paired 4×4 Jacobi SVD differential (RS 139) — Y plane 100% untouched"
        case .stegoIss:
            return "8×8×4 quadrant-Walsh ISS host-interference cancellation (RS 143) — peak stealth & robustness"
        case .stegoAudio:
            return "Audio-track FFT pair modulation — video stream 100% untouched (~80 B/s)"
        case .stegoHigh:
            return "8×8 luma QIM (3 bits/blk, Δ=22, RS 207) — max perceptual density (~291 KB/s @ 1080p)"
        case .stegoBalanced:
            return "16×16 luma QIM (3 bits/blk, Δ=24, RS 191) — survives CRF 25 re-encoding (~62 KB/s @ 1080p)"
        case .stegoRobust:
            return "16×16 luma QIM (2 bits/blk, Δ=30, RS 163) — survives CRF 28 / harsh transcodes (~34 KB/s @ 1080p)"
        case .stegoStealth:
            return "Zero-seam 16×16 smooth sine QIM (2 bits/blk, Δ=12, RS 159) — near-invisible (~40 dB PSNR, ~32.7 KB/s @ 1080p)"
        case .stegoVideoseal:
            return "Meta Video Seal v1.0 neural 256-bit (on-demand ~228 MB MIT, Python+PyTorch) — VS256 RS(32,20), >= 4.5s cover"
        case .stegoPixelseal:
            return "Meta Pixel Seal neural 256-bit (on-demand ~1.24 GB MIT, Python+videoseal) — adversarial anti-artifact, >= 4.5s cover"
        }
    }

    var howItWorks: String {
        switch self {
        case .max, .eightKMax, .p1080Raw:
            return "Packs raw file bytes directly into uncompressed RGBA pixels and PCM audio samples. Creates a noisy-looking file for bit-exact local storage at multi-gigabit rates."
        case .mkvLossless, .playable:
            return "Packs bytes into FFV1 lossless Matroska video plus uncompressed PCM audio for exact local archiving with smaller container sizes."
        case .youtube, .youtube4k:
            return "Generates a synthetic black-and-white grid of 8×8 luma blocks with Reed-Solomon FEC so the payload survives YouTube's lossy H.264/VP9/AV1 re-encoding."
        case .youtubeSafe:
            return "Same synthetic luma-block method as YouTube mode, but uses larger 16×16 blocks and stronger RS(255,191) parity to survive 360p/480p downscaling."
        case .stegoSei:
            return "Injects compressed/encrypted chunks into standard H.264/HEVC 'user_data_unregistered' SEI metadata packets right inside the existing video bitstream. Zero transcoding happens, so playback is instant and pixels are 100% unchanged."
        case .stegoDsss:
            return "Spreads each bit across 3 shuffled 16×16 luma blocks (192 balanced 2×2 chips) held over 4 consecutive frames using Improved Spread Spectrum (host-interference cancellation, ±2 luma shift). Virtually invisible even on flat dark backgrounds (~1.0 KB/s @ 1080p30)."
        case .stegoJnd:
            return "Measures local neighbor brightness contrast per 16×16 block and skips flat or dark regions completely (zero pixel change!). Only textured regions (fur, edges, detail) carry smooth sine-windowed QIM bits (~4.1 KB/s @ 1080p30)."
        case .stegoChroma:
            return "Leaves the luma (Y) brightness plane 100% untouched (PSNR_Y = ∞) and hides smooth 16×16 sine QIM bits solely in the Cb/Cr color channels, where the human eye is ~3–4× less sensitive (~13.6 KB/s @ 1080p30)."
        case .stegoTemporal:
            return "Encodes bits across 4-frame 8×8×4 spatiotemporal cubes with a zero-DC [1,-1,-1,1] temporal basis and dual Walsh patterns, strictly skipping dark/flat pixels."
        case .stegoStdm:
            return "Pools 16×16 quadrant-Walsh projections across 48/60 frames with mean-normalized dithered QIM (Δ=128) and zero-DC balanced pair diffusion, leaving dark/flat regions untouched."
        case .stegoJndWp:
            return "Uses 255 RS-byte-aligned 8×20 wet-paper parity stripes solved via exact GF(2) elimination strictly over dry textured 16×16 blocks (Δ=128, RS 139)."
        case .stegoDwtSvd:
            return "Leaves the luma (Y) plane 100% untouched and hides bits in the difference of largest singular values σ₁(A)−σ₁(B) of paired 4×4 Haar LL1 chrominance sub-blocks."
        case .stegoIss:
            return "Applies Improved Spread Spectrum host-interference cancellation over 8×8×4 quadrant-Walsh spatiotemporal cubes (τ=[1,-1,-1,1]) with integer ±1/±2 shifts and strict dark-flat masking."
        case .stegoAudio:
            return "Stream-copies the video untouched (-c:v copy) and hides shortened RS(128,96) packets inside the cover audio's FFT frequency-pair magnitudes (1.5–10.5 kHz) with a 16-bit sync word (~80 B/s). Requires a cover video with an audio track."
        case .stegoHigh:
            return "Adjusts subtle quadrant brightness patterns (Walsh-Hadamard QIM, 3 bits per 8×8 block, Δ=22) in the cover video's luma channel with key-seeded scrambling and RS(255,207) FEC. Highest hidden data density for light re-encoding (~291 KB/s @ 1080p30)."
        case .stegoBalanced:
            return "Spreads 3 bits per 16×16 block (Δ=24) with RS(255,191) error correction and repeated payload frames. Best everyday balance between hidden capacity (~62 KB/s @ 1080p30), visual quality, and survival through social-media/CRF 25 re-encoding."
        case .stegoRobust:
            return "Spreads 2 bits per 16×16 block with wide QIM spacing (Δ=30), RS(255,163) parity, and repeated payload frames. Designed to survive harsh CRF 28 transcodes and aggressive compression (~34 KB/s @ 1080p30)."
        case .stegoStealth:
            return "Embeds 2 bits per 16×16 block using a zero-seam 2D sine window (Δ=12, RS 159) with anti-flicker consecutive packet cadence and circular-mean multi-frame soft-combining on decode. Near-invisible (~40 dB PSNR) while surviving light-to-medium H.264 re-encoding (~32.7 KB/s @ 1080p30)."
        case .stegoVideoseal:
            return "Packetizes your encrypted envelope into VS256 segments (12 B net + CRC-16 + RS(32,20) = 256 bits/segment) embedded by Meta's Video Seal v1.0 TorchScript model with a host-side BT.709 dark-flat ΔY safety gate. Requires on-demand weight download and Python+PyTorch runtime."
        case .stegoPixelseal:
            return "Same VS256 multi-segment framing and host-side dark-flat safety gate using Meta's Pixel Seal adversarial anti-artifact model. Requires on-demand weight download and the videoseal Python package."
        }
    }

    var survivesReencode: String {
        switch self {
        case .max, .eightKMax, .p1080Raw, .mkvLossless, .playable:
            return "No (local exact copy)"
        case .stegoSei:
            return "No — survives MP4/MKV remuxing only"
        case .stegoDsss:
            return "High (H.264 CRF ≤ 28, soft temporal correlation)"
        case .stegoJnd:
            return "Medium–High (H.264 CRF ≤ 25)"
        case .stegoChroma:
            return "Medium (H.264 CRF ≤ 24, light chroma quant)"
        case .stegoTemporal:
            return "Medium (H.264 CRF ≤ 24, -bf 0, fixed frame rate)"
        case .stegoStdm:
            return "High (H.264 CRF ≤ 28, soft-erasure RS 159)"
        case .stegoJndWp:
            return "Medium–High (H.264 CRF ≤ 26, wet-paper RS 139)"
        case .stegoDwtSvd:
            return "Medium (H.264 CRF ≤ 25, chroma diff SVD)"
        case .stegoIss:
            return "High (H.264 CRF ≤ 28, -bf 0, ISS cancellation)"
        case .stegoAudio:
            return "Yes (survives AAC/re-encoding as long as audio kept)"
        case .stegoHigh:
            return "Light (H.264 CRF ≤ 22)"
        case .stegoBalanced:
            return "Medium (H.264 CRF ≤ 25)"
        case .stegoRobust:
            return "Harsh (H.264 CRF ≤ 28)"
        case .stegoStealth:
            return "Light–Medium (H.264 CRF ≤ 24, best with repeats ≥ 3)"
        case .stegoVideoseal:
            return "Very High (neural + RS(32,20) VS256, >= 4.5s cover)"
        case .stegoPixelseal:
            return "Very High (adversarial neural + RS(32,20) VS256)"
        case .youtube, .youtube4k:
            return "Yes (YouTube 1080p/4K)"
        case .youtubeSafe:
            return "Yes (even 360p downscale)"
        }
    }

    var bestFor: String {
        switch self {
        case .max, .eightKMax, .p1080Raw, .mkvLossless, .playable:
            return "Fast, bit-exact local packing of large files"
        case .stegoSei:
            return "Hiding large photos/files inside a video for direct sharing (Drive/AirDrop/USB)"
        case .stegoDsss:
            return "Maximum visual stealth for secret text/keys on flat dark or clean backgrounds"
        case .stegoJnd:
            return "Videos with large flat/dark backgrounds (e.g., animations, night scenes) plus textured subjects"
        case .stegoChroma:
            return "Preserving razor-sharp brightness/luma detail with moderate capacity"
        case .stegoTemporal:
            return "Eliminating spatial block artifacts in still frames and screenshots"
        case .stegoStdm:
            return "Balanced high-stealth messages that survive heavy H.264 re-encoding"
        case .stegoJndWp:
            return "Strict wet-paper embedding on scenes with large flat or dark areas"
        case .stegoDwtSvd:
            return "Leaving luma 100% unmodified while using differential chroma SVD"
        case .stegoIss:
            return "Maximum stealth for short secrets and keys under CRF 28 re-encoding"
        case .stegoAudio:
            return "Leaving video pixels 100% untouched when hiding short secret messages"
        case .stegoHigh:
            return "Hiding medium files inside an existing clip with minimal re-compression"
        case .stegoBalanced:
            return "Hiding a small photo or secret text inside a normal watchable clip"
        case .stegoRobust:
            return "Hiding text or tiny images in videos uploaded to messaging apps or YouTube"
        case .stegoStealth:
            return "Near-invisible steganography in clean videos with smooth skies, skin tones, or walls"
        case .stegoVideoseal:
            return "Deep neural watermarking resilience on >= 4.5s clips (optional PyTorch + 228 MB model)"
        case .stegoPixelseal:
            return "Highest perceptual neural stealth on >= 4.5s clips (optional videoseal + 1.24 GB model)"
        case .youtube, .youtube4k:
            return "Dedicated data-storage videos on YouTube"
        case .youtubeSafe:
            return "Maximum durability on platforms that aggressively downscale"
        }
    }
}

struct EncodeConfigDTO: Codable {
    let width: Int
    let height: Int
    let fps: Int
    let pixFmt: String
    let vcodec: String
    let container: String
    let sampleRate: Int
    let channels: Int
    let pcmFmt: String
    let acodec: String

    enum CodingKeys: String, CodingKey {
        case width, height, fps, vcodec, container, channels, acodec
        case pixFmt = "pix_fmt"
        case sampleRate = "sample_rate"
        case pcmFmt = "pcm_fmt"
    }
}

struct EncodeResult: Codable {
    let inputPath: String
    let outputPath: String
    let inputSize: Int64
    let outputSize: Int64
    let sha256Hex: String
    let headerBytes: Int64
    let frames: Int
    let durationSec: Double
    let videoPayloadBytes: Int64
    let audioPayloadBytes: Int64
    let videoBps: Double
    let audioBps: Double
    let totalBps: Double
    let elapsedSec: Double
    let config: EncodeConfigDTO
    let stegoMode: String?
    let encrypted: Bool?
    let compression: String?
    let storedSize: Int64?
    let isText: Bool?

    enum CodingKeys: String, CodingKey {
        case frames, config, encrypted, compression
        case inputPath = "input_path"
        case outputPath = "output_path"
        case inputSize = "input_size"
        case outputSize = "output_size"
        case sha256Hex = "sha256_hex"
        case headerBytes = "header_bytes"
        case durationSec = "duration_sec"
        case videoPayloadBytes = "video_payload_bytes"
        case audioPayloadBytes = "audio_payload_bytes"
        case videoBps = "video_bps"
        case audioBps = "audio_bps"
        case totalBps = "total_bps"
        case elapsedSec = "elapsed_sec"
        case stegoMode = "stego_mode"
        case storedSize = "stored_size"
        case isText = "is_text"
    }
}

struct StreamInfo: Codable {
    let videoPath: String
    let container: String?
    let fileSizeBytes: Int64
    let durationSec: Double?
    let width: Int
    let height: Int
    let fps: Int
    let pixFmt: String
    let vcodec: String?
    let sampleRate: Int
    let channels: Int
    let pcmFmt: String
    let acodec: String?
    let vFrameBytes: Int64
    let aFrameBytes: Int64

    enum CodingKeys: String, CodingKey {
        case container, width, height, fps, vcodec, channels, acodec
        case videoPath = "video_path"
        case fileSizeBytes = "file_size_bytes"
        case durationSec = "duration_sec"
        case pixFmt = "pix_fmt"
        case sampleRate = "sample_rate"
        case pcmFmt = "pcm_fmt"
        case vFrameBytes = "v_frame_bytes"
        case aFrameBytes = "a_frame_bytes"
    }
}

struct HeaderInfo: Codable {
    let version: Int
    let flags: Int
    let fileSize: Int64
    let vFrameBytes: Int64
    let aFrameBytes: Int64
    let sha256Hex: String
    let filename: String
    let headerLen: Int

    enum CodingKeys: String, CodingKey {
        case version, flags, filename
        case fileSize = "file_size"
        case vFrameBytes = "v_frame_bytes"
        case aFrameBytes = "a_frame_bytes"
        case sha256Hex = "sha256_hex"
        case headerLen = "header_len"
    }
}

struct DecodeResult: Codable {
    let videoPath: String
    let outputPath: String
    let fileSize: Int64
    let sha256Hex: String
    let framesRead: Int
    let elapsedSec: Double
    let filename: String
    let stream: StreamInfo
    let rsCorrectedBytes: Int?
    let duplicateFramesSkipped: Int?
    let corruptFramesSkipped: Int?
    let stegoMode: String?
    let encrypted: Bool?
    let compression: String?
    let storedSize: Int64?
    let isText: Bool?
    let textPreview: String?

    enum CodingKeys: String, CodingKey {
        case filename, stream, encrypted, compression
        case videoPath = "video_path"
        case outputPath = "output_path"
        case fileSize = "file_size"
        case sha256Hex = "sha256_hex"
        case framesRead = "frames_read"
        case elapsedSec = "elapsed_sec"
        case rsCorrectedBytes = "rs_corrected_bytes"
        case duplicateFramesSkipped = "duplicate_frames_skipped"
        case corruptFramesSkipped = "corrupt_frames_skipped"
        case stegoMode = "stego_mode"
        case storedSize = "stored_size"
        case isText = "is_text"
        case textPreview = "text_preview"
    }
}

struct InspectResult: Codable {
    let stream: StreamInfo
    let header: HeaderInfo
    let stegoMode: String?
    let encrypted: Bool?
    let compression: String?
    let storedSize: Int64?
    let isText: Bool?

    enum CodingKeys: String, CodingKey {
        case stream, header, encrypted, compression
        case stegoMode = "stego_mode"
        case storedSize = "stored_size"
        case isText = "is_text"
    }
}

struct KeygenResult: Codable {
    let keyfilePath: String

    enum CodingKeys: String, CodingKey {
        case keyfilePath = "keyfile_path"
    }
}

struct CapacityResult: Codable {
    let preset: String
    let durationSec: Double
    let vFrameBytes: Int64
    let aFrameBytes: Int64
    let frameCapacityBytes: Int64
    let videoBytesPerSec: Int64
    let audioBytesPerSec: Int64
    let totalBytesPerSec: Int64
    let videoBps: Double
    let audioBps: Double
    let totalBps: Double
    let totalBytes: Int64
    let config: EncodeConfigDTO

    enum CodingKeys: String, CodingKey {
        case preset, config
        case durationSec = "duration_sec"
        case vFrameBytes = "v_frame_bytes"
        case aFrameBytes = "a_frame_bytes"
        case frameCapacityBytes = "frame_capacity_bytes"
        case videoBytesPerSec = "video_bytes_per_sec"
        case audioBytesPerSec = "audio_bytes_per_sec"
        case totalBytesPerSec = "total_bytes_per_sec"
        case videoBps = "video_bps"
        case audioBps = "audio_bps"
        case totalBps = "total_bps"
        case totalBytes = "total_bytes"
    }
}

struct CLIProgressEvent: Codable {
    let phase: String
    let message: String
    let percent: Double?
    let frame: Int?
    let totalFrames: Int?
    let bytesDone: Int64?
    let totalBytes: Int64?
    let elapsedSec: Double?
    let throughputBytesPerSec: Double?

    enum CodingKeys: String, CodingKey {
        case phase, message, percent, frame
        case totalFrames = "total_frames"
        case bytesDone = "bytes_done"
        case totalBytes = "total_bytes"
        case elapsedSec = "elapsed_sec"
        case throughputBytesPerSec = "throughput_bytes_per_sec"
    }
}

struct RuntimeStatusDTO: Codable {
    let ready: Bool
    let pythonPath: String?
    let torchVersion: String?
    let mps: Bool
    let cuda: Bool
    let device: String?
    let hasVideoseal: Bool
    let setupCommand: String

    enum CodingKeys: String, CodingKey {
        case ready, mps, cuda, device
        case pythonPath = "python_path"
        case torchVersion = "torch_version"
        case hasVideoseal = "has_videoseal"
        case setupCommand = "setup_command"
    }
}

struct ModelStatusEntryDTO: Codable, Identifiable {
    let id: String
    let displayName: String
    let preset: String
    let filename: String
    let url: String
    let sizeBytes: Int64
    let sha256: String
    let license: String
    let payloadBits: Int
    let format: String
    let minRamGb: Int
    let requiresVideosealPkg: Bool
    let weightStatus: String
    let localPath: String?
    let usable: Bool?

    enum CodingKeys: String, CodingKey {
        case id, preset, filename, url, sha256, license, format, usable
        case displayName = "display_name"
        case sizeBytes = "size_bytes"
        case payloadBits = "payload_bits"
        case minRamGb = "min_ram_gb"
        case requiresVideosealPkg = "requires_videoseal_pkg"
        case weightStatus = "weight_status"
        case localPath = "local_path"
    }
}

struct ModelsListReportDTO: Codable {
    let cacheDir: String
    let runtime: RuntimeStatusDTO
    let models: [ModelStatusEntryDTO]

    enum CodingKeys: String, CodingKey {
        case runtime, models
        case cacheDir = "cache_dir"
    }
}

struct LogEntry: Identifiable {
    enum Level {
        case info
        case progress
        case success
        case error
    }

    let id = UUID()
    let timestamp: Date
    let level: Level
    let message: String

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm:ss"
        return f
    }()

    var timeString: String {
        Self.timeFormatter.string(from: timestamp)
    }
}

enum Formatters {
    private static let byteFormatter: ByteCountFormatter = {
        let f = ByteCountFormatter()
        f.countStyle = .binary
        f.includesActualByteCount = false
        return f
    }()

    static func bytes(_ count: Int64) -> String {
        if count < 1024 {
            return "\(count) B"
        }
        return byteFormatter.string(fromByteCount: count)
    }

    static func bps(_ bps: Double) -> String {
        if bps >= 1e9 {
            return String(format: "%.3f Gbps", bps / 1e9)
        } else if bps >= 1e6 {
            return String(format: "%.2f Mbps", bps / 1e6)
        } else if bps >= 1e3 {
            return String(format: "%.2f kbps", bps / 1e3)
        }
        return String(format: "%.0f bps", bps)
    }

    static func rateBytesPerSec(_ bytesPerSec: Int64) -> String {
        rateBytesPerSec(Double(bytesPerSec))
    }

    static func rateBytesPerSec(_ bytesPerSec: Double) -> String {
        if bytesPerSec >= 1e9 {
            return String(format: "%.2f GB/s", bytesPerSec / 1e9)
        } else if bytesPerSec >= 1e6 {
            return String(format: "%.2f MB/s", bytesPerSec / 1e6)
        } else if bytesPerSec >= 1e3 {
            return String(format: "%.1f KB/s", bytesPerSec / 1e3)
        }
        return String(format: "%.0f B/s", bytesPerSec)
    }

    static func seconds(_ sec: Double) -> String {
        if sec < 1 {
            return String(format: "%.0f ms", sec * 1000)
        }
        return String(format: "%.2f s", sec)
    }

    static func clock(_ sec: Double) -> String {
        let total = max(0, Int(sec.rounded(.down)))
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        if h > 0 {
            return String(format: "%d:%02d:%02d", h, m, s)
        }
        return String(format: "%02d:%02d", m, s)
    }
}

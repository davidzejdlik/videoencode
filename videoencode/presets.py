"""Encoding presets and stream capacity calculations."""

from __future__ import annotations

from dataclasses import dataclass

PIX_FMT_BPP: dict[str, int] = {
    "rgb24": 3,
    "bgr24": 3,
    "rgba": 4,
    "rgb48le": 6,
    "rgba64le": 8,
}

PCM_FMT_BPS: dict[str, int] = {
    "s16le": 2,
    "s24le": 3,
    "s32le": 4,
}

PCM_FMT_TO_ACODEC: dict[str, str] = {
    "s16le": "pcm_s16le",
    "s24le": "pcm_s24le",
    "s32le": "pcm_s32le",
}

CONTAINER_EXT: dict[str, str] = {
    "nut": ".nut",
    "matroska": ".mkv",
    "mp4": ".mp4",
}

SUPPORTED_VCODECS = {
    "rawvideo",
    "ffv1",
    "libx264",
    "hevc",
    "h264_videotoolbox",
    "hevc_videotoolbox",
}
SUPPORTED_MODES = {
    "raw",
    "youtube",
    "stego-sei",
    "stego-perceptual",
    "stego-dsss",
    "stego-jnd",
    "stego-chroma",
    "stego-temporal",
    "stego-audio",
    "stego-stdm",
    "stego-jnd-wp",
    "stego-dwt-svd",
    "stego-iss",
    "stego-videoseal",
    "stego-pixelseal",
}
YT_FRAME_HEADER_SIZE = 22  # struct("<4sBBBBIIHI")
STG_FRAME_HEADER_SIZE = 22  # struct("<4sBBBBIIHI")
SEI_NOMINAL_BYTES_PER_SEC = 1_000_000  # Nominal 1 MB/s spread for capacity reporting


@dataclass(frozen=True)
class EncodeConfig:
    width: int
    height: int
    fps: int
    pix_fmt: str
    vcodec: str
    container: str
    sample_rate: int
    channels: int
    pcm_fmt: str
    acodec: str
    mode: str = "raw"
    block_size: int = 1
    rs_nsym: int = 0
    min_frames: int = 1
    bits_per_block: int = 0
    qim_delta: int = 0
    crf: int = 18
    smooth: bool = False

    def validate(self) -> None:
        if self.mode not in SUPPORTED_MODES:
            raise ValueError(f"Unsupported mode {self.mode!r}. Supported: {sorted(SUPPORTED_MODES)}")
        if self.width <= 0 or self.height <= 0:
            raise ValueError(f"Dimensions must be positive, got {self.width}x{self.height}")
        if self.fps <= 0:
            raise ValueError(f"FPS must be positive, got {self.fps}")
        if self.channels <= 0:
            raise ValueError(f"Audio channels must be positive, got {self.channels}")
        if self.sample_rate <= 0:
            raise ValueError(f"Sample rate must be positive, got {self.sample_rate}")
        if self.vcodec not in SUPPORTED_VCODECS:
            raise ValueError(
                f"Unsupported vcodec {self.vcodec!r}. Supported: {sorted(SUPPORTED_VCODECS)}"
            )
        if self.container not in CONTAINER_EXT:
            raise ValueError(
                f"Unsupported container {self.container!r}. Supported: {sorted(CONTAINER_EXT)}"
            )
        if self.mode == "youtube":
            if self.pix_fmt != "yuv420p":
                raise ValueError(f"YouTube mode requires pix_fmt='yuv420p', got {self.pix_fmt!r}")
            if self.acodec != "aac":
                raise ValueError(f"YouTube mode requires acodec='aac', got {self.acodec!r}")
            if self.block_size < 4:
                raise ValueError(f"YouTube block_size must be >= 4, got {self.block_size}")
            if not (0 < self.rs_nsym < 255):
                raise ValueError(f"YouTube rs_nsym must be in 1..254, got {self.rs_nsym}")
            if self.min_frames < 1:
                raise ValueError(f"min_frames must be >= 1, got {self.min_frames}")
            if self.rs_codewords_per_frame < 1:
                raise ValueError(
                    f"Frame grid ({self.grid_cols}x{self.grid_rows}) is too small for one RS(255) codeword"
                )
            if self.v_frame_bytes <= 0:
                raise ValueError("YouTube mode frame payload capacity must be positive")
            return
        if self.mode in (
            "stego-sei",
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-audio",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
            "stego-videoseal",
            "stego-pixelseal",
        ):
            return
        if self.mode == "stego-perceptual":
            if self.block_size < 4 or self.block_size % 2 != 0:
                raise ValueError(f"Perceptual block_size must be an even integer >= 4, got {self.block_size}")
            if self.bits_per_block not in (2, 3):
                raise ValueError(f"Perceptual bits_per_block must be 2 or 3, got {self.bits_per_block}")
            if self.qim_delta < 4:
                raise ValueError(f"Perceptual qim_delta must be >= 4, got {self.qim_delta}")
            if not (0 < self.rs_nsym < 255):
                raise ValueError(f"Perceptual rs_nsym must be in 1..254, got {self.rs_nsym}")
            if self.rs_codewords_per_frame < 1:
                raise ValueError(
                    f"Frame grid ({self.grid_cols}x{self.grid_rows}) is too small for one RS(255) codeword"
                )
            if self.v_frame_bytes <= 0:
                raise ValueError("Perceptual stego frame payload capacity must be positive")
            return

        if self.pix_fmt not in PIX_FMT_BPP:
            raise ValueError(
                f"Unsupported pix_fmt {self.pix_fmt!r}. Supported: {sorted(PIX_FMT_BPP)}"
            )
        if self.pcm_fmt not in PCM_FMT_BPS:
            raise ValueError(
                f"Unsupported pcm_fmt {self.pcm_fmt!r}. Supported: {sorted(PCM_FMT_BPS)}"
            )
        expected_acodec = PCM_FMT_TO_ACODEC[self.pcm_fmt]
        if self.acodec != expected_acodec:
            raise ValueError(
                f"acodec {self.acodec!r} does not match pcm_fmt {self.pcm_fmt!r} "
                f"(expected {expected_acodec!r})"
            )
        if self.sample_rate % self.fps != 0:
            raise ValueError(
                f"sample_rate ({self.sample_rate}) must be evenly divisible by fps ({self.fps}) "
                "for exact integer samples per video frame"
            )

    @property
    def bpp(self) -> int:
        if self.mode in (
            "youtube",
            "stego-sei",
            "stego-perceptual",
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-audio",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
            "stego-videoseal",
            "stego-pixelseal",
        ):
            return 0
        return PIX_FMT_BPP[self.pix_fmt]

    @property
    def bps(self) -> int:
        return PCM_FMT_BPS.get(self.pcm_fmt, 0)

    @property
    def grid_cols(self) -> int:
        return self.width // self.block_size

    @property
    def grid_rows(self) -> int:
        return self.height // self.block_size

    @property
    def rs_codewords_per_frame(self) -> int:
        if self.mode == "youtube":
            total_bytes = (self.grid_cols * self.grid_rows) // 8
            return total_bytes // 255
        if self.mode == "stego-perceptual":
            total_bytes = (self.grid_cols * self.grid_rows * self.bits_per_block) // 8
            return total_bytes // 255
        if self.mode == "stego-dsss":
            nb = self.grid_cols * self.grid_rows
            return max(1, (nb // 3) // 2040) if nb >= 2040 else 0
        if self.mode == "stego-jnd":
            buckets = (self.grid_cols * self.grid_rows) // 5
            return ((buckets * 2) // 8) // 255
        if self.mode == "stego-chroma":
            cw, ch = self.width // 2, self.height // 2
            bs = max(1, self.block_size)
            total_blocks = (cw // bs) * (ch // bs) * 2
            return ((total_blocks * max(2, self.bits_per_block)) // 8) // 255
        if self.mode == "stego-temporal":
            return ((self.grid_cols * self.grid_rows) // 8) // 255
        return 0

    @property
    def samples_per_frame(self) -> int:
        return self.sample_rate // self.fps

    @property
    def frames_per_packet(self) -> int:
        if self.mode in ("stego-dsss", "stego-temporal", "stego-iss"):
            nb = (self.width // 8) * (self.height // 8)
            return 48 if nb >= 24_000 else 60
        if self.mode in ("stego-jnd", "stego-stdm"):
            nb = (self.width // 16) * (self.height // 16)
            return 48 if nb >= 6_000 else 60
        if self.mode == "stego-jnd-wp":
            return 60
        if self.mode == "stego-chroma":
            nb = ((self.width // 2) // 8) * ((self.height // 2) // 8) * 2
            return 32 if nb >= 12_000 else 60
        if self.mode == "stego-dwt-svd":
            np = ((self.width // 2) // 16) * ((self.height // 2) // 8) * 2
            return 48 if np >= 6_000 else 60
        if self.mode in ("stego-videoseal", "stego-pixelseal"):
            return 12
        return 1

    @property
    def packet_payload_bytes(self) -> int:
        if self.mode in (
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
        ):
            return max(0, (255 - self.rs_nsym) - STG_FRAME_HEADER_SIZE)
        if self.mode in ("stego-videoseal", "stego-pixelseal"):
            return 12
        return self.v_frame_bytes

    @property
    def v_frame_bytes(self) -> int:
        if self.mode == "youtube":
            rs_data = self.rs_codewords_per_frame * (255 - self.rs_nsym)
            return max(0, rs_data - YT_FRAME_HEADER_SIZE)
        if self.mode == "stego-perceptual":
            rs_data = self.rs_codewords_per_frame * (255 - self.rs_nsym)
            return max(0, rs_data - STG_FRAME_HEADER_SIZE)
        if self.mode in (
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
            "stego-videoseal",
            "stego-pixelseal",
        ):
            return self.packet_payload_bytes // max(1, self.frames_per_packet)
        if self.mode == "stego-sei":
            return SEI_NOMINAL_BYTES_PER_SEC // max(1, self.fps)
        if self.mode == "stego-audio":
            return 0
        return self.width * self.height * self.bpp

    @property
    def a_frame_bytes(self) -> int:
        if self.mode in (
            "youtube",
            "stego-sei",
            "stego-perceptual",
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
            "stego-videoseal",
            "stego-pixelseal",
        ):
            return 0
        if self.mode == "stego-audio":
            bps = round(74.0 * 48_000.0 / (174.0 * 256.0))
            return max(1, bps // max(1, self.fps))
        return self.samples_per_frame * self.channels * self.bps

    @property
    def frame_capacity_bytes(self) -> int:
        return self.v_frame_bytes + self.a_frame_bytes

    @property
    def video_bytes_per_sec(self) -> int:
        if self.mode in (
            "stego-dsss",
            "stego-jnd",
            "stego-chroma",
            "stego-temporal",
            "stego-stdm",
            "stego-jnd-wp",
            "stego-dwt-svd",
            "stego-iss",
            "stego-videoseal",
            "stego-pixelseal",
        ):
            return (self.packet_payload_bytes * self.fps) // max(1, self.frames_per_packet)
        return self.v_frame_bytes * self.fps

    @property
    def audio_bytes_per_sec(self) -> int:
        return self.a_frame_bytes * self.fps

    @property
    def total_bytes_per_sec(self) -> int:
        return self.video_bytes_per_sec + self.audio_bytes_per_sec

    @property
    def extension(self) -> str:
        return CONTAINER_EXT[self.container]


PRESETS: dict[str, EncodeConfig] = {
    "max": EncodeConfig(
        width=3840,
        height=2160,
        fps=60,
        pix_fmt="rgba64le",
        vcodec="rawvideo",
        container="nut",
        sample_rate=192000,
        channels=8,
        pcm_fmt="s32le",
        acodec="pcm_s32le",
    ),
    "8k-max": EncodeConfig(
        width=7680,
        height=4320,
        fps=60,
        pix_fmt="rgba64le",
        vcodec="rawvideo",
        container="nut",
        sample_rate=192000,
        channels=8,
        pcm_fmt="s32le",
        acodec="pcm_s32le",
    ),
    "1080p-raw": EncodeConfig(
        width=1920,
        height=1080,
        fps=60,
        pix_fmt="rgba64le",
        vcodec="rawvideo",
        container="nut",
        sample_rate=192000,
        channels=8,
        pcm_fmt="s32le",
        acodec="pcm_s32le",
    ),
    "mkv-lossless": EncodeConfig(
        width=3840,
        height=2160,
        fps=60,
        pix_fmt="rgba64le",
        vcodec="ffv1",
        container="matroska",
        sample_rate=192000,
        channels=8,
        pcm_fmt="s32le",
        acodec="pcm_s32le",
    ),
    "playable": EncodeConfig(
        width=1920,
        height=1080,
        fps=60,
        pix_fmt="rgb24",
        vcodec="ffv1",
        container="matroska",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="pcm_s16le",
    ),
    "youtube": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="aac",
        mode="youtube",
        block_size=8,
        rs_nsym=32,
        min_frames=30,
    ),
    "youtube-4k": EncodeConfig(
        width=3840,
        height=2160,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="aac",
        mode="youtube",
        block_size=8,
        rs_nsym=32,
        min_frames=30,
    ),
    "youtube-safe": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="aac",
        mode="youtube",
        block_size=16,
        rs_nsym=64,
        min_frames=30,
    ),
    "stego-sei": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="copy",
        mode="stego-sei",
        block_size=1,
        rs_nsym=0,
        min_frames=1,
    ),
    "stego-high": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="copy",
        mode="stego-perceptual",
        block_size=8,
        rs_nsym=48,
        min_frames=1,
        bits_per_block=3,
        qim_delta=22,
        crf=17,
    ),
    "stego-balanced": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="copy",
        mode="stego-perceptual",
        block_size=16,
        rs_nsym=64,
        min_frames=1,
        bits_per_block=3,
        qim_delta=24,
        crf=18,
    ),
    "stego-robust": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="copy",
        mode="stego-perceptual",
        block_size=16,
        rs_nsym=92,
        min_frames=1,
        bits_per_block=2,
        qim_delta=30,
        crf=18,
    ),
    "stego-stealth": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="s16le",
        acodec="copy",
        mode="stego-perceptual",
        block_size=16,
        rs_nsym=96,
        min_frames=1,
        bits_per_block=2,
        qim_delta=12,
        crf=16,
        smooth=True,
    ),
    "stego-dsss": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-dsss", block_size=8, rs_nsym=96,
        min_frames=48, bits_per_block=1, qim_delta=0, crf=18, smooth=True,
    ),
    "stego-jnd": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-jnd", block_size=16, rs_nsym=96,
        min_frames=48, bits_per_block=1, qim_delta=160, crf=17, smooth=True,
    ),
    "stego-chroma": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-chroma", block_size=8, rs_nsym=96,
        min_frames=32, bits_per_block=1, qim_delta=80, crf=17, smooth=True,
    ),
    "stego-temporal": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-temporal", block_size=8, rs_nsym=96,
        min_frames=48, bits_per_block=2, qim_delta=4, crf=17, smooth=True,
    ),
    "stego-audio": EncodeConfig(
        width=1920,
        height=1080,
        fps=30,
        pix_fmt="yuv420p",
        vcodec="libx264",
        container="mp4",
        sample_rate=48000,
        channels=2,
        pcm_fmt="f32le",
        acodec="aac",
        mode="stego-audio",
        block_size=1,
        rs_nsym=32,
        min_frames=1,
        bits_per_block=0,
        qim_delta=0,
        crf=18,
        smooth=False,
    ),
    "stego-stdm": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-stdm", block_size=16, rs_nsym=96,
        min_frames=48, bits_per_block=1, qim_delta=128, crf=17, smooth=True,
    ),
    "stego-jnd-wp": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-jnd-wp", block_size=16, rs_nsym=116,
        min_frames=60, bits_per_block=1, qim_delta=128, crf=17, smooth=True,
    ),
    "stego-dwt-svd": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-dwt-svd", block_size=8, rs_nsym=116,
        min_frames=48, bits_per_block=1, qim_delta=64, crf=17, smooth=True,
    ),
    "stego-iss": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-iss", block_size=8, rs_nsym=112,
        min_frames=48, bits_per_block=1, qim_delta=0, crf=17, smooth=True,
    ),
    "stego-videoseal": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-videoseal", block_size=16, rs_nsym=12,
        min_frames=132, bits_per_block=0, qim_delta=0, crf=18, smooth=True,
    ),
    "stego-pixelseal": EncodeConfig(
        width=1920, height=1080, fps=30, pix_fmt="yuv420p", vcodec="libx264",
        container="mp4", sample_rate=48000, channels=2, pcm_fmt="s16le",
        acodec="copy", mode="stego-pixelseal", block_size=16, rs_nsym=12,
        min_frames=132, bits_per_block=0, qim_delta=0, crf=18, smooth=True,
    ),
}


def build_config(
    preset: str = "max",
    *,
    width: int | None = None,
    height: int | None = None,
    fps: int | None = None,
    pix_fmt: str | None = None,
    vcodec: str | None = None,
    container: str | None = None,
    sample_rate: int | None = None,
    channels: int | None = None,
    pcm_fmt: str | None = None,
    mode: str | None = None,
    block_size: int | None = None,
    rs_nsym: int | None = None,
    min_frames: int | None = None,
    bits_per_block: int | None = None,
    qim_delta: int | None = None,
    crf: int | None = None,
    smooth: bool | None = None,
) -> EncodeConfig:
    if preset not in PRESETS:
        raise ValueError(f"Unknown preset {preset!r}. Available: {sorted(PRESETS)}")
    base = PRESETS[preset]
    resolved_mode = mode if mode is not None else base.mode
    resolved_pcm = pcm_fmt if pcm_fmt is not None else base.pcm_fmt
    if resolved_mode in (
        "youtube",
        "stego-sei",
        "stego-perceptual",
        "stego-dsss",
        "stego-jnd",
        "stego-chroma",
        "stego-temporal",
        "stego-audio",
        "stego-stdm",
        "stego-jnd-wp",
        "stego-dwt-svd",
        "stego-iss",
        "stego-videoseal",
        "stego-pixelseal",
    ):
        resolved_acodec = base.acodec
    else:
        if resolved_pcm not in PCM_FMT_TO_ACODEC:
            raise ValueError(
                f"Unsupported pcm_fmt {resolved_pcm!r}. Supported: {sorted(PCM_FMT_BPS)}"
            )
        resolved_acodec = PCM_FMT_TO_ACODEC[resolved_pcm]
    cfg = EncodeConfig(
        width=width if width is not None else base.width,
        height=height if height is not None else base.height,
        fps=fps if fps is not None else base.fps,
        pix_fmt=pix_fmt if pix_fmt is not None else base.pix_fmt,
        vcodec=vcodec if vcodec is not None else base.vcodec,
        container=container if container is not None else base.container,
        sample_rate=sample_rate if sample_rate is not None else base.sample_rate,
        channels=channels if channels is not None else base.channels,
        pcm_fmt=resolved_pcm,
        acodec=resolved_acodec,
        mode=resolved_mode,
        block_size=block_size if block_size is not None else base.block_size,
        rs_nsym=rs_nsym if rs_nsym is not None else base.rs_nsym,
        min_frames=min_frames if min_frames is not None else base.min_frames,
        bits_per_block=bits_per_block if bits_per_block is not None else base.bits_per_block,
        qim_delta=qim_delta if qim_delta is not None else base.qim_delta,
        crf=crf if crf is not None else base.crf,
        smooth=smooth if smooth is not None else base.smooth,
    )
    cfg.validate()
    return cfg

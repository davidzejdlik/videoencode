"""Command-line interface for videoencode."""

from __future__ import annotations

import argparse
import dataclasses
import getpass
import json
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

from . import __version__
from .presets import CONTAINER_EXT, PCM_FMT_BPS, PIX_FMT_BPP, PRESETS, SUPPORTED_VCODECS, build_config
from .raw_codec import decode_file, encode_file, inspect_video
from .stego_dct import decode_perceptual_video, encode_perceptual_file, inspect_perceptual_video
from .stego_envelope import EnvelopeAuthError, generate_keyfile
from .stego_sei import decode_sei_video, encode_sei_file, has_sei_payload, inspect_sei_video
from .youtube_codec import decode_youtube_file, detect_youtube_profile, encode_youtube_file, inspect_youtube_video
from .youtube_dl import download_youtube_video, is_url


def _fmt_bytes(num: float) -> str:
    units = ("B", "KiB", "MiB", "GiB", "TiB")
    val = float(num)
    for unit in units:
        if abs(val) < 1024.0 or unit == units[-1]:
            if unit == "B":
                return f"{int(val):,} B"
            return f"{val:,.2f} {unit}"
        val /= 1024.0
    return f"{num:,.2f} B"


def _fmt_bytes_si(num: float) -> str:
    units = ("B", "KB", "MB", "GB", "TB")
    val = float(num)
    for unit in units:
        if abs(val) < 1000.0 or unit == units[-1]:
            if unit == "B":
                return f"{int(val):,} B"
            return f"{val:,.2f} {unit}"
        val /= 1000.0
    return f"{num:,.2f} B"


def _fmt_bps(bps: float) -> str:
    if bps >= 1e9:
        return f"{bps / 1e9:,.3f} Gbps"
    if bps >= 1e6:
        return f"{bps / 1e6:,.2f} Mbps"
    if bps >= 1e3:
        return f"{bps / 1e3:,.2f} kbps"
    return f"{bps:,.0f} bps"


def _add_config_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--preset",
        default="max",
        choices=sorted(PRESETS.keys()),
        help="Encoding preset (default: max)",
    )
    parser.add_argument("--width", type=int, help="Video width in pixels")
    parser.add_argument("--height", type=int, help="Video height in pixels")
    parser.add_argument("--fps", type=int, help="Video frames per second")
    parser.add_argument("--pix-fmt", choices=sorted(PIX_FMT_BPP.keys()), help="Raw pixel format")
    parser.add_argument("--vcodec", choices=sorted(SUPPORTED_VCODECS), help="Video codec")
    parser.add_argument("--container", choices=sorted(CONTAINER_EXT.keys()), help="Output container")
    parser.add_argument("--sample-rate", type=int, help="Audio sample rate in Hz")
    parser.add_argument("--channels", type=int, help="Number of audio channels")
    parser.add_argument("--pcm-fmt", choices=sorted(PCM_FMT_BPS.keys()), help="Audio PCM sample format")


def _config_from_args(args: argparse.Namespace):
    return build_config(
        preset=args.preset,
        width=args.width,
        height=args.height,
        fps=args.fps,
        pix_fmt=args.pix_fmt,
        vcodec=args.vcodec,
        container=args.container,
        sample_rate=args.sample_rate,
        channels=args.channels,
        pcm_fmt=args.pcm_fmt,
        crf=getattr(args, "crf", None),
    )


def _resolve_secret_args(args: argparse.Namespace) -> tuple[str | None, Path | None]:
    password = getattr(args, "password", None)
    prompt = getattr(args, "password_prompt", False)
    keyfile_arg = getattr(args, "keyfile", None)
    keyfile = Path(keyfile_arg) if keyfile_arg else None
    if prompt:
        if keyfile is not None:
            raise ValueError("Specify either --password-prompt or --keyfile, not both")
        password = getpass.getpass("Passphrase: ")
    if password == "":
        password = None
    return password, keyfile


def _stderr_progress_emitter(event: dict) -> None:
    sys.stderr.write(f"PROGRESS:{json.dumps(event)}\n")
    sys.stderr.flush()


def _probe_once(video_path: Path) -> tuple[dict[str, Any], dict[str, Any]] | None:
    ffprobe = shutil.which("ffprobe")
    if not ffprobe:
        return None
    cmd = [
        ffprobe,
        "-v",
        "error",
        "-show_format",
        "-show_streams",
        "-of",
        "json",
        str(video_path),
    ]
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        return None
    try:
        data = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None

    streams = data.get("streams", [])
    fmt = data.get("format", {})
    v_stream = next((s for s in streams if s.get("codec_type") == "video"), None)
    if v_stream is None:
        return None
    a_stream = next((s for s in streams if s.get("codec_type") == "audio"), None)

    fps = 30
    rate_str = v_stream.get("r_frame_rate") or v_stream.get("avg_frame_rate")
    if rate_str and "/" in rate_str:
        num_s, den_s = rate_str.split("/", 1)
        try:
            num, den = int(num_s), int(den_s)
            if den > 0 and num > 0:
                fps = max(1, round(num / den))
        except ValueError:
            pass

    nb_frames_raw = v_stream.get("nb_frames")
    nb_frames = int(nb_frames_raw) if nb_frames_raw and str(nb_frames_raw).isdigit() else None

    try:
        width = int(v_stream["width"])
        height = int(v_stream["height"])
    except (KeyError, ValueError, TypeError):
        return None

    info: dict[str, Any] = {
        "video_path": str(video_path),
        "container": fmt.get("format_name", ""),
        "file_size_bytes": int(fmt.get("size", video_path.stat().st_size)),
        "duration_sec": float(fmt["duration"]) if fmt.get("duration") is not None else None,
        "width": width,
        "height": height,
        "fps": fps,
        "pix_fmt": str(v_stream.get("pix_fmt", "yuv420p")),
        "vcodec": str(v_stream.get("codec_name", "")),
        "nb_frames": nb_frames,
        "sample_rate": int(a_stream["sample_rate"]) if a_stream and a_stream.get("sample_rate") else 0,
        "channels": int(a_stream["channels"]) if a_stream and a_stream.get("channels") else 0,
        "acodec": str(a_stream.get("codec_name", "")) if a_stream else "",
        "tags": fmt.get("tags") or {},
        "v_tags": v_stream.get("tags") or {},
    }
    return data, info


def _is_raw_from_probe(raw_data: dict[str, Any]) -> bool:
    fmt_tags = {k.lower(): v for k, v in (raw_data.get("format", {}).get("tags") or {}).items()}
    if "venc_pix_fmt" in fmt_tags:
        return True
    for s in raw_data.get("streams", []):
        if s.get("codec_type") == "video":
            v_tags = {k.lower(): v for k, v in (s.get("tags") or {}).items()}
            if "venc_pix_fmt" in v_tags:
                return True
            if s.get("codec_name") in ("rawvideo", "ffv1"):
                return True
    return False


def _is_raw_container(video_path: Path) -> bool:
    probed = _probe_once(video_path)
    if probed is None:
        return True
    return _is_raw_from_probe(probed[0])


def _cmd_encode(args: argparse.Namespace) -> int:
    cfg = _config_from_args(args)
    progress_cb = _stderr_progress_emitter if args.progress else None

    if cfg.mode in ("stego-sei", "stego-perceptual"):
        if not args.cover:
            raise ValueError(f"Preset {args.preset!r} requires --cover <video_file>")
        if args.text is None and args.input is None:
            raise ValueError("Provide either an input file path or --text <message>")
        if args.text is not None and args.input is not None:
            raise ValueError("Specify either an input file path or --text, not both")

        password, keyfile = _resolve_secret_args(args)
        if password is None and keyfile is None:
            print(
                "warning: embedding without encryption (use --password or --keyfile for safe recipient decoding)",
                file=sys.stderr,
            )

        cover_path = Path(args.cover)
        if args.output:
            out_path = Path(args.output)
        else:
            out_path = cover_path.with_name(f"{cover_path.stem}_stego.mp4")

        if cfg.mode == "stego-sei":
            stats = encode_sei_file(
                args.input,
                cover_path,
                out_path,
                text_data=args.text,
                password=password,
                keyfile=keyfile,
                progress_cb=progress_cb,
            )
        else:
            stats = encode_perceptual_file(
                args.input,
                cover_path,
                out_path,
                cfg,
                text_data=args.text,
                password=password,
                keyfile=keyfile,
                repeats=args.repeats,
                crf=args.crf,
                progress_cb=progress_cb,
            )

        if args.json:
            payload = {**stats, "config": dataclasses.asdict(cfg)}
            print(json.dumps(payload, indent=2))
            return 0
        print(f"Encoded:     {stats['input_path']} -> {stats['output_path']}")
        print(f"Cover:       {stats['cover_path']}")
        print(f"Mode:        {stats['stego_mode']} ({'zero-reencode SEI' if cfg.mode == 'stego-sei' else f'QIM {cfg.block_size}x{cfg.block_size} {cfg.bits_per_block}b/blk d={cfg.qim_delta} RS(255,{255 - cfg.rs_nsym})'})")
        enc_label = "AES-256-GCM" if stats["encrypted"] else "NONE (unencrypted)"
        print(f"Security:    {enc_label} | compression={stats['compression']}")
        print(f"Payload:     {_fmt_bytes(stats['input_size'])} -> {_fmt_bytes(stats['stored_size'])} stored ({_fmt_bytes(stats['envelope_size'])} envelope)")
        print(f"Output:      {_fmt_bytes(stats['output_size'])} ({stats['output_size']:,} B)")
        if "unique_payload_frames" in stats:
            print(f"Embedding:   {stats['unique_payload_frames']} unique / {stats['embedded_frames']} embedded / {stats['frames']} total frames (repeats={stats['repeats']})")
        else:
            print(f"Embedding:   {stats['sei_chunks']} SEI chunks across {stats['frames']} video frames")
        print(f"SHA-256:     {stats['sha256_hex']}")
        print(f"Elapsed:     {stats['elapsed_sec']:.3f} s")
        return 0

    if args.input is None:
        raise ValueError("Missing input file path")
    in_path = Path(args.input)
    if args.output:
        out_path = Path(args.output)
    else:
        out_path = in_path.with_name(f"{in_path.name}{cfg.extension}")

    if cfg.mode == "youtube":
        stats = encode_youtube_file(in_path, out_path, cfg, progress_cb=progress_cb)
    else:
        stats = encode_file(in_path, out_path, cfg, progress_cb=progress_cb)
    c = stats["config"]
    if args.json:
        payload = {**stats, "config": dataclasses.asdict(c)}
        print(json.dumps(payload, indent=2))
        return 0
    print(f"Encoded:   {stats['input_path']} -> {stats['output_path']}")
    if c.mode == "youtube":
        print(
            f"Format:    {c.width}x{c.height} @ {c.fps} fps | {c.vcodec} ({c.container}) | "
            f"block={c.block_size}x{c.block_size} RS(255,{255 - c.rs_nsym})"
        )
        print(f"Audio:     silent {c.sample_rate} Hz {c.channels} ch ({c.acodec})")
    else:
        print(f"Format:    {c.width}x{c.height} @ {c.fps} fps | {c.pix_fmt} ({c.vcodec}) | {c.container}")
        print(f"Audio:     {c.sample_rate} Hz | {c.channels} ch | {c.pcm_fmt} ({c.acodec})")
    print(f"Input:     {_fmt_bytes(stats['input_size'])} ({stats['input_size']:,} B)")
    print(f"Output:    {_fmt_bytes(stats['output_size'])} ({stats['output_size']:,} B)")
    print(f"Frames:    {stats['frames']} ({stats['duration_sec']:.3f} s)")
    print(
        f"Payload:   video={stats['video_payload_bytes']:,} B | "
        f"audio={stats['audio_payload_bytes']:,} B | header={stats['header_bytes']:,} B"
    )
    print(
        f"Bitrate:   total={_fmt_bps(stats['total_bps'])} "
        f"({_fmt_bytes_si(c.total_bytes_per_sec)}/s) "
        f"[video={_fmt_bps(stats['video_bps'])}, audio={_fmt_bps(stats['audio_bps'])}]"
    )
    print(f"SHA-256:   {stats['sha256_hex']}")
    print(f"Elapsed:   {stats['elapsed_sec']:.3f} s")
    return 0


def _decode_any_local(
    local_path: Path,
    output: str | None,
    *,
    force: bool,
    password: str | None,
    keyfile: Path | None,
    progress_cb,
) -> dict:
    probed = _probe_once(local_path)
    if probed is None:
        return decode_file(local_path, output, force=force, progress_cb=progress_cb)
    raw_json, info = probed
    # 1. Raw / FFV1 container
    if _is_raw_from_probe(raw_json):
        return decode_file(
            local_path,
            output,
            force=force,
            probe_data=raw_json,
            progress_cb=progress_cb,
        )
    # 2. SEI bitstream stego (fast stream-copy probe)
    if info["vcodec"] in ("h264", "hevc") and has_sei_payload(local_path, stream_info=info):
        return decode_sei_video(
            local_path,
            output,
            force=force,
            password=password,
            keyfile=keyfile,
            stream_info=info,
            progress_cb=progress_cb,
        )
    # 3. Fast 1-frame check for unencrypted YouTube luma-block videos
    if password is None and keyfile is None:
        try:
            detect_youtube_profile(local_path, max_probe_frames=1, stream_info=info)
        except ValueError:
            pass
        else:
            return decode_youtube_file(
                local_path,
                output,
                force=force,
                stream_info=info,
                progress_cb=progress_cb,
            )
    # 4. Perceptual QIM stego
    try:
        return decode_perceptual_video(
            local_path,
            output,
            force=force,
            password=password,
            keyfile=keyfile,
            stream_info=info,
            progress_cb=progress_cb,
        )
    except EnvelopeAuthError:
        raise
    except ValueError as qim_err:
        # 5. Synthetic YouTube luma-block fallback (preserves leading-black-frame recovery)
        try:
            return decode_youtube_file(
                local_path,
                output,
                force=force,
                stream_info=info,
                progress_cb=progress_cb,
            )
        except ValueError:
            raise qim_err


def _inspect_any_local(
    local_path: Path,
    *,
    password: str | None,
    keyfile: Path | None,
) -> tuple[str, dict]:
    probed = _probe_once(local_path)
    if probed is None:
        return "raw", inspect_video(local_path)
    raw_json, info = probed
    if _is_raw_from_probe(raw_json):
        return "raw", inspect_video(local_path, probe_data=raw_json)
    if info["vcodec"] in ("h264", "hevc") and has_sei_payload(local_path, stream_info=info):
        return "stego-sei", inspect_sei_video(
            local_path,
            password=password,
            keyfile=keyfile,
            stream_info=info,
        )
    if password is None and keyfile is None:
        try:
            detect_youtube_profile(local_path, max_probe_frames=1, stream_info=info)
        except ValueError:
            pass
        else:
            return "youtube", inspect_youtube_video(local_path, stream_info=info)
    try:
        return "stego-perceptual", inspect_perceptual_video(
            local_path,
            password=password,
            keyfile=keyfile,
            stream_info=info,
        )
    except EnvelopeAuthError:
        raise
    except ValueError as qim_err:
        try:
            return "youtube", inspect_youtube_video(local_path, stream_info=info)
        except ValueError:
            raise qim_err


def _cmd_decode(args: argparse.Namespace) -> int:
    progress_cb = _stderr_progress_emitter if args.progress else None
    password, keyfile = _resolve_secret_args(args)
    source = args.video
    if is_url(source):
        with tempfile.TemporaryDirectory(prefix="videoencode_yt_") as td:
            downloaded, _dl_info = download_youtube_video(source, td, progress_cb=progress_cb)
            stats = _decode_any_local(
                downloaded,
                args.output,
                force=args.force,
                password=password,
                keyfile=keyfile,
                progress_cb=progress_cb,
            )
            stats["video_path"] = source
            stats["stream"]["video_path"] = source
    else:
        stats = _decode_any_local(
            Path(source),
            args.output,
            force=args.force,
            password=password,
            keyfile=keyfile,
            progress_cb=progress_cb,
        )

    s = stats["stream"]
    filename = stats["filename"] if "filename" in stats else stats["header"].filename
    if args.json:
        payload = {
            "video_path": stats["video_path"],
            "output_path": stats["output_path"],
            "file_size": stats["file_size"],
            "sha256_hex": stats["sha256_hex"],
            "frames_read": stats["frames_read"],
            "elapsed_sec": stats["elapsed_sec"],
            "filename": filename,
            "stream": s,
        }
        for key in (
            "rs_corrected_bytes",
            "duplicate_frames_skipped",
            "corrupt_frames_skipped",
            "stego_mode",
            "encrypted",
            "compression",
            "stored_size",
            "is_text",
            "text_preview",
        ):
            if key in stats:
                payload[key] = stats[key]
        print(json.dumps(payload, indent=2))
        return 0
    print(f"Decoded:   {stats['video_path']} -> {stats['output_path']}")
    print(
        f"Stream:    {s['width']}x{s['height']} @ {s['fps']} fps | {s['pix_fmt']} ({s['vcodec']}) | "
        f"{s['sample_rate']} Hz {s['channels']} ch {s['pcm_fmt']}"
    )
    if "stego_mode" in stats:
        enc_label = "AES-256-GCM VERIFIED" if stats.get("encrypted") else "unencrypted"
        print(
            f"Stego:     {stats['stego_mode']} | {enc_label} | compression={stats.get('compression', 'none')}"
        )
    print(f"Size:      {_fmt_bytes(stats['file_size'])} ({stats['file_size']:,} B)")
    print(f"Frames:    {stats['frames_read']}")
    if "rs_corrected_bytes" in stats:
        print(
            f"FEC Fixed: {stats['rs_corrected_bytes']:,} B "
            f"(dupes skipped: {stats['duplicate_frames_skipped']}, "
            f"corrupt skipped: {stats['corrupt_frames_skipped']})"
        )
    print(f"SHA-256:   {stats['sha256_hex']} (VERIFIED)")
    if stats.get("text_preview"):
        print(f"Text:      {stats['text_preview']!r}")
    print(f"Elapsed:   {stats['elapsed_sec']:.3f} s")
    return 0


def _cmd_info(args: argparse.Namespace) -> int:
    password, keyfile = _resolve_secret_args(args)
    source = args.video
    if is_url(source):
        with tempfile.TemporaryDirectory(prefix="videoencode_yt_") as td:
            downloaded, _dl_info = download_youtube_video(source, td)
            kind, info = _inspect_any_local(downloaded, password=password, keyfile=keyfile)
            info["stream"]["video_path"] = source
    else:
        kind, info = _inspect_any_local(Path(source), password=password, keyfile=keyfile)

    s = info["stream"]
    if kind in ("stego-sei", "stego-perceptual"):
        env = info["envelope"]
        if args.json:
            payload = {
                "stream": s,
                "header": {
                    "version": 1,
                    "flags": env.flags,
                    "file_size": env.orig_size,
                    "v_frame_bytes": s["v_frame_bytes"],
                    "a_frame_bytes": 0,
                    "sha256_hex": env.sha256_hex,
                    "filename": env.filename,
                    "header_len": 0,
                },
                "stego_mode": info["stego_mode"],
                "encrypted": env.is_encrypted,
                "compression": env.compression,
                "stored_size": env.stored_size,
                "is_text": env.is_text,
            }
            print(json.dumps(payload, indent=2))
            return 0
        print(f"File:      {s['video_path']} ({_fmt_bytes(s['file_size_bytes'])})")
        print(f"Container: {s['container']}")
        print(f"Stego:     {info['stego_mode']} | {'AES-256-GCM VERIFIED' if env.is_encrypted else 'unencrypted'} | compression={env.compression}")
        print(f"Video:     {s['width']}x{s['height']} @ {s['fps']} fps | {s['pix_fmt']} ({s['vcodec']}) | {s['pcm_fmt']}")
        print(f"Payload:   {env.filename} | {_fmt_bytes(env.orig_size)} ({env.orig_size:,} B) | stored={_fmt_bytes(env.stored_size)}")
        print(f"SHA-256:   {env.sha256_hex}")
        return 0

    h = info["header"]
    if args.json:
        payload = {
            "stream": s,
            "header": {
                "version": h.version,
                "flags": h.flags,
                "file_size": h.file_size,
                "v_frame_bytes": h.v_frame_bytes,
                "a_frame_bytes": h.a_frame_bytes,
                "sha256_hex": h.sha256_hex,
                "filename": h.filename,
                "header_len": h.header_len,
            },
        }
        print(json.dumps(payload, indent=2))
        return 0
    v_bps = s["v_frame_bytes"] * s["fps"] * 8
    a_bps = s["a_frame_bytes"] * s["fps"] * 8
    print(f"File:      {s['video_path']} ({_fmt_bytes(s['file_size_bytes'])})")
    print(f"Container: {s['container']}")
    print(
        f"Video:     {s['width']}x{s['height']} @ {s['fps']} fps | {s['pix_fmt']} ({s['vcodec']}) | "
        f"{s['v_frame_bytes']:,} B/frame ({_fmt_bps(v_bps)})"
    )
    print(
        f"Audio:     {s['sample_rate']} Hz | {s['channels']} ch | {s['pcm_fmt']} ({s['acodec']}) | "
        f"{s['a_frame_bytes']:,} B/frame ({_fmt_bps(a_bps)})"
    )
    print(f"Payload:   {h.filename} | {_fmt_bytes(h.file_size)} ({h.file_size:,} B)")
    print(f"Header:    v{h.version} | flags={h.flags} | {h.header_len} B")
    print(f"SHA-256:   {h.sha256_hex}")
    return 0


def _cmd_keygen(args: argparse.Namespace) -> int:
    out_path = generate_keyfile(args.output, force=args.force)
    if args.json:
        print(json.dumps({"keyfile_path": str(out_path)}, indent=2))
        return 0
    print(f"Generated 256-bit keyfile: {out_path} (mode 0600)")
    print("Share this keyfile with the recipient over a separate secure channel.")
    return 0


def _cmd_capacity(args: argparse.Namespace) -> int:
    cfg = _config_from_args(args)
    duration = float(args.duration)
    v_bps = cfg.video_bytes_per_sec * 8
    a_bps = cfg.audio_bytes_per_sec * 8
    total_bps = cfg.total_bytes_per_sec * 8
    total_bytes = cfg.total_bytes_per_sec * duration
    if args.json:
        payload = {
            "preset": args.preset,
            "duration_sec": duration,
            "v_frame_bytes": cfg.v_frame_bytes,
            "a_frame_bytes": cfg.a_frame_bytes,
            "frame_capacity_bytes": cfg.frame_capacity_bytes,
            "video_bytes_per_sec": cfg.video_bytes_per_sec,
            "audio_bytes_per_sec": cfg.audio_bytes_per_sec,
            "total_bytes_per_sec": cfg.total_bytes_per_sec,
            "video_bps": v_bps,
            "audio_bps": a_bps,
            "total_bps": total_bps,
            "total_bytes": int(total_bytes),
            "config": dataclasses.asdict(cfg),
        }
        print(json.dumps(payload, indent=2))
        return 0
    print(f"Preset:    {args.preset}")
    if cfg.mode == "youtube":
        print(
            f"Video:     {cfg.width}x{cfg.height} @ {cfg.fps} fps | {cfg.vcodec} in {cfg.container} | "
            f"block={cfg.block_size}x{cfg.block_size} ({cfg.grid_cols}x{cfg.grid_rows} grid) | "
            f"RS(255,{255 - cfg.rs_nsym}) x{cfg.rs_codewords_per_frame}"
        )
        print(f"Audio:     silent {cfg.sample_rate} Hz | {cfg.channels} ch | {cfg.acodec}")
    elif cfg.mode == "stego-sei":
        print(
            f"Mode:      zero-reencode H.264/HEVC SEI user_data_unregistered injection"
        )
        print(f"Note:      nominal 1 MB/s spread shown; actual limit is acceptable file-size growth")
    elif cfg.mode == "stego-perceptual":
        print(
            f"Video:     {cfg.width}x{cfg.height} @ {cfg.fps} fps | luma QIM {cfg.block_size}x{cfg.block_size} "
            f"({cfg.bits_per_block} b/blk, d={cfg.qim_delta}) | "
            f"RS(255,{255 - cfg.rs_nsym}) x{cfg.rs_codewords_per_frame}"
        )
        print(f"Audio:     copied untouched from cover video (-c:a copy)")
    else:
        print(
            f"Video:     {cfg.width}x{cfg.height} @ {cfg.fps} fps | {cfg.pix_fmt} ({cfg.bpp} B/px) | "
            f"{cfg.vcodec} in {cfg.container}"
        )
        print(
            f"Audio:     {cfg.sample_rate} Hz | {cfg.channels} ch | {cfg.pcm_fmt} ({cfg.bps} B/sample) | "
            f"{cfg.acodec} ({cfg.samples_per_frame:,} samples/frame)"
        )
    print(
        f"Per frame: video={cfg.v_frame_bytes:,} B | audio={cfg.a_frame_bytes:,} B | "
        f"total={cfg.frame_capacity_bytes:,} B ({_fmt_bytes(cfg.frame_capacity_bytes)})"
    )
    print(f"Video rate: {_fmt_bps(v_bps)} ({_fmt_bytes_si(cfg.video_bytes_per_sec)}/s)")
    print(f"Audio rate: {_fmt_bps(a_bps)} ({_fmt_bytes_si(cfg.audio_bytes_per_sec)}/s)")
    print(f"Total rate: {_fmt_bps(total_bps)} ({_fmt_bytes_si(cfg.total_bytes_per_sec)}/s)")
    print(
        f"Duration ({duration:g} s): {_fmt_bytes_si(total_bytes)} "
        f"({_fmt_bytes(total_bytes)}, {int(total_bytes):,} B)"
    )
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="videoencode",
        description="Lossless maximum-bitrate raw video + PCM audio file encoder/decoder.",
    )
    parser.add_argument("--version", action="version", version=f"%(prog)s {__version__}")
    sub = parser.add_subparsers(dest="command", required=True)

    p_enc = sub.add_parser("encode", help="Encode an input file (or hide it inside a cover video)")
    p_enc.add_argument("input", nargs="?", help="Path to input file (omit when using --text)")
    p_enc.add_argument("-o", "--output", help="Output container path (default: <input><ext>)")
    p_enc.add_argument("--cover", help="Existing cover video file (required for stego-* presets)")
    p_enc.add_argument("--text", help="Inline text message to hide instead of an input file")
    p_enc.add_argument("--password", help="Passphrase for AES-256-GCM encryption (stego modes)")
    p_enc.add_argument("--password-prompt", action="store_true", help="Prompt interactively for passphrase")
    p_enc.add_argument("--keyfile", help="Path to 256-bit keyfile for AES-256-GCM encryption")
    p_enc.add_argument("--repeats", type=int, default=2, help="Max frame repeats for perceptual stego (default: 2)")
    p_enc.add_argument("--crf", type=int, help="x264 CRF quality override for perceptual stego")
    p_enc.add_argument("--json", action="store_true", help="Emit JSON output")
    p_enc.add_argument("--progress", action="store_true", help="Emit PROGRESS JSON lines to stderr")
    _add_config_args(p_enc)
    p_enc.set_defaults(func=_cmd_encode)

    p_dec = sub.add_parser("decode", help="Decode and verify a file or hidden stego payload from a video")
    p_dec.add_argument("video", help="Path to encoded video container or URL")
    p_dec.add_argument("-o", "--output", help="Output file or directory (default: original filename)")
    p_dec.add_argument("--force", action="store_true", help="Overwrite existing output file")
    p_dec.add_argument("--password", help="Passphrase to decrypt encrypted stego payload")
    p_dec.add_argument("--password-prompt", action="store_true", help="Prompt interactively for passphrase")
    p_dec.add_argument("--keyfile", help="Path to 256-bit keyfile to decrypt stego payload")
    p_dec.add_argument("--json", action="store_true", help="Emit JSON output")
    p_dec.add_argument("--progress", action="store_true", help="Emit PROGRESS JSON lines to stderr")
    p_dec.set_defaults(func=_cmd_decode)

    p_info = sub.add_parser("info", help="Inspect container streams and embedded payload header")
    p_info.add_argument("video", help="Path to encoded video container or URL")
    p_info.add_argument("--password", help="Passphrase to decrypt encrypted stego payload")
    p_info.add_argument("--password-prompt", action="store_true", help="Prompt interactively for passphrase")
    p_info.add_argument("--keyfile", help="Path to 256-bit keyfile to decrypt stego payload")
    p_info.add_argument("--json", action="store_true", help="Emit JSON output")
    p_info.set_defaults(func=_cmd_info)

    p_key = sub.add_parser("keygen", help="Generate a 256-bit random keyfile (chmod 0600) for stego encryption")
    p_key.add_argument("-o", "--output", required=True, help="Output keyfile path")
    p_key.add_argument("--force", action="store_true", help="Overwrite existing keyfile")
    p_key.add_argument("--json", action="store_true", help="Emit JSON output")
    p_key.set_defaults(func=_cmd_keygen)

    p_cap = sub.add_parser("capacity", help="Calculate theoretical raw bitrate and capacity")
    p_cap.add_argument(
        "--duration",
        type=float,
        default=1.0,
        help="Duration in seconds to calculate total capacity for (default: 1)",
    )
    p_cap.add_argument("--json", action="store_true", help="Emit JSON output")
    _add_config_args(p_cap)
    p_cap.set_defaults(func=_cmd_capacity)

    return parser


def main(argv: list[str] | None = None) -> int:
    def _handle_sigterm(_signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt()

    prev_handler = None
    installed = False
    try:
        prev_handler = signal.signal(signal.SIGTERM, _handle_sigterm)
        installed = True
    except ValueError:
        pass
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return args.func(args)
    except KeyboardInterrupt:
        print("error: interrupted", file=sys.stderr)
        return 130
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    finally:
        if installed:
            signal.signal(signal.SIGTERM, prev_handler)

"""Raw maximum-bitrate video + audio encoder, prober, inspector, and decoder."""

from __future__ import annotations

import hashlib
import json
import math
import os
import shutil
import subprocess
import threading
import time
from collections.abc import Callable
from fractions import Fraction
from pathlib import Path
from typing import Any, BinaryIO

from .presets import PCM_FMT_BPS, PIX_FMT_BPP, EncodeConfig
from .protocol import PayloadHeader, compute_file_sha256, pack_header, unpack_header


def _require_tool(name: str) -> str:
    path = shutil.which(name)
    if not path:
        raise RuntimeError(f"Required tool {name!r} was not found on PATH")
    return path


def read_exact(stream: BinaryIO, n: int) -> bytes:
    """Read up to n bytes from stream, looping until n bytes or EOF."""
    if n <= 0:
        return b""
    chunks: list[bytes] = []
    remaining = n
    while remaining > 0:
        chunk = stream.read(remaining)
        if not chunk:
            break
        chunks.append(chunk)
        remaining -= len(chunk)
    if len(chunks) == 1:
        return chunks[0]
    return b"".join(chunks)


def _write_pipe_all(pipe: BinaryIO, data: bytes | bytearray | memoryview) -> None:
    mv = memoryview(data)
    total = len(mv)
    written = 0
    while written < total:
        n = pipe.write(mv[written:])
        if n is None or n == 0:
            raise BrokenPipeError("Pipe write returned 0 bytes")
        written += n


def _audio_stream_worker(
    fd: int,
    in_path: Path,
    file_size: int,
    v_frame_bytes: int,
    a_frame_bytes: int,
    header_len: int,
    total_frames: int,
    errors: list[BaseException],
    abort_event: threading.Event,
    state: dict[str, int],
    state_lock: threading.Lock,
) -> None:
    first_v_payload_cap = v_frame_bytes - header_len
    frame_cap = a_frame_bytes + v_frame_bytes
    frame0_cap = a_frame_bytes + first_v_payload_cap
    audio_payload = 0
    try:
        with os.fdopen(fd, "wb", buffering=0) as pipe, open(in_path, "rb") as src:
            for frame_idx in range(total_frames):
                if abort_event.is_set():
                    break
                offset = 0 if frame_idx == 0 else frame0_cap + (frame_idx - 1) * frame_cap
                if offset < file_size:
                    src.seek(offset)
                    chunk = read_exact(src, min(a_frame_bytes, file_size - offset))
                else:
                    chunk = b""
                if chunk:
                    audio_payload += len(chunk)
                    with state_lock:
                        state["bytes_done"] += len(chunk)
                _write_pipe_all(pipe, _zero_pad(chunk, a_frame_bytes))
        with state_lock:
            state["audio_payload_bytes"] = audio_payload
    except BaseException as exc:
        errors.append(exc)
        abort_event.set()


def _video_stream_worker(
    fd: int,
    in_path: Path,
    file_size: int,
    header: bytes,
    v_frame_bytes: int,
    a_frame_bytes: int,
    total_frames: int,
    errors: list[BaseException],
    abort_event: threading.Event,
    state: dict[str, int],
    state_lock: threading.Lock,
    progress_cb: Callable[[dict[str, Any]], None] | None,
    t0: float,
) -> None:
    header_len = len(header)
    first_v_payload_cap = v_frame_bytes - header_len
    frame_cap = a_frame_bytes + v_frame_bytes
    frame0_cap = a_frame_bytes + first_v_payload_cap
    video_payload = 0
    t_enc_start = time.perf_counter()
    last_emit = 0.0
    try:
        with os.fdopen(fd, "wb", buffering=0) as pipe, open(in_path, "rb") as src:
            for frame_idx in range(total_frames):
                if abort_event.is_set():
                    break
                if frame_idx == 0:
                    offset = a_frame_bytes
                    if offset < file_size:
                        src.seek(offset)
                        chunk = read_exact(src, min(first_v_payload_cap, file_size - offset))
                    else:
                        chunk = b""
                    frame_bytes = header + _zero_pad(chunk, first_v_payload_cap)
                else:
                    offset = frame0_cap + (frame_idx - 1) * frame_cap + a_frame_bytes
                    if offset < file_size:
                        src.seek(offset)
                        chunk = read_exact(src, min(v_frame_bytes, file_size - offset))
                    else:
                        chunk = b""
                    frame_bytes = _zero_pad(chunk, v_frame_bytes)

                if chunk:
                    video_payload += len(chunk)
                    with state_lock:
                        state["bytes_done"] += len(chunk)

                _write_pipe_all(pipe, frame_bytes)

                frames_now = frame_idx + 1
                if progress_cb is not None:
                    now = time.monotonic()
                    if frame_idx == 0 or frames_now >= total_frames or (now - last_emit >= 0.1):
                        last_emit = now
                        with state_lock:
                            bytes_done = min(file_size, state["bytes_done"])
                        elapsed = time.perf_counter() - t0
                        enc_elapsed = max(1e-6, time.perf_counter() - t_enc_start)
                        frac = (bytes_done / file_size) if file_size > 0 else 1.0
                        pct = 10.0 + 85.0 * min(1.0, frac)
                        _emit_progress(
                            progress_cb,
                            {
                                "phase": "encoding",
                                "frame": frames_now,
                                "total_frames": total_frames,
                                "bytes_done": bytes_done,
                                "total_bytes": file_size,
                                "percent": round(pct, 1),
                                "elapsed_sec": round(elapsed, 3),
                                "throughput_bytes_per_sec": round(bytes_done / enc_elapsed, 1),
                                "message": f"Encoding frame {frames_now}/{total_frames}",
                            },
                        )
        with state_lock:
            state["video_payload_bytes"] = video_payload
    except BaseException as exc:
        errors.append(exc)
        abort_event.set()


def _zero_pad(data: bytes, target_len: int) -> bytes:
    if len(data) == target_len:
        return data
    if len(data) > target_len:
        raise ValueError(f"Chunk length {len(data)} exceeds target {target_len}")
    return data + bytes(target_len - len(data))


def _format_rate_fps(rate_str: str) -> int:
    frac = Fraction(rate_str)
    if frac.denominator == 1:
        return frac.numerator
    return round(float(frac))


def _get_tag_case_insensitive(tags: dict[str, Any], key: str) -> str | None:
    target = key.lower()
    for k, v in tags.items():
        if k.lower() == target and v is not None:
            return str(v)
    return None


def _emit_progress(
    progress_cb: Callable[[dict[str, Any]], None] | None,
    event: dict[str, Any],
) -> None:
    if progress_cb is not None:
        progress_cb(event)


def _calc_total_frames(
    file_size: int,
    header_len: int,
    v_frame_bytes: int,
    a_frame_bytes: int,
) -> int:
    frame0_cap = a_frame_bytes + (v_frame_bytes - header_len)
    if file_size <= frame0_cap:
        return 1
    frame_cap = a_frame_bytes + v_frame_bytes
    return 1 + math.ceil((file_size - frame0_cap) / frame_cap)


def encode_file(
    input_path: str | Path,
    output_path: str | Path,
    config: EncodeConfig,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Encode a file losslessly into a container holding raw/lossless video + PCM audio."""
    config.validate()
    ffmpeg = _require_tool("ffmpeg")

    in_path = Path(input_path)
    out_path = Path(output_path)
    if not in_path.is_file():
        raise FileNotFoundError(f"Input file not found: {in_path}")
    out_path.parent.mkdir(parents=True, exist_ok=True)

    t0 = time.perf_counter()

    def _on_hash(done: int, total: int) -> None:
        pct = 10.0 * (done / total) if total > 0 else 10.0
        _emit_progress(
            progress_cb,
            {
                "phase": "hashing",
                "bytes_done": done,
                "total_bytes": total,
                "percent": round(pct, 1),
                "elapsed_sec": round(time.perf_counter() - t0, 3),
                "message": "Hashing input (SHA-256)...",
            },
        )

    file_size, sha256_digest = compute_file_sha256(in_path, progress_cb=_on_hash if progress_cb else None)
    header = pack_header(
        file_size=file_size,
        v_frame_bytes=config.v_frame_bytes,
        a_frame_bytes=config.a_frame_bytes,
        sha256=sha256_digest,
        filename=in_path.name,
    )

    vr, vw = os.pipe()
    ar, aw = os.pipe()

    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        config.pix_fmt,
        "-s",
        f"{config.width}x{config.height}",
        "-r",
        str(config.fps),
        "-i",
        f"pipe:{vr}",
        "-f",
        config.pcm_fmt,
        "-ar",
        str(config.sample_rate),
        "-ac",
        str(config.channels),
        "-i",
        f"pipe:{ar}",
        "-c:v",
        config.vcodec,
    ]
    if config.vcodec == "ffv1":
        cmd.extend(["-level", "3", "-threads", "0", "-slices", "16"])
    elif config.vcodec == "rawvideo" and config.container == "matroska":
        cmd.extend(["-allow_raw_vfw", "1"])

    cmd.extend(
        [
            "-c:a",
            config.acodec,
            "-metadata",
            f"venc_pix_fmt={config.pix_fmt}",
            "-metadata",
            f"venc_pcm_fmt={config.pcm_fmt}",
            "-metadata",
            f"venc_fps={config.fps}",
            "-f",
            config.container,
            "-y",
            str(out_path),
        ]
    )

    v_frame_bytes = config.v_frame_bytes
    a_frame_bytes = config.a_frame_bytes
    header_len = len(header)
    total_frames = _calc_total_frames(file_size, header_len, v_frame_bytes, a_frame_bytes)

    proc: subprocess.Popen[bytes] | None = None
    abort_event = threading.Event()
    v_errors: list[BaseException] = []
    a_errors: list[BaseException] = []
    stderr_chunks: list[bytes] = []
    state: dict[str, int] = {
        "bytes_done": 0,
        "audio_payload_bytes": 0,
        "video_payload_bytes": 0,
    }
    state_lock = threading.Lock()

    def _drain_stderr(stream: BinaryIO | None) -> None:
        if stream is None:
            return
        while True:
            data = stream.read(65536)
            if not data:
                break
            stderr_chunks.append(data)

    try:
        proc = subprocess.Popen(
            cmd,
            pass_fds=(vr, ar),
            stderr=subprocess.PIPE,
        )
    except BaseException:
        for fd in (vr, vw, ar, aw):
            try:
                os.close(fd)
            except OSError:
                pass
        raise
    else:
        os.close(vr)
        os.close(ar)

    t_v = threading.Thread(
        target=_video_stream_worker,
        args=(
            vw,
            in_path,
            file_size,
            header,
            v_frame_bytes,
            a_frame_bytes,
            total_frames,
            v_errors,
            abort_event,
            state,
            state_lock,
            progress_cb,
            t0,
        ),
        daemon=True,
    )
    t_a = threading.Thread(
        target=_audio_stream_worker,
        args=(
            aw,
            in_path,
            file_size,
            v_frame_bytes,
            a_frame_bytes,
            header_len,
            total_frames,
            a_errors,
            abort_event,
            state,
            state_lock,
        ),
        daemon=True,
    )
    t_err = threading.Thread(target=_drain_stderr, args=(proc.stderr,), daemon=True)
    t_v.start()
    t_a.start()
    t_err.start()

    try:
        t_a.join()
        t_v.join()
    except BaseException:
        abort_event.set()
        _terminate_proc(proc)
        t_a.join()
        t_v.join()
        t_err.join()
        raise

    if not a_errors and not v_errors:
        _emit_progress(
            progress_cb,
            {
                "phase": "finalizing",
                "frame": total_frames,
                "total_frames": total_frames,
                "bytes_done": file_size,
                "total_bytes": file_size,
                "percent": 98.0,
                "elapsed_sec": round(time.perf_counter() - t0, 3),
                "message": "Finalizing container...",
            },
        )
    else:
        _terminate_proc(proc)

    rc = proc.wait()
    t_err.join()
    if proc.stderr is not None and not proc.stderr.closed:
        proc.stderr.close()

    stderr_text = b"".join(stderr_chunks).decode("utf-8", errors="replace").strip()

    if a_errors or v_errors:
        detail = "; ".join(str(e) for e in (a_errors + v_errors))
        raise RuntimeError(f"Pipe writer error during encode: {detail}\n{stderr_text}")
    if rc != 0:
        raise RuntimeError(f"ffmpeg encode exited with code {rc}: {stderr_text}")

    frames = total_frames
    audio_payload_bytes = state["audio_payload_bytes"]
    video_payload_bytes = state["video_payload_bytes"]

    elapsed = time.perf_counter() - t0
    output_size = out_path.stat().st_size
    duration_sec = frames / config.fps

    return {
        "input_path": str(in_path),
        "output_path": str(out_path),
        "input_size": file_size,
        "output_size": output_size,
        "sha256_hex": sha256_digest.hex(),
        "header_bytes": header_len,
        "frames": frames,
        "duration_sec": duration_sec,
        "video_payload_bytes": video_payload_bytes,
        "audio_payload_bytes": audio_payload_bytes,
        "video_bps": config.video_bytes_per_sec * 8,
        "audio_bps": config.audio_bytes_per_sec * 8,
        "total_bps": config.total_bytes_per_sec * 8,
        "elapsed_sec": elapsed,
        "config": config,
    }


def probe_video(video_path: str | Path, *, probe_data: dict[str, Any] | None = None) -> dict[str, Any]:
    """Inspect video and audio stream parameters using ffprobe."""
    v_path = Path(video_path)
    if probe_data is not None:
        data = probe_data
    else:
        ffprobe = _require_tool("ffprobe")
        if not v_path.is_file():
            raise FileNotFoundError(f"Video file not found: {v_path}")

        cmd = [
            ffprobe,
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
            str(v_path),
        ]
        res = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if res.returncode != 0:
            raise RuntimeError(f"ffprobe failed (exit {res.returncode}): {res.stderr.strip()}")

        data = json.loads(res.stdout)
    streams = data.get("streams", [])
    fmt = data.get("format", {})
    tags: dict[str, Any] = fmt.get("tags") or {}

    v_stream = next((s for s in streams if s.get("codec_type") == "video"), None)
    a_stream = next((s for s in streams if s.get("codec_type") == "audio"), None)
    if v_stream is None:
        raise ValueError(f"No video stream found in {v_path}")
    if a_stream is None:
        raise ValueError(f"No audio stream found in {v_path}")

    # Merge stream tags as fallback if format tags are absent
    v_tags = v_stream.get("tags") or {}
    a_tags = a_stream.get("tags") or {}

    width = int(v_stream["width"])
    height = int(v_stream["height"])

    pix_fmt = (
        _get_tag_case_insensitive(tags, "venc_pix_fmt")
        or _get_tag_case_insensitive(v_tags, "venc_pix_fmt")
        or v_stream.get("pix_fmt")
    )
    if not pix_fmt or pix_fmt not in PIX_FMT_BPP:
        raise ValueError(
            f"Unsupported or unrecognized pixel format {pix_fmt!r} in {v_path}. "
            f"Supported: {sorted(PIX_FMT_BPP)}"
        )

    fps_tag = _get_tag_case_insensitive(tags, "venc_fps") or _get_tag_case_insensitive(
        v_tags, "venc_fps"
    )
    if fps_tag:
        fps = _format_rate_fps(fps_tag)
    else:
        fps = _format_rate_fps(v_stream.get("r_frame_rate") or v_stream.get("avg_frame_rate"))

    sample_rate = int(a_stream["sample_rate"])
    channels = int(a_stream["channels"])
    acodec = str(a_stream.get("codec_name", ""))
    pcm_fmt = (
        _get_tag_case_insensitive(tags, "venc_pcm_fmt")
        or _get_tag_case_insensitive(a_tags, "venc_pcm_fmt")
        or (acodec[4:] if acodec.startswith("pcm_") else "")
    )
    if not pcm_fmt or pcm_fmt not in PCM_FMT_BPS:
        raise ValueError(
            f"Unsupported or unrecognized PCM format {pcm_fmt!r} (codec={acodec!r}) in {v_path}. "
            f"Supported: {sorted(PCM_FMT_BPS)}"
        )

    v_frame_bytes = width * height * PIX_FMT_BPP[pix_fmt]
    a_frame_bytes = (sample_rate // fps) * channels * PCM_FMT_BPS[pcm_fmt]

    return {
        "video_path": str(v_path),
        "container": fmt.get("format_name"),
        "file_size_bytes": int(fmt.get("size", v_path.stat().st_size)),
        "duration_sec": float(fmt["duration"]) if fmt.get("duration") is not None else None,
        "width": width,
        "height": height,
        "fps": fps,
        "pix_fmt": pix_fmt,
        "vcodec": v_stream.get("codec_name"),
        "sample_rate": sample_rate,
        "channels": channels,
        "pcm_fmt": pcm_fmt,
        "acodec": acodec,
        "v_frame_bytes": v_frame_bytes,
        "a_frame_bytes": a_frame_bytes,
        "tags": tags,
    }


def _read_first_video_frame(video_path: Path, pix_fmt: str, v_frame_bytes: int) -> bytes:
    ffmpeg = _require_tool("ffmpeg")
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        str(video_path),
        "-map",
        "0:v:0",
        "-frames:v",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt,
        "pipe:1",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    assert proc.stderr is not None
    try:
        frame = read_exact(proc.stdout, v_frame_bytes)
        stderr_data = proc.stderr.read().decode("utf-8", errors="replace").strip()
    finally:
        proc.stdout.close()
        proc.stderr.close()
        rc = proc.wait()

    if rc != 0:
        raise RuntimeError(f"ffmpeg failed reading first frame (exit {rc}): {stderr_data}")
    if len(frame) < v_frame_bytes:
        raise ValueError(
            f"Truncated first video frame: got {len(frame)} bytes, expected {v_frame_bytes}"
        )
    return frame


def inspect_video(
    video_path: str | Path,
    *,
    probe_data: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Read stream metadata and Frame 0 PayloadHeader without decoding the full file."""
    v_path = Path(video_path)
    stream_info = probe_video(v_path, probe_data=probe_data)
    frame0 = _read_first_video_frame(
        v_path,
        pix_fmt=stream_info["pix_fmt"],
        v_frame_bytes=stream_info["v_frame_bytes"],
    )
    header = unpack_header(frame0)
    return {
        "stream": stream_info,
        "header": header,
    }


def _terminate_proc(proc: subprocess.Popen[bytes] | None) -> str:
    if proc is None:
        return ""
    for pipe in (proc.stdout, proc.stderr):
        if pipe is not None and not pipe.closed:
            try:
                pipe.close()
            except OSError:
                pass
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=3)
    return ""


def decode_file(
    video_path: str | Path,
    output_path: str | Path | None = None,
    *,
    force: bool = False,
    probe_data: dict[str, Any] | None = None,
    progress_cb: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    """Decode and SHA-256 verify a file encoded in a video+audio container."""
    ffmpeg = _require_tool("ffmpeg")
    v_path = Path(video_path)
    _emit_progress(
        progress_cb,
        {
            "phase": "probing",
            "percent": 2.0,
            "message": "Probing container streams...",
        },
    )
    stream_info = probe_video(v_path, probe_data=probe_data)

    pix_fmt = stream_info["pix_fmt"]
    pcm_fmt = stream_info["pcm_fmt"]
    sample_rate = stream_info["sample_rate"]
    channels = stream_info["channels"]
    v_frame_bytes = stream_info["v_frame_bytes"]
    a_frame_bytes = stream_info["a_frame_bytes"]

    v_cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        str(v_path),
        "-map",
        "0:v:0",
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt,
        "pipe:1",
    ]
    a_cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        str(v_path),
        "-map",
        "0:a:0",
        "-f",
        pcm_fmt,
        "-ar",
        str(sample_rate),
        "-ac",
        str(channels),
        "pipe:1",
    ]

    t0 = time.perf_counter()
    v_proc: subprocess.Popen[bytes] | None = None
    a_proc: subprocess.Popen[bytes] | None = None
    resolved_out: Path | None = None
    created_output = False
    header: PayloadHeader | None = None

    try:
        v_proc = subprocess.Popen(v_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=4 * 1024 * 1024)
        a_proc = subprocess.Popen(a_cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=4 * 1024 * 1024)
        assert v_proc.stdout is not None and a_proc.stdout is not None

        v_buf = read_exact(v_proc.stdout, v_frame_bytes)
        if len(v_buf) < v_frame_bytes:
            v_err = v_proc.stderr.read().decode("utf-8", errors="replace").strip() if v_proc.stderr else ""
            raise ValueError(
                f"Truncated Frame 0 video: got {len(v_buf)} bytes, expected {v_frame_bytes}. {v_err}"
            )

        header = unpack_header(v_buf)
        if header.v_frame_bytes != v_frame_bytes:
            raise ValueError(
                f"Video frame size mismatch: header expects {header.v_frame_bytes}, "
                f"stream provides {v_frame_bytes}"
            )
        if header.a_frame_bytes != a_frame_bytes:
            raise ValueError(
                f"Audio frame size mismatch: header expects {header.a_frame_bytes}, "
                f"stream provides {a_frame_bytes}"
            )

        if output_path is None:
            resolved_out = Path(header.filename)
        else:
            candidate = Path(output_path)
            if candidate.exists() and candidate.is_dir():
                resolved_out = candidate / header.filename
            else:
                resolved_out = candidate

        if resolved_out.exists() and not force:
            raise FileExistsError(
                f"Output file already exists: {resolved_out} (pass --force to overwrite)"
            )
        resolved_out.parent.mkdir(parents=True, exist_ok=True)

        a_buf = read_exact(a_proc.stdout, a_frame_bytes)
        if len(a_buf) < a_frame_bytes:
            a_err = a_proc.stderr.read().decode("utf-8", errors="replace").strip() if a_proc.stderr else ""
            raise ValueError(
                f"Truncated Frame 0 audio: got {len(a_buf)} bytes, expected {a_frame_bytes}. {a_err}"
            )

        hasher = hashlib.sha256()
        remaining = header.file_size
        frames_read = 1
        total_frames = _calc_total_frames(
            header.file_size, header.header_len, v_frame_bytes, a_frame_bytes
        )
        t_dec_start = time.perf_counter()
        last_emit = 0.0

        def _emit_decode(force_emit: bool = False) -> None:
            nonlocal last_emit
            if progress_cb is None:
                return
            now = time.monotonic()
            if not force_emit and (now - last_emit < 0.1):
                return
            last_emit = now
            bytes_done = header.file_size - remaining
            elapsed = time.perf_counter() - t0
            dec_elapsed = max(1e-6, time.perf_counter() - t_dec_start)
            frac = (bytes_done / header.file_size) if header.file_size > 0 else 1.0
            pct = 5.0 + 90.0 * min(1.0, frac)
            _emit_progress(
                progress_cb,
                {
                    "phase": "decoding",
                    "frame": frames_read,
                    "total_frames": total_frames,
                    "bytes_done": bytes_done,
                    "total_bytes": header.file_size,
                    "percent": round(pct, 1),
                    "elapsed_sec": round(elapsed, 3),
                    "throughput_bytes_per_sec": round(bytes_done / dec_elapsed, 1),
                    "message": f"Decoding frame {frames_read}/{total_frames}",
                },
            )

        with open(resolved_out, "wb") as dst:
            created_output = True

            # Frame 0: audio payload then video payload (after header)
            if remaining > 0:
                take_a = min(remaining, a_frame_bytes)
                chunk_a = memoryview(a_buf)[:take_a]
                dst.write(chunk_a)
                hasher.update(chunk_a)
                remaining -= take_a

            if remaining > 0:
                v_payload_cap = v_frame_bytes - header.header_len
                take_v = min(remaining, v_payload_cap)
                chunk_v = memoryview(v_buf)[header.header_len : header.header_len + take_v]
                dst.write(chunk_v)
                hasher.update(chunk_v)
                remaining -= take_v

            _emit_decode(force_emit=True)

            while remaining > 0:
                a_buf = read_exact(a_proc.stdout, a_frame_bytes)
                if len(a_buf) < a_frame_bytes:
                    raise ValueError(
                        f"Unexpected EOF in audio stream at frame {frames_read}: "
                        f"got {len(a_buf)} bytes, expected {a_frame_bytes}"
                    )
                v_buf = read_exact(v_proc.stdout, v_frame_bytes)
                if len(v_buf) < v_frame_bytes:
                    raise ValueError(
                        f"Unexpected EOF in video stream at frame {frames_read}: "
                        f"got {len(v_buf)} bytes, expected {v_frame_bytes}"
                    )
                frames_read += 1

                take_a = min(remaining, a_frame_bytes)
                chunk_a = memoryview(a_buf)[:take_a]
                dst.write(chunk_a)
                hasher.update(chunk_a)
                remaining -= take_a

                if remaining > 0:
                    take_v = min(remaining, v_frame_bytes)
                    chunk_v = memoryview(v_buf)[:take_v]
                    dst.write(chunk_v)
                    hasher.update(chunk_v)
                    remaining -= take_v

                _emit_decode(force_emit=(remaining <= 0))

        _emit_progress(
            progress_cb,
            {
                "phase": "verifying",
                "frame": frames_read,
                "total_frames": total_frames,
                "bytes_done": header.file_size,
                "total_bytes": header.file_size,
                "percent": 98.0,
                "elapsed_sec": round(time.perf_counter() - t0, 3),
                "message": "Verifying SHA-256...",
            },
        )
        digest = hasher.digest()
        if digest != header.sha256:
            if created_output and resolved_out.exists():
                resolved_out.unlink()
            raise ValueError(
                f"SHA-256 mismatch! expected {header.sha256_hex}, got {digest.hex()}"
            )

    except BaseException:
        if created_output and resolved_out is not None and resolved_out.exists():
            # Clean up partial output only if verification failed or stream broke mid-write
            if header is None or resolved_out.stat().st_size != header.file_size:
                resolved_out.unlink()
        raise
    finally:
        _terminate_proc(v_proc)
        _terminate_proc(a_proc)

    elapsed = time.perf_counter() - t0
    assert resolved_out is not None and header is not None
    return {
        "video_path": str(v_path),
        "output_path": str(resolved_out),
        "file_size": header.file_size,
        "sha256_hex": header.sha256_hex,
        "frames_read": frames_read,
        "elapsed_sec": elapsed,
        "header": header,
        "stream": stream_info,
    }

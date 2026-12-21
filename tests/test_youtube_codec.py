"""Tests for Reed-Solomon FEC, YouTube-resilient codec, and yt-dlp URL routing."""

from __future__ import annotations

import hashlib
import json
import os
import random
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from videoencode import cli
from videoencode.presets import PRESETS, build_config
from videoencode.rs_codec import RSUncorrectableError, rs_decode_block, rs_encode_block
from videoencode.youtube_codec import (
    decode_youtube_file,
    encode_youtube_file,
    inspect_youtube_video,
)
from videoencode.youtube_dl import is_url

REPO_ROOT = Path(__file__).resolve().parent.parent
CLI_SCRIPT = REPO_ROOT / "videoencode.py"


class TestReedSolomon(unittest.TestCase):
    def test_zero_errors(self) -> None:
        rng = random.Random(42)
        data = bytes(rng.randrange(256) for _ in range(223))
        cw = rs_encode_block(data, 32)
        self.assertEqual(len(cw), 255)
        decoded, fixed = rs_decode_block(cw, 32)
        self.assertEqual(decoded, data)
        self.assertEqual(fixed, 0)

    def test_single_error(self) -> None:
        rng = random.Random(7)
        data = bytes(rng.randrange(256) for _ in range(223))
        cw = bytearray(rs_encode_block(data, 32))
        cw[123] ^= 0xA5
        decoded, fixed = rs_decode_block(cw, 32)
        self.assertEqual(decoded, data)
        self.assertEqual(fixed, 1)

    def test_max_correctable_errors_rs32(self) -> None:
        rng = random.Random(99)
        data = bytes(rng.randrange(256) for _ in range(223))
        cw = bytearray(rs_encode_block(data, 32))
        positions = rng.sample(range(255), 16)
        for pos in positions:
            cw[pos] ^= rng.randrange(1, 256)
        decoded, fixed = rs_decode_block(cw, 32)
        self.assertEqual(decoded, data)
        self.assertEqual(fixed, 16)

    def test_uncorrectable_errors_rs32(self) -> None:
        rng = random.Random(101)
        data = bytes(rng.randrange(256) for _ in range(223))
        cw = bytearray(rs_encode_block(data, 32))
        positions = rng.sample(range(255), 17)
        for pos in positions:
            cw[pos] ^= rng.randrange(1, 256)
        with self.assertRaises(RSUncorrectableError):
            rs_decode_block(cw, 32)

    def test_max_correctable_errors_rs64(self) -> None:
        rng = random.Random(2026)
        data = bytes(rng.randrange(256) for _ in range(191))
        cw = bytearray(rs_encode_block(data, 64))
        positions = rng.sample(range(255), 32)
        for pos in positions:
            cw[pos] ^= rng.randrange(1, 256)
        decoded, fixed = rs_decode_block(cw, 64)
        self.assertEqual(decoded, data)
        self.assertEqual(fixed, 32)

    def test_roundtrip_and_max_errors_multiple_nsym(self) -> None:
        rng = random.Random(202612)
        for nsym in (16, 32, 48, 64, 92):
            with self.subTest(nsym=nsym):
                k = 255 - nsym
                data = bytes(rng.randrange(256) for _ in range(k))
                cw = rs_encode_block(data, nsym)
                self.assertEqual(len(cw), 255)
                decoded, fixed = rs_decode_block(cw, nsym)
                self.assertEqual(decoded, data)
                self.assertEqual(fixed, 0)

                max_errors = nsym // 2
                corrupted = bytearray(cw)
                for pos in rng.sample(range(255), max_errors):
                    corrupted[pos] ^= rng.randrange(1, 256)
                decoded, fixed = rs_decode_block(corrupted, nsym)
                self.assertEqual(decoded, data)
                self.assertEqual(fixed, max_errors)


class TestYouTubeCodec(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_youtube_tiny_file_padded_to_min_frames(self) -> None:
        cfg = PRESETS["youtube"]
        payload = b"hello youtube resilient storage!"
        src = self.tmp / "tiny.txt"
        src.write_bytes(payload)
        encoded = self.tmp / "tiny.mp4"
        decoded = self.tmp / "tiny_out.txt"

        enc = encode_youtube_file(src, encoded, cfg)
        self.assertEqual(enc["frames"], cfg.min_frames)
        self.assertGreaterEqual(enc["duration_sec"], 1.0)

        info = inspect_youtube_video(encoded)
        self.assertEqual(info["header"].filename, "tiny.txt")
        self.assertEqual(info["header"].file_size, len(payload))

        dec = decode_youtube_file(encoded, decoded)
        self.assertEqual(decoded.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], hashlib.sha256(payload).hexdigest())

    def test_youtube_multiframe_and_harsh_reencode(self) -> None:
        cfg = PRESETS["youtube"]
        # Span 4 unique frames (> 3.3 KB/frame)
        payload = os.urandom(cfg.v_frame_bytes * 3 + 1234)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "payload.bin"
        src.write_bytes(payload)
        encoded = self.tmp / "yt_src.mp4"
        reencoded = self.tmp / "yt_reencoded.mp4"
        decoded = self.tmp / "yt_decoded.bin"

        encode_youtube_file(src, encoded, cfg)

        # Simulate harsh YouTube H.264 transcoding + stripping all container metadata
        subprocess.run(
            [
                "ffmpeg",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                str(encoded),
                "-map_metadata",
                "-1",
                "-c:v",
                "libx264",
                "-crf",
                "28",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-y",
                str(reencoded),
            ],
            check=True,
        )

        dec = decode_youtube_file(reencoded, decoded)
        self.assertEqual(decoded.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)
        self.assertEqual(dec["frames_read"], 4)

    def test_youtube_safe_survives_360p_downscale(self) -> None:
        cfg = PRESETS["youtube-safe"]
        payload = os.urandom(cfg.v_frame_bytes * 2 + 200)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "safe.bin"
        src.write_bytes(payload)
        encoded = self.tmp / "safe_1080p.mp4"
        downscaled = self.tmp / "safe_360p.mp4"
        decoded = self.tmp / "safe_out.bin"

        encode_youtube_file(src, encoded, cfg)

        subprocess.run(
            [
                "ffmpeg",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                str(encoded),
                "-map_metadata",
                "-1",
                "-vf",
                "scale=640:360",
                "-c:v",
                "libx264",
                "-crf",
                "28",
                "-pix_fmt",
                "yuv420p",
                "-an",
                "-y",
                str(downscaled),
            ],
            check=True,
        )

        dec = decode_youtube_file(downscaled, decoded)
        self.assertEqual(decoded.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)

    def test_leading_black_and_duplicate_frames(self) -> None:
        cfg = PRESETS["youtube"]
        payload = os.urandom(cfg.v_frame_bytes * 2 + 500)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "dup.bin"
        src.write_bytes(payload)
        encoded = self.tmp / "dup_src.mp4"
        mangled = self.tmp / "dup_mangled.mp4"
        decoded = self.tmp / "dup_out.bin"

        encode_youtube_file(src, encoded, cfg)

        # Prepend 2 black frames and double frame rate (duplicating every frame)
        subprocess.run(
            [
                "ffmpeg",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=1920x1080:r=30:d=0.07",
                "-i",
                str(encoded),
                "-filter_complex",
                "[0:v]setsar=1,format=yuv420p[b];[1:v]fps=60,setsar=1,format=yuv420p[v];[b][v]concat=n=2:v=1:a=0[outv]",
                "-map",
                "[outv]",
                "-c:v",
                "libx264",
                "-crf",
                "20",
                "-pix_fmt",
                "yuv420p",
                "-y",
                str(mangled),
            ],
            check=True,
        )

        dec = decode_youtube_file(mangled, decoded)
        self.assertEqual(decoded.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)
        self.assertGreater(dec["duplicate_frames_skipped"], 0)
        self.assertGreater(dec["corrupt_frames_skipped"], 0)

    def test_cli_youtube_json_progress_and_mocked_url(self) -> None:
        payload = os.urandom(8000)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "cli_yt.bin"
        src.write_bytes(payload)
        encoded = self.tmp / "cli_yt.mp4"
        decoded = self.tmp / "cli_yt_out.bin"

        cap = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "capacity", "--preset", "youtube", "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        cap_data = json.loads(cap.stdout)
        self.assertEqual(cap_data["config"]["mode"], "youtube")
        self.assertEqual(cap_data["v_frame_bytes"], 3323)
        self.assertEqual(cap_data["a_frame_bytes"], 0)

        enc = subprocess.run(
            [
                sys.executable,
                str(CLI_SCRIPT),
                "encode",
                str(src),
                "-o",
                str(encoded),
                "--preset",
                "youtube",
                "--progress",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        enc_data = json.loads(enc.stdout)
        self.assertEqual(enc_data["sha256_hex"], expected_sha)
        enc_phases = {
            json.loads(line[len("PROGRESS:") :])["phase"]
            for line in enc.stderr.splitlines()
            if line.startswith("PROGRESS:")
        }
        self.assertIn("hashing", enc_phases)
        self.assertIn("encoding", enc_phases)
        self.assertIn("finalizing", enc_phases)

        # Verify URL detection helper
        self.assertTrue(is_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"))
        self.assertTrue(is_url("http://youtu.be/abc123"))
        self.assertFalse(is_url("/tmp/file.mp4"))

        # Test CLI URL dispatch with mocked download_youtube_video
        fake_url = "https://www.youtube.com/watch?v=test12345"
        with mock.patch.object(
            cli,
            "download_youtube_video",
            return_value=(encoded, {"url": fake_url, "path": str(encoded)}),
        ) as dl_mock:
            rc = cli.main(["decode", fake_url, "-o", str(decoded), "--force"])
            self.assertEqual(rc, 0)
            dl_mock.assert_called_once()
        self.assertEqual(decoded.read_bytes(), payload)

        # Validate custom config override passes through build_config
        cfg = build_config("youtube", block_size=16, rs_nsym=64)
        self.assertEqual(cfg.block_size, 16)
        self.assertEqual(cfg.rs_nsym, 64)


if __name__ == "__main__":
    unittest.main()

"""Round-trip integration tests for raw video + PCM audio encoding/decoding."""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from videoencode.presets import build_config
from videoencode.raw_codec import decode_file, encode_file, inspect_video

REPO_ROOT = Path(__file__).resolve().parent.parent
CLI_SCRIPT = REPO_ROOT / "videoencode.py"


class TestRawRoundtrip(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _roundtrip(self, payload: bytes, filename: str, cfg, container_ext: str) -> tuple[dict, dict]:
        src = self.tmp / filename
        src.write_bytes(payload)
        encoded = self.tmp / f"encoded{container_ext}"
        decoded = self.tmp / f"decoded_{filename}"

        enc_stats = encode_file(src, encoded, cfg)
        dec_stats = decode_file(encoded, decoded)

        self.assertEqual(decoded.read_bytes(), payload)
        expected_sha = hashlib.sha256(payload).hexdigest()
        self.assertEqual(enc_stats["sha256_hex"], expected_sha)
        self.assertEqual(dec_stats["sha256_hex"], expected_sha)
        self.assertEqual(dec_stats["file_size"], len(payload))
        return enc_stats, dec_stats

    def test_nut_raw_rgba64le_multiframe(self) -> None:
        cfg = build_config(
            "max",
            width=64,
            height=64,
            fps=60,
            pix_fmt="rgba64le",
            vcodec="rawvideo",
            container="nut",
            sample_rate=192000,
            channels=8,
            pcm_fmt="s32le",
        )
        # v_frame_bytes = 64*64*8 = 32768; a_frame_bytes = 3200*8*4 = 102400
        # capacity/frame = 135168; pick payload spanning > 3 frames
        payload = os.urandom(cfg.frame_capacity_bytes * 3 + 54321)
        enc_stats, dec_stats = self._roundtrip(payload, "random.bin", cfg, ".nut")

        self.assertGreater(enc_stats["video_payload_bytes"], 0)
        self.assertGreater(enc_stats["audio_payload_bytes"], 0)
        self.assertEqual(enc_stats["frames"], 4)
        self.assertEqual(dec_stats["frames_read"], 4)

    def test_mkv_ffv1_rgba64le_bit_exact(self) -> None:
        cfg = build_config(
            "mkv-lossless",
            width=64,
            height=64,
            fps=60,
            sample_rate=192000,
            channels=8,
            pcm_fmt="s32le",
        )
        payload = os.urandom(cfg.frame_capacity_bytes * 2 + 12345)
        enc_stats, dec_stats = self._roundtrip(payload, "ffv1_rgba64.bin", cfg, ".mkv")

        self.assertGreater(enc_stats["video_payload_bytes"], 0)
        self.assertGreater(enc_stats["audio_payload_bytes"], 0)
        self.assertEqual(enc_stats["frames"], 3)
        self.assertEqual(dec_stats["frames_read"], 3)

    def test_playable_ffv1_rgb24_roundtrip(self) -> None:
        cfg = build_config("playable", width=64, height=64, fps=60)
        payload = os.urandom(cfg.frame_capacity_bytes * 2 + 777)
        enc_stats, _ = self._roundtrip(payload, "playable.dat", cfg, ".mkv")

        self.assertGreater(enc_stats["video_payload_bytes"], 0)
        self.assertGreater(enc_stats["audio_payload_bytes"], 0)

    def test_edge_case_empty_file(self) -> None:
        cfg = build_config("1080p-raw", width=32, height=32, fps=60)
        enc_stats, dec_stats = self._roundtrip(b"", "empty.bin", cfg, ".nut")
        self.assertEqual(enc_stats["frames"], 1)
        self.assertEqual(dec_stats["frames_read"], 1)
        self.assertEqual(enc_stats["audio_payload_bytes"], 0)
        self.assertEqual(enc_stats["video_payload_bytes"], 0)

    def test_edge_case_tiny_file_audio_only(self) -> None:
        cfg = build_config("1080p-raw", width=32, height=32, fps=60)
        payload = b"hello raw video!!"  # 17 bytes -> fits in Frame 0 audio
        enc_stats, dec_stats = self._roundtrip(payload, "tiny.txt", cfg, ".nut")
        self.assertEqual(enc_stats["frames"], 1)
        self.assertEqual(dec_stats["frames_read"], 1)
        self.assertEqual(enc_stats["audio_payload_bytes"], 17)
        self.assertEqual(enc_stats["video_payload_bytes"], 0)

    def test_edge_case_exact_one_frame_boundary(self) -> None:
        cfg = build_config("1080p-raw", width=32, height=32, fps=60)
        filename = "exact_frame.bin"
        header_len = 70 + len(filename.encode("utf-8"))
        exact_len = cfg.a_frame_bytes + (cfg.v_frame_bytes - header_len)
        payload = os.urandom(exact_len)
        enc_stats, dec_stats = self._roundtrip(payload, filename, cfg, ".nut")
        self.assertEqual(enc_stats["frames"], 1)
        self.assertEqual(dec_stats["frames_read"], 1)
        self.assertEqual(enc_stats["audio_payload_bytes"], cfg.a_frame_bytes)
        self.assertEqual(enc_stats["video_payload_bytes"], cfg.v_frame_bytes - header_len)

    def test_inspect_video_metadata(self) -> None:
        cfg = build_config("1080p-raw", width=32, height=32, fps=60)
        payload = os.urandom(5000)
        src = self.tmp / "úžasný_soubor.bin"
        src.write_bytes(payload)
        encoded = self.tmp / "meta.nut"

        encode_file(src, encoded, cfg)
        info = inspect_video(encoded)
        self.assertEqual(info["header"].filename, src.name)
        self.assertEqual(info["header"].file_size, len(payload))
        self.assertEqual(info["header"].sha256_hex, hashlib.sha256(payload).hexdigest())

    def test_cli_end_to_end(self) -> None:
        src = self.tmp / "cli_input.bin"
        payload = os.urandom(150000)
        src.write_bytes(payload)
        encoded = self.tmp / "cli_out.nut"
        decoded = self.tmp / "cli_decoded.bin"

        cap = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "capacity", "--preset", "max", "--duration", "60"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("Total rate:", cap.stdout)
        self.assertIn("Gbps", cap.stdout)

        enc = subprocess.run(
            [
                sys.executable,
                str(CLI_SCRIPT),
                "encode",
                str(src),
                "-o",
                str(encoded),
                "--preset",
                "max",
                "--width",
                "64",
                "--height",
                "64",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("SHA-256:", enc.stdout)

        inf = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "info", str(encoded)],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("cli_input.bin", inf.stdout)
        self.assertIn(hashlib.sha256(payload).hexdigest(), inf.stdout)

        dec = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "decode", str(encoded), "-o", str(decoded)],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("VERIFIED", dec.stdout)
        self.assertEqual(decoded.read_bytes(), payload)

    def test_cli_json_output(self) -> None:
        src = self.tmp / "json_input.bin"
        payload = os.urandom(140000)
        src.write_bytes(payload)
        encoded = self.tmp / "json_out.nut"
        decoded = self.tmp / "json_decoded.bin"
        expected_sha = hashlib.sha256(payload).hexdigest()

        cap = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "capacity", "--preset", "max", "--duration", "10", "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        cap_data = json.loads(cap.stdout)
        self.assertEqual(cap_data["preset"], "max")
        self.assertEqual(cap_data["duration_sec"], 10.0)
        self.assertGreater(cap_data["total_bps"], 30_000_000_000)
        self.assertEqual(cap_data["config"]["pix_fmt"], "rgba64le")

        enc = subprocess.run(
            [
                sys.executable,
                str(CLI_SCRIPT),
                "encode",
                str(src),
                "-o",
                str(encoded),
                "--preset",
                "max",
                "--width",
                "64",
                "--height",
                "64",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        enc_data = json.loads(enc.stdout)
        self.assertEqual(enc_data["sha256_hex"], expected_sha)
        self.assertEqual(enc_data["input_size"], len(payload))
        self.assertGreater(enc_data["audio_payload_bytes"], 0)
        self.assertGreater(enc_data["video_payload_bytes"], 0)
        self.assertEqual(enc_data["config"]["width"], 64)

        inf = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "info", str(encoded), "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        inf_data = json.loads(inf.stdout)
        self.assertEqual(inf_data["header"]["filename"], "json_input.bin")
        self.assertEqual(inf_data["header"]["file_size"], len(payload))
        self.assertEqual(inf_data["header"]["sha256_hex"], expected_sha)
        self.assertEqual(inf_data["stream"]["pix_fmt"], "rgba64le")

        dec = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "decode", str(encoded), "-o", str(decoded), "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        dec_data = json.loads(dec.stdout)
        self.assertEqual(dec_data["filename"], "json_input.bin")
        self.assertEqual(dec_data["sha256_hex"], expected_sha)
        self.assertEqual(dec_data["file_size"], len(payload))
        self.assertEqual(decoded.read_bytes(), payload)

    def test_cli_progress_stderr(self) -> None:
        src = self.tmp / "prog_input.bin"
        payload = os.urandom(300000)
        src.write_bytes(payload)
        encoded = self.tmp / "prog_out.nut"
        decoded = self.tmp / "prog_decoded.bin"

        enc = subprocess.run(
            [
                sys.executable,
                str(CLI_SCRIPT),
                "encode",
                str(src),
                "-o",
                str(encoded),
                "--preset",
                "max",
                "--width",
                "64",
                "--height",
                "64",
                "--progress",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        enc_data = json.loads(enc.stdout)
        self.assertEqual(enc_data["input_size"], len(payload))
        enc_phases = {
            json.loads(line[len("PROGRESS:") :])["phase"]
            for line in enc.stderr.splitlines()
            if line.startswith("PROGRESS:")
        }
        self.assertIn("hashing", enc_phases)
        self.assertIn("encoding", enc_phases)
        self.assertIn("finalizing", enc_phases)

        dec = subprocess.run(
            [
                sys.executable,
                str(CLI_SCRIPT),
                "decode",
                str(encoded),
                "-o",
                str(decoded),
                "--progress",
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        dec_data = json.loads(dec.stdout)
        self.assertEqual(dec_data["file_size"], len(payload))
        self.assertEqual(decoded.read_bytes(), payload)
        dec_phases = {
            json.loads(line[len("PROGRESS:") :])["phase"]
            for line in dec.stderr.splitlines()
            if line.startswith("PROGRESS:")
        }
        self.assertIn("probing", dec_phases)
        self.assertIn("decoding", dec_phases)
        self.assertIn("verifying", dec_phases)

    def test_multiframe_large_video_small_audio_no_deadlock(self) -> None:
        # Video frame (2.76 MB) >> old 1 MiB pipe buffer while audio frame (3.2 KB) << 1 MiB.
        # Previously deadlocked on Frame 1 before unbuffered pipe writes.
        cfg = build_config("playable", width=1280, height=720, fps=60)
        filename = "large_v_small_a.bin"
        header_len = 70 + len(filename.encode("utf-8"))
        frame0_cap = cfg.a_frame_bytes + (cfg.v_frame_bytes - header_len)
        payload = os.urandom(frame0_cap + 9 * cfg.frame_capacity_bytes)
        enc_stats, dec_stats = self._roundtrip(payload, filename, cfg, ".mkv")

        self.assertEqual(enc_stats["frames"], 10)
        self.assertEqual(dec_stats["frames_read"], 10)


if __name__ == "__main__":
    unittest.main()

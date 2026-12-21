"""Tests for stego envelope, zero-reencode SEI bitstream, perceptual QIM, and CLI."""

from __future__ import annotations

import hashlib
import json
import os
import random
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from videoencode.presets import PRESETS
from videoencode.stego_dct import decode_perceptual_video, encode_perceptual_file, inspect_perceptual_video
from videoencode.stego_envelope import (
    EnvelopeAuthError,
    generate_keyfile,
    pack_envelope,
    sanitize_output_filename,
    unpack_envelope,
)
from videoencode.stego_sei import (
    _add_epb,
    _remove_epb,
    decode_sei_video,
    encode_sei_file,
    has_sei_payload,
    inspect_sei_video,
)

REPO_ROOT = Path(__file__).resolve().parent.parent
CLI_SCRIPT = REPO_ROOT / "videoencode.py"


def _make_cover_video(path: Path, *, width: int = 1920, height: int = 1080, duration: float = 2.0, fps: int = 30, bframes: int = 2) -> None:
    """Create a realistic textured H.264 MP4 cover video with AAC audio."""
    cmd = [
        "ffmpeg",
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        f"testsrc2=size={width}x{height}:rate={fps}:duration={duration}",
        "-f",
        "lavfi",
        "-i",
        f"sine=frequency=440:sample_rate=48000:duration={duration}",
        "-shortest",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "20",
        "-bf",
        str(bframes),
        "-pix_fmt",
        "yuv420p",
        "-color_range",
        "tv",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "+faststart",
        "-y",
        str(path),
    ]
    subprocess.run(cmd, check=True)


def _measure_psnr_y(ref: Path, dist: Path) -> float:
    res = subprocess.run(
        [
            "ffmpeg",
            "-hide_banner",
            "-i",
            str(dist),
            "-i",
            str(ref),
            "-lavfi",
            "psnr=stats_file=/dev/null",
            "-f",
            "null",
            "-",
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    m = re.search(r"y:([0-9]+(?:\.[0-9]+)?|inf)", res.stderr)
    if not m:
        raise AssertionError(f"Could not parse PSNR from ffmpeg output:\n{res.stderr}")
    val = m.group(1)
    return 100.0 if val == "inf" else float(val)


def _probe_stream_summary(path: Path) -> dict:
    res = subprocess.run(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_streams",
            "-of",
            "json",
            str(path),
        ],
        capture_output=True,
        text=True,
        check=True,
    )
    data = json.loads(res.stdout)
    v = next(s for s in data["streams"] if s["codec_type"] == "video")
    a = next((s for s in data["streams"] if s["codec_type"] == "audio"), None)
    return {
        "vcodec": v["codec_name"],
        "width": int(v["width"]),
        "height": int(v["height"]),
        "nb_frames": int(v.get("nb_frames", 0)),
        "acodec": a["codec_name"] if a else None,
    }


class TestStegoEnvelope(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_auto_compression_behavior(self) -> None:
        text_data = ("Secret repeated text line for compression! " * 100).encode("utf-8")
        blob_t, meta_t = pack_envelope(text_data, filename="note.txt", is_text=True)
        self.assertIn(meta_t["compression"], ("zlib", "lzma"))
        self.assertLess(meta_t["stored_size"], len(text_data) // 5)
        env_t = unpack_envelope(blob_t)
        self.assertEqual(env_t.payload, text_data)
        self.assertTrue(env_t.is_text)

        rand_data = os.urandom(4096)
        blob_r, meta_r = pack_envelope(rand_data, filename="rand.bin")
        self.assertEqual(meta_r["compression"], "none")
        self.assertEqual(meta_r["stored_size"], len(rand_data))
        self.assertEqual(unpack_envelope(blob_r).payload, rand_data)

    def test_aes_gcm_password_and_keyfile(self) -> None:
        secret = b"Top secret photo bytes" * 50
        blob_pw, meta_pw = pack_envelope(secret, filename="photo.jpg", password="correct-horse-battery")
        self.assertTrue(meta_pw["encrypted"])
        with self.assertRaises(EnvelopeAuthError):
            unpack_envelope(blob_pw)
        with self.assertRaises(EnvelopeAuthError):
            unpack_envelope(blob_pw, password="wrong-password")

        # Tampering fails authentication
        tampered = bytearray(blob_pw)
        tampered[-1] ^= 0x01
        with self.assertRaises(EnvelopeAuthError):
            unpack_envelope(bytes(tampered), password="correct-horse-battery")

        ok = unpack_envelope(blob_pw, password="correct-horse-battery")
        self.assertEqual(ok.payload, secret)
        self.assertTrue(ok.is_encrypted)

        # Keyfile roundtrip
        kf = generate_keyfile(self.tmp / "secret.key")
        self.assertEqual(oct(kf.stat().st_mode & 0o777), "0o600")
        blob_kf, _ = pack_envelope(secret, filename="photo.jpg", keyfile=kf)
        with self.assertRaises(EnvelopeAuthError):
            unpack_envelope(blob_kf, password="correct-horse-battery")
        self.assertEqual(unpack_envelope(blob_kf, keyfile=kf).payload, secret)

    def test_sanitize_filename(self) -> None:
        self.assertEqual(sanitize_output_filename("../../etc/passwd"), "passwd")
        self.assertEqual(sanitize_output_filename("C:\\Windows\\System32\\cmd.exe"), "cmd.exe")
        self.assertEqual(sanitize_output_filename(".."), "extracted.bin")
        self.assertEqual(sanitize_output_filename("..."), "extracted.bin")
        self.assertEqual(sanitize_output_filename("bad\x00name\n.txt"), "badname.txt")


class TestStegoSEI(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory()
        cls.tmp = Path(cls._tmp.name)
        cls.cover = cls.tmp / "cover_h264.mp4"
        _make_cover_video(cls.cover, width=1280, height=720, duration=2.0, fps=30, bframes=2)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def test_epb_edge_cases_and_roundtrip(self) -> None:
        cases = [
            b"",
            b"abcdef",
            b"\x00\x00\x00",
            b"\x00\x00\x00\x00",
            b"\x00\x00\x00\x00\x00",
            b"\x00\x00\x04\x00\x00\x01",
            b"\x00\x00\x03\x04",
        ]
        # In H.264/HEVC EBSP, 00 00 00 / 00 00 01 / 00 00 02 are forbidden;
        # 00 00 03 is the emulation-prevention marker itself and must only appear
        # before 0x00..0x03 (or at the very end if trailing in input).
        forbidden = (b"\x00\x00\x00", b"\x00\x00\x01", b"\x00\x00\x02")

        def _assert_valid_ebsp(ebsp: bytes, raw: bytes) -> None:
            for seq in forbidden:
                self.assertNotIn(seq, ebsp, f"Forbidden sequence {seq!r} found in EBSP for {raw!r}")
            pos = 0
            while True:
                idx = ebsp.find(b"\x00\x00\x03", pos)
                if idx == -1:
                    break
                if idx + 3 < len(ebsp):
                    self.assertLessEqual(
                        ebsp[idx + 3],
                        3,
                        f"Unescaped 00 00 03 {ebsp[idx + 3]:02x} at offset {idx}",
                    )
                pos = idx + 3

        for sample in cases:
            ebsp = _add_epb(sample)
            _assert_valid_ebsp(ebsp, sample)
            self.assertEqual(_remove_epb(ebsp), sample)

        # Random 64 KB roundtrip including zero-heavy data
        rng = random.Random(1337)
        rand_bytes = rng.randbytes(65536)
        ebsp_rand = _add_epb(rand_bytes)
        _assert_valid_ebsp(ebsp_rand, rand_bytes)
        self.assertEqual(_remove_epb(ebsp_rand), rand_bytes)

        zero_heavy = bytes(rng.choices([0, 1, 2, 3, 4, 255], weights=[60, 10, 10, 10, 5, 5], k=65536))
        ebsp_zh = _add_epb(zero_heavy)
        _assert_valid_ebsp(ebsp_zh, zero_heavy)
        self.assertEqual(_remove_epb(ebsp_zh), zero_heavy)

    def test_sei_binary_zero_reencode_and_mkv_remux(self) -> None:
        payload = os.urandom(200_000)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "secret_photo.bin"
        src.write_bytes(payload)
        stego_mp4 = self.tmp / "stego_sei.mp4"
        remux_mkv = self.tmp / "stego_sei.mkv"
        out_bin = self.tmp / "restored.bin"

        enc = encode_sei_file(src, self.cover, stego_mp4, password="sei-secret-password")
        self.assertTrue(enc["encrypted"])
        self.assertTrue(has_sei_payload(stego_mp4))

        # Verify zero video/audio transcoding
        before = _probe_stream_summary(self.cover)
        after = _probe_stream_summary(stego_mp4)
        self.assertEqual(before, after)

        # Inspect without writing
        info = inspect_sei_video(stego_mp4, password="sei-secret-password")
        self.assertEqual(info["envelope"].filename, "secret_photo.bin")
        self.assertEqual(info["envelope"].sha256_hex, expected_sha)

        # Wrong password fails before creating file
        wrong_out = self.tmp / "should_not_exist.bin"
        with self.assertRaises(EnvelopeAuthError):
            decode_sei_video(stego_mp4, wrong_out, password="bad-password")
        self.assertFalse(wrong_out.exists())

        # Decode directly from MP4
        dec = decode_sei_video(stego_mp4, out_bin, password="sei-secret-password", force=True)
        self.assertEqual(out_bin.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)

        # Losslessly remux MP4 -> MKV and verify extraction still works!
        subprocess.run(
            ["ffmpeg", "-hide_banner", "-loglevel", "error", "-i", str(stego_mp4), "-c", "copy", "-y", str(remux_mkv)],
            check=True,
        )
        out_mkv = self.tmp / "restored_from_mkv.bin"
        decode_sei_video(remux_mkv, out_mkv, password="sei-secret-password", force=True)
        self.assertEqual(out_mkv.read_bytes(), payload)

    def test_sei_inline_text(self) -> None:
        stego_mp4 = self.tmp / "stego_text.mp4"
        out_txt = self.tmp / "msg.txt"
        msg = "Meet at 18:00 near the clock tower! 🕵️"
        encode_sei_file(None, self.cover, stego_mp4, text_data=msg, password="pw123")
        dec = decode_sei_video(stego_mp4, out_txt, password="pw123", force=True)
        self.assertTrue(dec["is_text"])
        self.assertEqual(out_txt.read_text(encoding="utf-8"), msg)


class TestStegoPerceptual(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls._tmp = tempfile.TemporaryDirectory()
        cls.tmp = Path(cls._tmp.name)
        cls.cover = cls.tmp / "cover_1080p.mp4"
        _make_cover_video(cls.cover, width=1920, height=1080, duration=2.0, fps=30, bframes=2)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._tmp.cleanup()

    def test_perceptual_high_roundtrip(self) -> None:
        payload = os.urandom(12_000)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "high.bin"
        src.write_bytes(payload)
        stego = self.tmp / "stego_high.mp4"
        out = self.tmp / "high_out.bin"

        encode_perceptual_file(src, self.cover, stego, PRESETS["stego-high"], password="high-key")
        psnr = _measure_psnr_y(self.cover, stego)
        self.assertGreater(psnr, 29.0)

        dec = decode_perceptual_video(stego, out, password="high-key", force=True)
        self.assertEqual(out.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)

    def test_perceptual_balanced_survives_crf25_reencode(self) -> None:
        payload = os.urandom(4_000)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "bal.bin"
        src.write_bytes(payload)
        stego = self.tmp / "stego_bal.mp4"
        reenc = self.tmp / "stego_bal_crf25.mp4"
        out = self.tmp / "bal_out.bin"

        encode_perceptual_file(src, self.cover, stego, PRESETS["stego-balanced"], password="bal-key", repeats=2)
        psnr = _measure_psnr_y(self.cover, stego)
        self.assertGreater(psnr, 29.0)

        # Simulate lossy H.264 re-encoding with metadata stripped
        subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-i", str(stego), "-map_metadata", "-1",
                "-c:v", "libx264", "-crf", "25", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "96k", "-y", str(reenc),
            ],
            check=True,
        )

        # Wrong password cannot even detect the seeded QIM channel
        bad_out = self.tmp / "bal_bad.bin"
        with self.assertRaises(ValueError):
            decode_perceptual_video(reenc, bad_out, password="wrong-key")
        self.assertFalse(bad_out.exists())

        dec = decode_perceptual_video(reenc, out, password="bal-key", force=True)
        self.assertEqual(out.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)

    def test_perceptual_robust_survives_crf28_reencode(self) -> None:
        payload = os.urandom(2_400)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "rob.bin"
        src.write_bytes(payload)
        stego = self.tmp / "stego_rob.mp4"
        reenc = self.tmp / "stego_rob_crf28.mp4"
        out = self.tmp / "rob_out.bin"

        encode_perceptual_file(src, self.cover, stego, PRESETS["stego-robust"], password="rob-key", repeats=3)
        psnr = _measure_psnr_y(self.cover, stego)
        self.assertGreater(psnr, 29.0)

        # Simulate harsh CRF 28 re-encoding with metadata stripped
        subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-i", str(stego), "-map_metadata", "-1",
                "-c:v", "libx264", "-crf", "28", "-pix_fmt", "yuv420p",
                "-an", "-y", str(reenc),
            ],
            check=True,
        )

        info = inspect_perceptual_video(reenc, password="rob-key")
        self.assertEqual(info["envelope"].sha256_hex, expected_sha)

        dec = decode_perceptual_video(reenc, out, password="rob-key", force=True)
        self.assertEqual(out.read_bytes(), payload)
        self.assertEqual(dec["sha256_hex"], expected_sha)

    def test_perceptual_stealth_high_psnr_and_reencode_survival(self) -> None:
        payload = os.urandom(1_800)
        expected_sha = hashlib.sha256(payload).hexdigest()
        src = self.tmp / "stealth.bin"
        src.write_bytes(payload)
        stego = self.tmp / "stego_stealth.mp4"
        reenc22 = self.tmp / "stego_stealth_crf22.mp4"
        reenc24 = self.tmp / "stego_stealth_crf24.mp4"
        out = self.tmp / "stealth_out.bin"

        encode_perceptual_file(src, self.cover, stego, PRESETS["stego-stealth"], password="stealth-key", repeats=3)
        psnr = _measure_psnr_y(self.cover, stego)
        self.assertGreaterEqual(psnr, 38.0)

        # Direct roundtrip
        dec_direct = decode_perceptual_video(stego, out, password="stealth-key", force=True)
        self.assertEqual(out.read_bytes(), payload)
        self.assertEqual(dec_direct["sha256_hex"], expected_sha)
        self.assertEqual(dec_direct["stego_mode"], "stego-stealth")

        # CRF 22 re-encode survival
        subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-i", str(stego), "-map_metadata", "-1",
                "-c:v", "libx264", "-crf", "22", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "96k", "-y", str(reenc22),
            ],
            check=True,
        )
        out22 = self.tmp / "stealth_out22.bin"
        dec22 = decode_perceptual_video(reenc22, out22, password="stealth-key", force=True)
        self.assertEqual(out22.read_bytes(), payload)
        self.assertEqual(dec22["sha256_hex"], expected_sha)

        # CRF 24 re-encode survival (exercises multi-frame soft-combining)
        subprocess.run(
            [
                "ffmpeg", "-hide_banner", "-loglevel", "error",
                "-i", str(stego), "-map_metadata", "-1",
                "-c:v", "libx264", "-crf", "24", "-pix_fmt", "yuv420p",
                "-an", "-y", str(reenc24),
            ],
            check=True,
        )
        out24 = self.tmp / "stealth_out24.bin"
        dec24 = decode_perceptual_video(reenc24, out24, password="stealth-key", force=True)
        self.assertEqual(out24.read_bytes(), payload)
        self.assertEqual(dec24["sha256_hex"], expected_sha)


class TestStegoCLI(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.cover = self.tmp / "cli_cover.mp4"
        _make_cover_video(self.cover, width=1280, height=720, duration=1.5, fps=30, bframes=2)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_cli_keygen_capacity_and_stego_roundtrip(self) -> None:
        # 1. keygen
        kf = self.tmp / "team.key"
        kg = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "keygen", "-o", str(kf), "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(json.loads(kg.stdout)["keyfile_path"], str(kf))
        self.assertTrue(kf.is_file())

        # 2. capacity
        cap = subprocess.run(
            [sys.executable, str(CLI_SCRIPT), "capacity", "--preset", "stego-balanced", "--json"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(json.loads(cap.stdout)["config"]["mode"], "stego-perceptual")

        # 3. unencrypted warning on stderr
        out_unenc = self.tmp / "unenc_sei.mp4"
        warn_res = subprocess.run(
            [
                sys.executable, str(CLI_SCRIPT), "encode",
                "--cover", str(self.cover),
                "--preset", "stego-sei",
                "--text", "hello plaintext",
                "-o", str(out_unenc),
                "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("without encryption", warn_res.stderr)
        self.assertFalse(json.loads(warn_res.stdout)["encrypted"])

        # 4. encrypted SEI encode + info + decode via keyfile
        out_enc = self.tmp / "enc_sei.mp4"
        enc_res = subprocess.run(
            [
                sys.executable, str(CLI_SCRIPT), "encode",
                "--cover", str(self.cover),
                "--preset", "stego-sei",
                "--text", "Top secret rendezvous!",
                "--keyfile", str(kf),
                "-o", str(out_enc),
                "--progress", "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        enc_data = json.loads(enc_res.stdout)
        self.assertTrue(enc_data["encrypted"])
        self.assertTrue(enc_data["is_text"])
        self.assertIn("PROGRESS:", enc_res.stderr)

        info_res = subprocess.run(
            [
                sys.executable, str(CLI_SCRIPT), "info",
                str(out_enc), "--keyfile", str(kf), "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        info_data = json.loads(info_res.stdout)
        self.assertEqual(info_data["stego_mode"], "stego-sei")
        self.assertTrue(info_data["encrypted"])

        dec_file = self.tmp / "decoded_msg.txt"
        dec_res = subprocess.run(
            [
                sys.executable, str(CLI_SCRIPT), "decode",
                str(out_enc), "-o", str(dec_file), "--keyfile", str(kf), "--force", "--json",
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        dec_data = json.loads(dec_res.stdout)
        self.assertEqual(dec_file.read_text(encoding="utf-8"), "Top secret rendezvous!")
        self.assertEqual(dec_data["sha256_hex"], enc_data["sha256_hex"])


if __name__ == "__main__":
    unittest.main()

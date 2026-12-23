"""Black-box bidirectional cross-compatibility tests: videoencode.py <-> native Rust CLI."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from videoencode.presets import PRESETS

REPO_ROOT = Path(__file__).resolve().parent.parent
CLI_SCRIPT = REPO_ROOT / "videoencode.py"
RUST_DIR = REPO_ROOT / "rust"
EXE_SUFFIX = ".exe" if os.name == "nt" else ""


def _find_rust_binary() -> Path:
    env_bin = os.environ.get("VIDEOENCODE_BIN")
    if env_bin:
        candidate = Path(env_bin)
        if candidate.is_file():
            return candidate
        raise FileNotFoundError(f"VIDEOENCODE_BIN points to non-existent file: {env_bin}")

    release_bin = RUST_DIR / "target" / "release" / f"videoencode{EXE_SUFFIX}"
    if release_bin.is_file():
        return release_bin

    debug_bin = RUST_DIR / "target" / "debug" / f"videoencode{EXE_SUFFIX}"
    if debug_bin.is_file():
        return debug_bin

    subprocess.run(
        ["cargo", "build", "-p", "videoencode-cli"],
        cwd=RUST_DIR,
        check=True,
    )
    if debug_bin.is_file():
        return debug_bin
    raise FileNotFoundError(f"Failed to locate or build native binary at {debug_bin}")


def _make_cover_video(
    path: Path,
    *,
    width: int = 1920,
    height: int = 1080,
    duration: float = 1.5,
    fps: int = 30,
) -> None:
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
        "ultrafast",
        "-crf",
        "20",
        "-bf",
        "2",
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


class TestRustPythonCrossCompat(unittest.TestCase):
    rust_bin: Path
    _cls_tmp: tempfile.TemporaryDirectory[str]
    cover_1080p: Path

    @classmethod
    def setUpClass(cls) -> None:
        cls.rust_bin = _find_rust_binary()
        cls._cls_tmp = tempfile.TemporaryDirectory(prefix="venc_rust_compat_cls_")
        cls.cover_1080p = Path(cls._cls_tmp.name) / "cover_1080p.mp4"
        _make_cover_video(cls.cover_1080p, width=1920, height=1080, duration=2.0, fps=30)

    @classmethod
    def tearDownClass(cls) -> None:
        cls._cls_tmp.cleanup()

    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="venc_rust_compat_")
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_cli(
        self,
        engine: str,
        args: list[str],
        *,
        env: dict[str, str] | None = None,
        cwd: Path | None = None,
        check: bool = True,
    ) -> subprocess.CompletedProcess[str]:
        if engine == "python":
            cmd = [sys.executable, str(CLI_SCRIPT), *args]
        elif engine == "rust":
            cmd = [str(self.rust_bin), *args]
        else:
            raise ValueError(f"Unknown engine: {engine}")
        return subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            env=env,
            cwd=cwd,
            check=check,
        )

    def _run_json(self, engine: str, args: list[str]) -> dict:
        res = self._run_cli(engine, [*args, "--json"])
        try:
            return json.loads(res.stdout)
        except json.JSONDecodeError as exc:
            self.fail(
                f"{engine} JSON decode failed for {args}: {exc}\n"
                f"stdout={res.stdout!r}\nstderr={res.stderr!r}"
            )

    def _assert_bidirectional_file(
        self,
        *,
        label: str,
        payload: bytes,
        filename: str,
        encode_args_builder,
        secret_args: list[str] | None = None,
        expected_stego_mode: str | None = None,
        expected_encrypted: bool | None = None,
        skip_python_encode_on_nt: bool = False,
    ) -> None:
        secret = secret_args or []
        expected_sha = hashlib.sha256(payload).hexdigest()

        for enc_engine, dec_engine in (("python", "rust"), ("rust", "python")):
            with self.subTest(case=label, direction=f"{enc_engine}->{dec_engine}"):
                if skip_python_encode_on_nt and os.name == "nt" and enc_engine == "python":
                    self.skipTest("videoencode.py raw encode requires POSIX pass_fds")
                case_dir = self.tmp / f"{label}_{enc_engine}_to_{dec_engine}"
                case_dir.mkdir(parents=True, exist_ok=True)
                src = case_dir / filename
                src.write_bytes(payload)

                ext = ".mp4" if expected_stego_mode or "youtube" in label else (
                    ".mkv" if "playable" in label else ".nut"
                )
                video_path = case_dir / f"encoded{ext}"
                dec_dir = case_dir / "decoded_out"
                dec_dir.mkdir()

                enc_cmd = encode_args_builder(src, video_path)
                enc_json = self._run_json(enc_engine, enc_cmd)
                self.assertEqual(enc_json["sha256_hex"], expected_sha)
                self.assertTrue(video_path.is_file())

                info_json = self._run_json(dec_engine, ["info", str(video_path), *secret])
                self.assertEqual(info_json["header"]["filename"], filename)
                self.assertEqual(info_json["header"]["file_size"], len(payload))
                self.assertEqual(info_json["header"]["sha256_hex"], expected_sha)
                if expected_stego_mode is not None:
                    self.assertEqual(info_json.get("stego_mode"), expected_stego_mode)
                if expected_encrypted is not None:
                    self.assertEqual(info_json.get("encrypted"), expected_encrypted)

                # Pass a directory as -o? CLI expects file path or omits -o; test explicit file + filename check
                restored_path = dec_dir / filename
                dec_json = self._run_json(
                    dec_engine,
                    ["decode", str(video_path), "-o", str(restored_path), "--force", *secret],
                )
                self.assertEqual(dec_json["filename"], filename)
                self.assertEqual(dec_json["file_size"], len(payload))
                self.assertEqual(dec_json["sha256_hex"], expected_sha)
                self.assertEqual(restored_path.read_bytes(), payload)
                if expected_stego_mode is not None:
                    self.assertEqual(dec_json.get("stego_mode"), expected_stego_mode)
                if expected_encrypted is not None:
                    self.assertEqual(dec_json.get("encrypted"), expected_encrypted)

    def test_raw_bidirectional_compat(self) -> None:
        raw_cases = [
            ("playable", "playable.bin", ["--preset", "playable", "--width", "64", "--height", "64"], 75_000),
            ("1080p-raw", "raw1080.dat", ["--preset", "1080p-raw", "--width", "64", "--height", "64"], 160_000),
            ("max", "max_raw.bin", ["--preset", "max", "--width", "64", "--height", "64"], 180_000),
        ]
        for preset, fname, extra_args, size in raw_cases:
            payload = os.urandom(size)
            self._assert_bidirectional_file(
                label=f"raw_{preset}",
                payload=payload,
                filename=fname,
                encode_args_builder=lambda s, o, ea=extra_args: ["encode", str(s), "-o", str(o), *ea],
                skip_python_encode_on_nt=True,
            )

    def test_youtube_bidirectional_compat(self) -> None:
        yt_cases = [
            ("youtube", "yt_payload.bin", 6_000),
            ("youtube-safe", "yt_safe_payload.bin", 2_800),
        ]
        for preset, fname, size in yt_cases:
            payload = os.urandom(size)
            self._assert_bidirectional_file(
                label=f"yt_{preset}",
                payload=payload,
                filename=fname,
                encode_args_builder=lambda s, o, p=preset: ["encode", str(s), "-o", str(o), "--preset", p],
            )

    def test_stego_sei_bidirectional_compat(self) -> None:
        # 1. Binary payload with keyfile
        kf = self.tmp / "sei_shared.key"
        self._run_json("rust", ["keygen", "-o", str(kf)])
        self._assert_bidirectional_file(
            label="stego_sei_keyfile",
            payload=os.urandom(48_000),
            filename="sei_secret.bin",
            encode_args_builder=lambda s, o: [
                "encode", str(s), "--cover", str(self.cover_1080p), "-o", str(o),
                "--preset", "stego-sei", "--keyfile", str(kf),
            ],
            secret_args=["--keyfile", str(kf)],
            expected_stego_mode="stego-sei",
            expected_encrypted=True,
        )

        # 2. Inline secret text with passphrase
        secret_text = "Rendezvous at 21:30 — cross-verified SEI secret! 🔐"
        expected_sha = hashlib.sha256(secret_text.encode("utf-8")).hexdigest()
        for enc_engine, dec_engine in (("python", "rust"), ("rust", "python")):
            with self.subTest(case="stego_sei_text_pw", direction=f"{enc_engine}->{dec_engine}"):
                stego_mp4 = self.tmp / f"sei_text_{enc_engine}.mp4"
                out_txt = self.tmp / f"sei_text_{enc_engine}_to_{dec_engine}.txt"
                enc_json = self._run_json(
                    enc_engine,
                    [
                        "encode", "--cover", str(self.cover_1080p), "-o", str(stego_mp4),
                        "--preset", "stego-sei", "--text", secret_text, "--password", "sei-pw-99",
                    ],
                )
                self.assertEqual(enc_json["sha256_hex"], expected_sha)
                self.assertTrue(enc_json["encrypted"])
                self.assertTrue(enc_json["is_text"])

                info_json = self._run_json(
                    dec_engine, ["info", str(stego_mp4), "--password", "sei-pw-99"]
                )
                self.assertEqual(info_json["stego_mode"], "stego-sei")
                self.assertTrue(info_json["encrypted"])
                self.assertTrue(info_json["is_text"])
                self.assertEqual(info_json["header"]["sha256_hex"], expected_sha)

                dec_json = self._run_json(
                    dec_engine,
                    ["decode", str(stego_mp4), "-o", str(out_txt), "--force", "--password", "sei-pw-99"],
                )
                self.assertEqual(dec_json["sha256_hex"], expected_sha)
                self.assertTrue(dec_json["is_text"])
                self.assertEqual(out_txt.read_text(encoding="utf-8"), secret_text)

    def test_stego_qim_bidirectional_compat(self) -> None:
        kf = self.tmp / "qim_shared.key"
        self._run_json("python", ["keygen", "-o", str(kf)])

        qim_cases = [
            ("stego-high", "passphrase", ["--password", "qim-pw-alpha"], True, 3_500, "high_pw.bin"),
            ("stego-high", "keyfile", ["--keyfile", str(kf)], True, 3_500, "high_kf.bin"),
            ("stego-balanced", "passphrase", ["--password", "qim-pw-beta"], True, 1_500, "bal_pw.bin"),
            ("stego-balanced", "keyfile", ["--keyfile", str(kf)], True, 1_500, "bal_kf.bin"),
            ("stego-stealth", "passphrase", ["--password", "qim-pw-stealth"], True, 1_500, "stealth_pw.bin"),
            ("stego-stealth", "keyfile", ["--keyfile", str(kf)], True, 1_500, "stealth_kf.bin"),
            ("stego-high", "unencrypted", [], False, 2_000, "high_plain.bin"),
        ]
        for preset, sec_label, sec_args, is_enc, size, fname in qim_cases:
            payload = os.urandom(size)
            self._assert_bidirectional_file(
                label=f"{preset}_{sec_label}",
                payload=payload,
                filename=fname,
                encode_args_builder=lambda s, o, p=preset, sa=sec_args: [
                    "encode", str(s), "--cover", str(self.cover_1080p), "-o", str(o),
                    "--preset", p, "--repeats", "2", *sa,
                ],
                secret_args=sec_args,
                expected_stego_mode=preset,
                expected_encrypted=is_enc,
            )

    def test_new_stego_modes_bidirectional_compat(self) -> None:
        cases = [
            ("stego-dsss", b"Secret DSSS payload!", "dsss.txt", ["--password", "dsss-pw-1"], "1"),
            ("stego-jnd", b"Secret JND payload!", "jnd.txt", ["--password", "jnd-pw-2"], "1"),
            ("stego-chroma", b"Secret CbCr payload!", "chroma.txt", ["--password", "chr-pw-3"], "1"),
            ("stego-temporal", b"Secret GOP-4 payload!", "temp.txt", ["--password", "tmp-pw-4"], "1"),
            ("stego-stdm", b"Secret STDM!", "stdm.txt", ["--password", "stdm-pw-6"], "1"),
            ("stego-jnd-wp", b"Secret JND-WP!", "wp.txt", ["--password", "wp-pw-7"], "1"),
            ("stego-dwt-svd", b"Hi!", "d.txt", ["--password", "dwt-pw-8"], "1"),
            ("stego-iss", b"Secret ISS!", "iss.txt", ["--password", "iss-pw-9"], "1"),
            ("stego-audio", b"Hi audio!", "audio.txt", ["--password", "aud-pw-5"], "1"),
        ]
        for preset, payload, fname, sec_args, reps in cases:
            self._assert_bidirectional_file(
                label=f"{preset}_pw",
                payload=payload,
                filename=fname,
                encode_args_builder=lambda s, o, p=preset, sa=sec_args, r=reps: [
                    "encode", str(s), "--cover", str(self.cover_1080p), "-o", str(o),
                    "--preset", p, "--repeats", r, *sa,
                ],
                secret_args=sec_args,
                expected_stego_mode=preset,
                expected_encrypted=True,
            )

    def test_keygen_and_capacity_json_compat(self) -> None:
        # 1. Cross-compatible keygen (Rust -> Python and Python -> Rust)
        rust_kf = self.tmp / "from_rust.key"
        py_kf = self.tmp / "from_python.key"

        r_kg = self._run_json("rust", ["keygen", "-o", str(rust_kf)])
        p_kg = self._run_json("python", ["keygen", "-o", str(py_kf)])
        self.assertEqual(r_kg["keyfile_path"], str(rust_kf))
        self.assertEqual(p_kg["keyfile_path"], str(py_kf))
        self.assertTrue(rust_kf.is_file())
        self.assertTrue(py_kf.is_file())
        if os.name != "nt":
            self.assertEqual(stat.S_IMODE(rust_kf.stat().st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(py_kf.stat().st_mode), 0o600)

        # Rust keyfile accepted by Python stego encode + decode; Python keyfile accepted by Rust
        for producer, consumer, kf in (("rust", "python", rust_kf), ("python", "rust", py_kf)):
            with self.subTest(keygen_from=producer, used_by=consumer):
                stego_vid = self.tmp / f"kg_{producer}_used_by_{consumer}.mp4"
                out_txt = self.tmp / f"kg_{producer}_out.txt"
                msg = f"keyfile from {producer} decoded by {consumer}"
                self._run_json(
                    producer,
                    [
                        "encode", "--cover", str(self.cover_1080p), "-o", str(stego_vid),
                        "--preset", "stego-sei", "--text", msg, "--keyfile", str(kf),
                    ],
                )
                dec = self._run_json(
                    consumer,
                    ["decode", str(stego_vid), "-o", str(out_txt), "--force", "--keyfile", str(kf)],
                )
                self.assertTrue(dec["encrypted"])
                self.assertEqual(out_txt.read_text(encoding="utf-8"), msg)

        # 2. capacity --json parity across every preset
        for preset_name in sorted(PRESETS.keys()):
            with self.subTest(preset=preset_name):
                py_cap = self._run_json("python", ["capacity", "--preset", preset_name, "--duration", "10"])
                rs_cap = self._run_json("rust", ["capacity", "--preset", preset_name, "--duration", "10"])
                for key in (
                    "preset",
                    "duration_sec",
                    "v_frame_bytes",
                    "a_frame_bytes",
                    "frame_capacity_bytes",
                    "video_bytes_per_sec",
                    "audio_bytes_per_sec",
                    "total_bytes_per_sec",
                    "total_bytes",
                    "config",
                ):
                    self.assertEqual(rs_cap[key], py_cap[key], f"Mismatch in {key} for preset {preset_name}")
                self.assertAlmostEqual(rs_cap["video_bps"], py_cap["video_bps"], places=4)
                self.assertAlmostEqual(rs_cap["audio_bps"], py_cap["audio_bps"], places=4)
                self.assertAlmostEqual(rs_cap["total_bps"], py_cap["total_bps"], places=4)

    def test_missing_path_diagnostic_and_python_independence(self) -> None:
        # 1. Stripped PATH -> clean non-panicking diagnostic mentioning ffmpeg or ffprobe
        sample = self.tmp / "sample.bin"
        sample.write_bytes(b"diagnostic payload 12345")
        out_vid = self.tmp / "missing_path.mkv"

        stripped_env = {k: v for k, v in os.environ.items() if k.upper() != "PATH"}
        stripped_env["PATH"] = ""

        enc_res = self._run_cli(
            "rust",
            ["encode", str(sample), "-o", str(out_vid), "--preset", "playable", "--width", "64", "--height", "64"],
            env=stripped_env,
            cwd=self.tmp,
            check=False,
        )
        self.assertNotEqual(enc_res.returncode, 0)
        self.assertNotIn("panicked at", enc_res.stderr)
        self.assertRegex(enc_res.stderr.lower(), r"ffmpeg|ffprobe")

        info_res = self._run_cli(
            "rust",
            ["info", str(self.cover_1080p)],
            env=stripped_env,
            cwd=self.tmp,
            check=False,
        )
        self.assertNotEqual(info_res.returncode, 0)
        self.assertNotIn("panicked at", info_res.stderr)
        self.assertRegex(info_res.stderr.lower(), r"ffmpeg|ffprobe")

        # 2. Runs cleanly in an isolated temp CWD with ONLY ffmpeg/ffprobe on PATH (no python3 / videoencode.py)
        ffmpeg_bin = shutil.which("ffmpeg")
        ffprobe_bin = shutil.which("ffprobe")
        self.assertIsNotNone(ffmpeg_bin)
        self.assertIsNotNone(ffprobe_bin)

        tool_dir = self.tmp / "isolated_tools"
        tool_dir.mkdir()
        ffmpeg_link = tool_dir / f"ffmpeg{EXE_SUFFIX}"
        ffprobe_link = tool_dir / f"ffprobe{EXE_SUFFIX}"
        try:
            ffmpeg_link.symlink_to(Path(ffmpeg_bin))
            ffprobe_link.symlink_to(Path(ffprobe_bin))
        except OSError:
            shutil.copy2(ffmpeg_bin, ffmpeg_link)
            shutil.copy2(ffprobe_bin, ffprobe_link)

        isolated_env = {k: v for k, v in os.environ.items() if k.upper() != "PATH"}
        isolated_env["PATH"] = str(tool_dir)

        cap_res = self._run_cli(
            "rust",
            ["capacity", "--preset", "max", "--json"],
            env=isolated_env,
            cwd=self.tmp,
            check=True,
        )
        self.assertEqual(json.loads(cap_res.stdout)["preset"], "max")

        iso_vid = self.tmp / "isolated.mkv"
        iso_dec = self.tmp / "isolated_dec.bin"
        self._run_cli(
            "rust",
            ["encode", str(sample), "-o", str(iso_vid), "--preset", "playable", "--width", "64", "--height", "64"],
            env=isolated_env,
            cwd=self.tmp,
            check=True,
        )
        self._run_cli(
            "rust",
            ["decode", str(iso_vid), "-o", str(iso_dec)],
            env=isolated_env,
            cwd=self.tmp,
            check=True,
        )
        self.assertEqual(iso_dec.read_bytes(), b"diagnostic payload 12345")


if __name__ == "__main__":
    unittest.main()

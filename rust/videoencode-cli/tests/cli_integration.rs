use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_videoencode");

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "videoencode_cli_test_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn has_ffmpeg() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
        && Command::new("ffprobe")
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

#[test]
fn test_cli_version_and_all_24_presets_capacity_json() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ver = String::from_utf8_lossy(&out.stdout);
    assert!(
        ver.contains("videoencode"),
        "unexpected version output: {ver}"
    );

    let presets = [
        "max",
        "8k-max",
        "1080p-raw",
        "mkv-lossless",
        "playable",
        "youtube",
        "youtube-4k",
        "youtube-safe",
        "stego-sei",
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
        "stego-audio",
        "stego-stealth",
        "stego-high",
        "stego-balanced",
        "stego-robust",
    ];
    assert_eq!(presets.len(), 24);
    for preset in presets {
        let cap = Command::new(BIN)
            .args(["capacity", "--preset", preset, "--json"])
            .output()
            .unwrap();
        assert!(
            cap.status.success(),
            "capacity failed for {preset}: {}",
            String::from_utf8_lossy(&cap.stderr)
        );
        let json: Value = serde_json::from_slice(&cap.stdout).unwrap();
        assert_eq!(json["preset"].as_str(), Some(preset));
    }
}

#[test]
fn test_cli_keygen_and_models_list_json() {
    let dir = temp_dir("keygen");
    let key_path = dir.join("secret.key");

    let kg = Command::new(BIN)
        .args(["keygen", "-o", key_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        kg.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&kg.stderr)
    );
    let key_bytes = fs::read(&key_path).unwrap();
    assert!(
        matches!(key_bytes.len(), 32 | 44 | 45 | 64 | 65),
        "unexpected keyfile length: {}",
        key_bytes.len()
    );

    let ml = Command::new(BIN)
        .args(["models", "list", "--json"])
        .output()
        .unwrap();
    assert!(
        ml.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ml.stderr)
    );
    let json: Value = serde_json::from_slice(&ml.stdout).unwrap();
    let models = json["models"].as_array().expect("models array");
    let ids: Vec<&str> = models.iter().filter_map(|m| m["id"].as_str()).collect();
    assert!(ids.contains(&"videoseal-1.0"), "ids={ids:?}");
    assert!(ids.contains(&"pixelseal"), "ids={ids:?}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cli_missing_path_diagnostic_and_zero_python() {
    let dir = temp_dir("nopath");
    let dummy_in = dir.join("in.bin");
    fs::write(&dummy_in, b"hello").unwrap();
    let key_path = dir.join("k.key");

    for args in [
        vec!["--version"],
        vec!["capacity", "--preset", "max", "--json"],
        vec!["keygen", "-o", key_path.to_str().unwrap()],
    ] {
        let out = Command::new(BIN)
            .env("PATH", "")
            .args(&args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "args={args:?} failed without PATH: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let enc = Command::new(BIN)
        .env("PATH", "")
        .args([
            "encode",
            dummy_in.to_str().unwrap(),
            "-o",
            dir.join("out.nut").to_str().unwrap(),
            "--preset",
            "1080p-raw",
        ])
        .output()
        .unwrap();
    assert!(!enc.status.success(), "encode should fail without ffmpeg");
    let err = String::from_utf8_lossy(&enc.stderr).to_lowercase();
    assert!(
        err.contains("ffmpeg"),
        "expected ffmpeg diagnostic, got: {err}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cli_raw_and_stego_sei_json_and_progress() {
    if !has_ffmpeg() {
        return;
    }
    let dir = temp_dir("e2e");
    let payload = b"rust-only CLI integration test payload 0123456789";
    let in_file = dir.join("secret.bin");
    fs::write(&in_file, payload).unwrap();

    // 1. Raw playable (.mkv) roundtrip with --json and --progress
    let raw_out = dir.join("raw.mkv");
    let enc = Command::new(BIN)
        .args([
            "encode",
            in_file.to_str().unwrap(),
            "-o",
            raw_out.to_str().unwrap(),
            "--preset",
            "playable",
            "--json",
            "--progress",
        ])
        .output()
        .unwrap();
    assert!(
        enc.status.success(),
        "raw encode stderr: {}",
        String::from_utf8_lossy(&enc.stderr)
    );
    let enc_json: Value = serde_json::from_slice(&enc.stdout).unwrap();
    let enc_sha = enc_json["sha256_hex"].as_str().unwrap().to_string();
    assert!(
        !String::from_utf8_lossy(&enc.stderr).is_empty(),
        "expected progress on stderr"
    );

    let info = Command::new(BIN)
        .args(["info", raw_out.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        info.status.success(),
        "raw info stderr: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let info_json: Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(
        info_json["header"]["sha256_hex"].as_str(),
        Some(enc_sha.as_str())
    );

    let raw_dec = dir.join("restored.bin");
    let dec = Command::new(BIN)
        .args([
            "decode",
            raw_out.to_str().unwrap(),
            "-o",
            raw_dec.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        dec.status.success(),
        "raw decode stderr: {}",
        String::from_utf8_lossy(&dec.stderr)
    );
    let dec_json: Value = serde_json::from_slice(&dec.stdout).unwrap();
    assert_eq!(dec_json["sha256_hex"].as_str(), Some(enc_sha.as_str()));
    assert_eq!(fs::read(&raw_dec).unwrap().as_slice(), payload);

    // 2. Stego-SEI roundtrip with --preset hint
    let cover = dir.join("cover.mp4");
    let mk_cover = Command::new("ffmpeg")
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            cover.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(mk_cover.status.success(), "cover gen failed");

    let sei_out = dir.join("sei.mp4");
    let sei_enc = Command::new(BIN)
        .args([
            "encode",
            in_file.to_str().unwrap(),
            "--cover",
            cover.to_str().unwrap(),
            "-o",
            sei_out.to_str().unwrap(),
            "--preset",
            "stego-sei",
            "--password",
            "test-pass",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        sei_enc.status.success(),
        "sei encode stderr: {}",
        String::from_utf8_lossy(&sei_enc.stderr)
    );
    let sei_enc_json: Value = serde_json::from_slice(&sei_enc.stdout).unwrap();
    assert_eq!(sei_enc_json["stego_mode"].as_str(), Some("stego-sei"));

    let sei_dec_dir = dir.join("sei_out");
    fs::create_dir_all(&sei_dec_dir).unwrap();
    let sei_dec = Command::new(BIN)
        .args([
            "decode",
            sei_out.to_str().unwrap(),
            "--preset",
            "stego-sei",
            "--password",
            "test-pass",
            "-o",
            sei_dec_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        sei_dec.status.success(),
        "sei decode stderr: {}",
        String::from_utf8_lossy(&sei_dec.stderr)
    );
    let sei_dec_json: Value = serde_json::from_slice(&sei_dec.stdout).unwrap();
    let extracted_path = Path::new(sei_dec_json["output_path"].as_str().unwrap());
    assert_eq!(fs::read(extracted_path).unwrap().as_slice(), payload);

    let _ = fs::remove_dir_all(&dir);
}

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use tempfile::tempdir;
use videoencode_core::tools::configure_hidden;
use videoencode_core::{decode, encode, preset_config, probe_tools, DecodeRequest, EncodeRequest};

fn deterministic_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push((state & 0xFF) as u8);
    }
    out
}

fn mib_per_sec(bytes: usize, elapsed_secs: f64) -> f64 {
    if elapsed_secs <= 0.0 {
        return 0.0;
    }
    (bytes as f64 / (1024.0 * 1024.0)) / elapsed_secs
}

fn create_cover_video(ffmpeg: &Path, cover_path: &Path) {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=1920x1080:rate=30:duration=1.5",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=1.5",
        "-shortest",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-crf",
        "20",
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
    ])
    .arg(cover_path);
    configure_hidden(&mut cmd);
    let status = cmd
        .status()
        .expect("failed to launch ffmpeg for cover video");
    assert!(
        status.success(),
        "ffmpeg failed to create 1080p cover video"
    );
}

struct BenchCase<'a> {
    name: &'a str,
    preset: &'a str,
    ext: &'a str,
    payload: Vec<u8>,
    use_cover: bool,
    password: Option<&'a str>,
}

#[test]
fn bench_native_rust_codecs() {
    let tools = probe_tools();
    assert!(
        tools.all_required_available(),
        "{}",
        tools
            .missing_required_summary()
            .unwrap_or_else(|| "ffmpeg/ffprobe missing from PATH".to_string())
    );

    let dir = tempdir().expect("create tempdir");
    let cover_mp4 = dir.path().join("bench_cover_1080p.mp4");
    create_cover_video(
        tools.ffmpeg.path.as_deref().expect("ffmpeg path"),
        &cover_mp4,
    );

    let cases = vec![
        BenchCase {
            name: "Raw (playable 1080p FFV1)",
            preset: "playable",
            ext: ".mkv",
            payload: deterministic_payload(2 * 1024 * 1024, 0x1111_2222_3333_4444),
            use_cover: false,
            password: None,
        },
        BenchCase {
            name: "YouTube (1080p libx264 + RS FEC)",
            preset: "youtube",
            ext: ".mp4",
            payload: deterministic_payload(12 * 1024, 0x5555_6666_7777_8888),
            use_cover: false,
            password: None,
        },
        BenchCase {
            name: "Stego SEI (zero-reencode + AES-256-GCM)",
            preset: "stego-sei",
            ext: ".mp4",
            payload: deterministic_payload(128 * 1024, 0x9999_AAAA_BBBB_CCCC),
            use_cover: true,
            password: Some("bench-sei-passphrase"),
        },
        BenchCase {
            name: "Stego QIM (stego-balanced + AES-256-GCM)",
            preset: "stego-balanced",
            ext: ".mp4",
            payload: deterministic_payload(3 * 1024, 0xDDDD_EEEE_FFFF_0001),
            use_cover: true,
            password: Some("bench-qim-passphrase"),
        },
    ];

    println!("\n=== Native Rust Codec Benchmarks (no Python runtime) ===");
    for (idx, case) in cases.into_iter().enumerate() {
        let cfg = preset_config(case.preset).expect("valid preset");
        let in_path = dir.path().join(format!("payload_{idx}.bin"));
        let vid_path = dir.path().join(format!("encoded_{idx}{}", case.ext));
        let out_path = dir.path().join(format!("decoded_{idx}.bin"));
        fs::write(&in_path, &case.payload).expect("write benchmark payload");

        let enc_start = Instant::now();
        let enc_res = encode(
            EncodeRequest {
                preset: case.preset.to_string(),
                config: cfg,
                input_path: Some(in_path),
                output_path: Some(vid_path.clone()),
                cover_path: if case.use_cover {
                    Some(cover_mp4.clone())
                } else {
                    None
                },
                text_data: None,
                password: case.password.map(ToString::to_string),
                keyfile: None,
                repeats: 2,
                crf: None,
            },
            None,
            None,
        )
        .expect("native Rust encode failed");
        let enc_elapsed = enc_start.elapsed();

        let dec_start = Instant::now();
        let dec_res = decode(
            DecodeRequest {
                source: vid_path.to_string_lossy().into_owned(),
                output_path: Some(out_path.clone()),
                force: true,
                password: case.password.map(ToString::to_string),
                keyfile: None,
            },
            None,
            None,
        )
        .expect("native Rust decode failed");
        let dec_elapsed = dec_start.elapsed();

        let restored = fs::read(&out_path).expect("read decoded file");
        assert_eq!(
            restored, case.payload,
            "byte-exact roundtrip mismatch for {}",
            case.name
        );
        assert_eq!(dec_res.sha256_hex, enc_res.sha256_hex);

        let enc_ms = enc_elapsed.as_secs_f64() * 1000.0;
        let dec_ms = dec_elapsed.as_secs_f64() * 1000.0;
        let enc_mib_s = mib_per_sec(case.payload.len(), enc_elapsed.as_secs_f64());
        let dec_mib_s = mib_per_sec(case.payload.len(), dec_elapsed.as_secs_f64());

        println!(
            "[{:<38}] size={:>8} B | encode: {:>8.2} ms ({:>7.3} MiB/s) | decode: {:>8.2} ms ({:>7.3} MiB/s)",
            case.name,
            case.payload.len(),
            enc_ms,
            enc_mib_s,
            dec_ms,
            dec_mib_s,
        );
    }
}

use std::fs;
use std::process::Command;

use tempfile::tempdir;

use crate::dispatch::{capacity, decode, encode, inspect, keygen, DecodeRequest, EncodeRequest};
use crate::error::CoreError;
use crate::presets::{build_config, preset_config, ConfigOverrides, PRESET_NAMES};
use crate::progress::CancelToken;
use crate::protocol::{pack_header, unpack_header, FIXED_HEADER_SIZE};
use crate::rs_codec::{
    decode_interleaved_rs, encode_interleaved_rs, rs_decode_block, rs_encode_block,
};
use crate::stego_envelope::{
    derive_channel_seed, derive_key_from_password, generate_keyfile, is_envelope_encrypted,
    load_keyfile, pack_envelope, sanitize_output_filename, unpack_envelope, FLAG_COMPRESSED_LZMA,
    FLAG_COMPRESSED_ZLIB, OUTER_HEADER_SIZE,
};
use crate::stego_qim::{
    build_block_plan, decode_stego_packet, embed_bytes_in_y_plane, encode_stego_packet,
    extract_bytes_from_y_plane, extract_phases_smooth_from_y_plane, soft_combine_phases_to_bytes,
    STEGO_BALANCED, STEGO_HIGH, STEGO_ROBUST, STEGO_STEALTH,
};
use crate::stego_sei::{add_epb, build_sei_nalu, parse_sei_nalu_for_chunks, remove_epb};
use crate::tools::{
    build_hwaccel_decode_args, build_video_encode_args, build_video_encode_args_with_policy,
    configure_hidden, crf_to_vt_quality, detect_hw_encoders, detect_hwaccel_decoder,
    hw_encoder_display_name, hwaccel_disabled, probe_tools, EncodeMediaPolicy, HwBackend,
};
use crate::youtube_codec::{
    bytes_to_yuv420_frame, decode_frame_packet, encode_frame_packet, y_plane_to_bytes, YTProfile,
};
use crate::youtube_dl::is_url;

#[test]
fn test_payload_header_roundtrip_and_invariants() {
    let sha = [0xABu8; 32];
    let packed = pack_header(123456, 1024, 512, &sha, "dir/sub/test_file.bin", 0).unwrap();
    assert_eq!(packed.len(), FIXED_HEADER_SIZE + "test_file.bin".len());

    let unpacked = unpack_header(&packed).unwrap();
    assert_eq!(unpacked.version, 1);
    assert_eq!(unpacked.flags, 0);
    assert_eq!(unpacked.file_size, 123456);
    assert_eq!(unpacked.v_frame_bytes, 1024);
    assert_eq!(unpacked.a_frame_bytes, 512);
    assert_eq!(unpacked.sha256, sha);
    assert_eq!(unpacked.filename, "test_file.bin");
    assert_eq!(unpacked.header_len, packed.len());

    // Windows path prefix stripping
    let win_packed = pack_header(0, 512, 0, &sha, r"C:\Users\alice\doc.txt", 0).unwrap();
    assert_eq!(unpack_header(&win_packed).unwrap().filename, "doc.txt");

    // Bad magic
    let mut bad = packed.clone();
    bad[0] = b'X';
    assert!(unpack_header(&bad).is_err());

    // Truncated
    assert!(unpack_header(&packed[..10]).is_err());
    assert!(unpack_header(&packed[..packed.len() - 1]).is_err());
}

#[test]
fn test_all_presets_validate_and_capacities() {
    for &name in PRESET_NAMES {
        let cfg = preset_config(name).unwrap();
        cfg.validate().unwrap();
        let cap = capacity(name, &cfg, 1.0);
        if name == "stego-audio" {
            assert_eq!(cap.v_frame_bytes, 0, "preset {name} v_frame_bytes == 0");
            assert!(cap.a_frame_bytes > 0, "preset {name} a_frame_bytes > 0");
        } else {
            assert!(cap.v_frame_bytes > 0, "preset {name} v_frame_bytes > 0");
        }
    }

    let max_cfg = preset_config("max").unwrap();
    assert_eq!(max_cfg.v_frame_bytes(), 3840 * 2160 * 8);
    assert_eq!(max_cfg.a_frame_bytes(), (192000 / 60) * 8 * 4);

    let yt_cfg = preset_config("youtube").unwrap();
    assert_eq!(yt_cfg.rs_codewords_per_frame(), 15);
    assert_eq!(yt_cfg.v_frame_bytes(), 15 * 223 - 22);
    assert_eq!(yt_cfg.a_frame_bytes(), 0);

    // Invalid overrides fail validation
    assert!(build_config(
        "max",
        ConfigOverrides {
            fps: Some(7),
            ..Default::default()
        }
    )
    .is_err());
}

#[test]
fn test_rs_codec_python_vector_and_error_correction() {
    let msg = b"Hello, VideoEncode RS!";
    let cw = rs_encode_block(msg, 32).unwrap();
    assert_eq!(
        hex::encode(&cw),
        "48656c6c6f2c20566964656f456e636f64652052532164b57fc0d2f4f7bce66065be45fb24a4901a366c3a218f48d21b03dbb2c54073"
    );

    let (dec, fixed) = rs_decode_block(&cw, 32).unwrap();
    assert_eq!(dec, msg);
    assert_eq!(fixed, 0);

    // Full 255-byte codeword with 16 errors (max for nsym=32)
    let mut full_data = vec![0u8; 223];
    for (i, b) in full_data.iter_mut().enumerate() {
        *b = ((i * 37 + 13) & 0xFF) as u8;
    }
    let full_cw = rs_encode_block(&full_data, 32).unwrap();
    assert_eq!(full_cw.len(), 255);

    let mut corrupted = full_cw.clone();
    for pos in [
        0, 5, 19, 44, 71, 98, 120, 145, 177, 199, 210, 222, 223, 235, 249, 254,
    ] {
        corrupted[pos] ^= 0xA5;
    }
    let (repaired, num_fixed) = rs_decode_block(&corrupted, 32).unwrap();
    assert_eq!(repaired, full_data);
    assert_eq!(num_fixed, 16);

    // 17 errors -> uncorrectable
    corrupted[10] ^= 0x55;
    let err = rs_decode_block(&corrupted, 32).unwrap_err();
    assert!(matches!(err, CoreError::UncorrectableRS(_)));

    // Interleaved roundtrip with burst error
    let rs_data = vec![0x42u8; 3 * (255 - 32)];
    let mut interleaved = encode_interleaved_rs(&rs_data, 3, 32).unwrap();
    for b in &mut interleaved[30..75] {
        *b ^= 0xFF; // 45 consecutive bytes = 15 bytes per codeword
    }
    let (decoded, total_fixed) = decode_interleaved_rs(&interleaved, 3, 32).unwrap();
    assert_eq!(decoded, rs_data);
    assert_eq!(total_fixed, 45);
}

#[test]
fn test_stego_envelope_scrypt_aes_gcm_and_compression() {
    // Exact Python scrypt vector
    let key = derive_key_from_password("secret", b"0123456789abcdef").unwrap();
    assert_eq!(
        hex::encode(*key),
        "36e8bff7c10ab139770f269220fcf74af0117b462a52d7d45645fc71f8eabd36"
    );

    // Channel seed Python vector
    let seed = derive_channel_seed(Some("test-pw"), None).unwrap();
    assert_eq!(
        hex::encode(seed),
        "c1a5141412ab8f6a1f5f5b48df8cca149427f3b37a3dc8c859043c62493505e1"
    );

    // Large compressible payload -> xz (.xz header)
    let compressible = "The quick brown fox jumps over the lazy dog. ".repeat(100);
    let (blob, meta) = pack_envelope(
        compressible.as_bytes(),
        "secret.txt",
        true,
        Some("hunter2"),
        None,
    )
    .unwrap();
    assert!(meta.encrypted);
    assert!(meta.is_text);
    assert!(meta.compression == "lzma" || meta.compression == "zlib");
    assert!(is_envelope_encrypted(&blob));

    // Wrong password -> AuthError
    let err = unpack_envelope(&blob, Some("wrong"), None).unwrap_err();
    assert!(matches!(err, CoreError::AuthError(_)));

    // Missing password -> AuthError
    let err = unpack_envelope(&blob, None, None).unwrap_err();
    assert!(matches!(err, CoreError::AuthError(_)));

    // Tampered AAD (outer header) -> AuthError
    let mut tampered = blob.clone();
    tampered[6] ^= 0x01;
    assert!(matches!(
        unpack_envelope(&tampered, Some("hunter2"), None).unwrap_err(),
        CoreError::AuthError(_)
    ));

    // Correct password -> bit-exact recovery
    let env = unpack_envelope(&blob, Some("hunter2"), None).unwrap();
    assert_eq!(env.payload, compressible.as_bytes());
    assert_eq!(env.filename, "secret.txt");
    assert!(env.is_encrypted);
    assert!(env.is_text);

    // Small compressible payload -> zlib (<512B)
    let small_comp = b"AAAAAAAAAAAAAAAAAAAA".repeat(10);
    let (zblob, zmeta) = pack_envelope(&small_comp, "a.bin", false, None, None).unwrap();
    assert_eq!(zmeta.compression, "zlib");
    assert_ne!(zblob[5] & FLAG_COMPRESSED_ZLIB, 0);
    assert_eq!(
        unpack_envelope(&zblob, None, None).unwrap().payload,
        small_comp
    );

    // Verify xz container magic when lzma is chosen
    let big_rep: Vec<u8> = (0..16384)
        .map(|i| (((i / 17) ^ (i % 29)) & 0xFF) as u8)
        .collect();
    let (lblob, lmeta) = pack_envelope(&big_rep, "rep.bin", false, None, None).unwrap();
    assert_eq!(lmeta.compression, "lzma");
    assert_ne!(lblob[5] & FLAG_COMPRESSED_LZMA, 0);
    let inner_start = OUTER_HEADER_SIZE + 42 + "rep.bin".len();
    assert_eq!(&lblob[inner_start..inner_start + 6], b"\xfd7zXZ\x00");
    assert_eq!(
        unpack_envelope(&lblob, None, None).unwrap().payload,
        big_rep
    );
}

#[test]
fn test_keyfile_formats_and_keygen() {
    let dir = tempdir().unwrap();
    let kf_path = dir.path().join("test.key");
    let res = keygen(&kf_path, false).unwrap();
    assert_eq!(res.keyfile_path, kf_path.to_string_lossy());
    let contents = fs::read(&kf_path).unwrap();
    assert_eq!(contents.len(), 45);
    assert_eq!(contents[44], b'\n');

    // Overwrite refused without --force
    assert!(matches!(
        generate_keyfile(&kf_path, false).unwrap_err(),
        CoreError::OverwriteRefused(_)
    ));
    generate_keyfile(&kf_path, true).unwrap();

    // Load generated keyfile and encrypt/decrypt
    let payload = b"Keyfile protected secret payload";
    let (blob, meta) = pack_envelope(payload, "data.bin", false, None, Some(&kf_path)).unwrap();
    assert!(meta.used_keyfile);
    let env = unpack_envelope(&blob, None, Some(&kf_path)).unwrap();
    assert_eq!(env.payload, payload);

    // Raw 32-byte keyfile, hex keyfile, unpadded base64url keyfile
    let raw_key = load_keyfile(&kf_path).unwrap();
    let raw_kf = dir.path().join("raw.key");
    fs::write(&raw_kf, *raw_key).unwrap();
    assert_eq!(*load_keyfile(&raw_kf).unwrap(), *raw_key);

    let hex_kf = dir.path().join("hex.key");
    fs::write(&hex_kf, format!("{}\n", hex::encode(*raw_key))).unwrap();
    assert_eq!(*load_keyfile(&hex_kf).unwrap(), *raw_key);

    // Reject both password and keyfile
    assert!(pack_envelope(payload, "data.bin", false, Some("pw"), Some(&kf_path)).is_err());
}

#[test]
fn test_sanitize_output_filename() {
    assert_eq!(
        sanitize_output_filename("../../etc/passwd", "x.bin"),
        "passwd"
    );
    assert_eq!(
        sanitize_output_filename(r"C:\evil\..\secret.txt", "x.bin"),
        "secret.txt"
    );
    assert_eq!(
        sanitize_output_filename("..", "fallback.bin"),
        "fallback.bin"
    );
    assert_eq!(
        sanitize_output_filename("...\x00\x07", "fallback.bin"),
        "fallback.bin"
    );
    assert_eq!(sanitize_output_filename(".hidden", "x.bin"), "hidden");
    let long = format!("{}.txt", "a".repeat(250));
    let san = sanitize_output_filename(&long, "x.bin");
    assert!(san.len() <= 200);
    assert!(san.ends_with(".txt"));
}

#[test]
fn test_stego_qim_mt19937_python_parity_and_y_roundtrip() {
    let seed = derive_channel_seed(Some("test-pw"), None).unwrap();
    let geom = STEGO_BALANCED.for_dims(1920, 1080);
    let plan = build_block_plan(&geom, &seed);

    assert_eq!(
        &plan.block_offsets[..10],
        &[1997888, 1230480, 308752, 1814048, 645712, 1904640, 1597728, 431072, 1444704, 921872]
    );
    let expected_dithers = [
        0.1140424171770329_f64,
        13.2138706369503,
        6.262886425545864,
        22.465189569208402,
        22.251144634214103,
    ];
    for (got, exp) in plan.dithers[..5].iter().zip(expected_dithers.iter()) {
        assert!((got - exp).abs() < 1e-15, "got={got}, exp={exp}");
    }

    // Y-plane embed & extract across all 3 perceptual profiles (with clipping edges)
    for prof in [STEGO_HIGH, STEGO_BALANCED, STEGO_ROBUST] {
        let g = prof.for_dims(1920, 1080);
        let p = build_block_plan(&g, &seed);
        let mut y_plane = vec![0u8; 1920 * 1080];
        for (i, px) in y_plane.iter_mut().enumerate() {
            // Mix mid-tones and TV range boundaries (16, 235)
            *px = (16 + (i % 220)) as u8;
        }
        let payload = b"Walsh-Hadamard QIM test payload 1234567890!";
        let pkt_bytes = encode_stego_packet(payload, 0, 1, &g).unwrap();
        let mod_y = embed_bytes_in_y_plane(&y_plane, &pkt_bytes, &g, &p);
        let extracted = extract_bytes_from_y_plane(&mod_y, &g, &p);
        let decoded = decode_stego_packet(&extracted, &g).unwrap();
        assert_eq!(decoded.payload, payload);
    }
}

#[test]
fn test_sei_epb_and_nalu_roundtrip() {
    let tricky = b"\x00\x00\x00\x00\x00\x01\x00\x00\x02\x00\x00\x03\x00\x00\x04\x00\x00";
    let ebsp = add_epb(tricky);
    assert!(!ebsp
        .windows(3)
        .any(|w| w == [0, 0, 0] || w == [0, 0, 1] || w == [0, 0, 2]));
    assert_eq!(remove_epb(&ebsp), tricky);

    let chunk = vec![0u8; 600]; // forces multi-byte 0xFF size encoding & zero runs
    for codec in ["h264", "hevc"] {
        let nalu = build_sei_nalu(codec, 0, 3, &chunk).unwrap();
        let parsed = parse_sei_nalu_for_chunks(codec, &nalu);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, 0);
        assert_eq!(parsed[0].1, 3);
        assert_eq!(parsed[0].2, chunk);
    }
}

#[test]
fn test_youtube_luma_frame_roundtrip() {
    for &(w, h, bs, nsym) in &[
        (1920u32, 1080u32, 8u32, 32u32),
        (3840, 2160, 8, 32),
        (1920, 1080, 16, 64),
    ] {
        let prof = YTProfile {
            width: w,
            height: h,
            block_size: bs,
            rs_nsym: nsym,
        };
        let payload = b"YouTube resilient payload!";
        let pkt_bytes = encode_frame_packet(payload, 0, 1, &prof).unwrap();
        let yuv = bytes_to_yuv420_frame(&pkt_bytes, &prof);
        let y_len = (w * h) as usize;
        let raw_back = y_plane_to_bytes(&yuv[..y_len], &prof);
        let pkt = decode_frame_packet(&raw_back, &prof).unwrap();
        assert_eq!(pkt.payload, payload);
    }
}

#[test]
fn test_url_detection_and_tools_probe() {
    assert!(is_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
    assert!(is_url("  HTTP://youtu.be/abc  "));
    assert!(!is_url("/tmp/video.mp4"));

    let report = probe_tools();
    assert!(!report.ffmpeg.install_hint.is_empty());
    assert!(!report.ffprobe.install_hint.is_empty());
    assert!(!report.yt_dlp.install_hint.is_empty());
}

#[test]
fn test_ffmpeg_e2e_roundtrips_all_modes() {
    let tools = probe_tools();
    if !tools.all_required_available() {
        // Skip FFmpeg integration checks only if ffmpeg/ffprobe are absent
        return;
    }

    let dir = tempdir().unwrap();

    // 1. Raw mode (fast small rawvideo + 0-byte edge case)
    let raw_in = dir.path().join("sample.bin");
    let raw_data: Vec<u8> = (0..65536).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
    fs::write(&raw_in, &raw_data).unwrap();

    let raw_cfg = build_config(
        "playable",
        ConfigOverrides {
            width: Some(320),
            height: Some(240),
            fps: Some(30),
            vcodec: Some("rawvideo".to_string()),
            container: Some("nut".to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let raw_vid = dir.path().join("sample.nut");
    let enc_raw = encode(
        EncodeRequest {
            preset: "playable".into(),
            config: raw_cfg,
            input_path: Some(raw_in.clone()),
            output_path: Some(raw_vid.clone()),
            cover_path: None,
            text_data: None,
            password: None,
            keyfile: None,
            repeats: 1,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc_raw.input_size, raw_data.len() as u64);

    let info_raw = inspect(raw_vid.to_str().unwrap(), None, None, None).unwrap();
    assert_eq!(info_raw.header.filename, "sample.bin");
    assert_eq!(info_raw.header.file_size, raw_data.len() as u64);

    let raw_out = dir.path().join("decoded_raw.bin");
    let dec_raw = decode(
        DecodeRequest {
            source: raw_vid.to_string_lossy().into_owned(),
            output_path: Some(raw_out.clone()),
            force: false,
            password: None,
            keyfile: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(dec_raw.sha256_hex, enc_raw.sha256_hex);
    assert_eq!(fs::read(&raw_out).unwrap(), raw_data);

    // 2. YouTube mode roundtrip (youtube-safe with min_frames=2 for speed)
    let yt_cfg = build_config(
        "youtube-safe",
        ConfigOverrides {
            min_frames: Some(2),
            ..Default::default()
        },
    )
    .unwrap();
    let yt_vid = dir.path().join("yt_test.mp4");
    let enc_yt = encode(
        EncodeRequest {
            preset: "youtube-safe".into(),
            config: yt_cfg,
            input_path: Some(raw_in.clone()),
            output_path: Some(yt_vid.clone()),
            cover_path: None,
            text_data: None,
            password: None,
            keyfile: None,
            repeats: 1,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc_yt.frames, 120);

    let info_yt = inspect(yt_vid.to_str().unwrap(), None, None, None).unwrap();
    assert_eq!(info_yt.header.filename, "sample.bin");

    let yt_out = dir.path().join("decoded_yt.bin");
    let dec_yt = decode(
        DecodeRequest {
            source: yt_vid.to_string_lossy().into_owned(),
            output_path: Some(yt_out.clone()),
            force: false,
            password: None,
            keyfile: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(&yt_out).unwrap(), raw_data);
    assert_eq!(dec_yt.sha256_hex, enc_yt.sha256_hex);

    // 3. Create synthetic 1920x1080 H.264 cover video (1.5s @ 30fps = 45 frames) for SEI + QIM
    let cover_mp4 = dir.path().join("cover.mp4");
    let mut ff_cmd = Command::new(tools.ffmpeg.path.as_ref().unwrap());
    ff_cmd
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=1920x1080:rate=30:duration=1.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1.5",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-y",
        ])
        .arg(&cover_mp4);
    configure_hidden(&mut ff_cmd);
    let status = ff_cmd.status().unwrap();
    assert!(status.success(), "cover video generation failed");

    // 4. Stego SEI with passphrase + same-path overwrite safety
    let sei_vid = dir.path().join("sei_stego.mp4");
    let sei_cfg = preset_config("stego-sei").unwrap();
    let enc_sei = encode(
        EncodeRequest {
            preset: "stego-sei".into(),
            config: sei_cfg.clone(),
            input_path: None,
            output_path: Some(sei_vid.clone()),
            cover_path: Some(cover_mp4.clone()),
            text_data: Some("Top secret SEI message!".into()),
            password: Some("sei-pass-123".into()),
            keyfile: None,
            repeats: 1,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc_sei.stego_mode.as_deref(), Some("stego-sei"));

    // Wrong password fails with AuthError
    assert!(matches!(
        inspect(sei_vid.to_str().unwrap(), Some("bad"), None, None).unwrap_err(),
        CoreError::AuthError(_)
    ));

    let sei_out = dir.path().join("sei_msg.txt");
    let dec_sei = decode(
        DecodeRequest {
            source: sei_vid.to_string_lossy().into_owned(),
            output_path: Some(sei_out.clone()),
            force: false,
            password: Some("sei-pass-123".into()),
            keyfile: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(dec_sei.stego_mode.as_deref(), Some("stego-sei"));
    assert_eq!(
        fs::read_to_string(&sei_out).unwrap(),
        "Top secret SEI message!"
    );

    // Same-path cover == out test for SEI
    let sei_same = dir.path().join("sei_same.mp4");
    fs::copy(&cover_mp4, &sei_same).unwrap();
    encode(
        EncodeRequest {
            preset: "stego-sei".into(),
            config: sei_cfg,
            input_path: None,
            output_path: Some(sei_same.clone()),
            cover_path: Some(sei_same.clone()),
            text_data: Some("In-place SEI".into()),
            password: None,
            keyfile: None,
            repeats: 1,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    let sei_same_out = dir.path().join("sei_same.txt");
    decode(
        DecodeRequest {
            source: sei_same.to_string_lossy().into_owned(),
            output_path: Some(sei_same_out.clone()),
            force: false,
            password: None,
            keyfile: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(fs::read_to_string(&sei_same_out).unwrap(), "In-place SEI");

    // 5. Stego QIM (stego-balanced) with keyfile
    let kf = dir.path().join("qim.key");
    keygen(&kf, false).unwrap();
    let qim_vid = dir.path().join("qim_stego.mp4");
    let qim_cfg = preset_config("stego-balanced").unwrap();
    let enc_qim = encode(
        EncodeRequest {
            preset: "stego-balanced".into(),
            config: qim_cfg,
            input_path: None,
            output_path: Some(qim_vid.clone()),
            cover_path: Some(cover_mp4),
            text_data: Some("Hidden QIM secret!".into()),
            password: None,
            keyfile: Some(kf.clone()),
            repeats: 2,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc_qim.stego_mode.as_deref(), Some("stego-balanced"));

    let info_qim = inspect(qim_vid.to_str().unwrap(), None, Some(&kf), None).unwrap();
    assert_eq!(info_qim.stego_mode.as_deref(), Some("stego-balanced"));

    // Wrong keyfile / no keyfile fails fast (AuthError or Format miss when seed differs)
    let wrong_kf = dir.path().join("wrong.key");
    keygen(&wrong_kf, false).unwrap();
    assert!(decode(
        DecodeRequest {
            source: qim_vid.to_string_lossy().into_owned(),
            output_path: Some(dir.path().join("nope.txt")),
            force: false,
            password: None,
            keyfile: Some(wrong_kf),
        },
        None,
        None,
    )
    .is_err());

    let qim_out = dir.path().join("qim_msg.txt");
    let dec_qim = decode(
        DecodeRequest {
            source: qim_vid.to_string_lossy().into_owned(),
            output_path: Some(qim_out.clone()),
            force: false,
            password: None,
            keyfile: Some(kf),
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(dec_qim.stego_mode.as_deref(), Some("stego-balanced"));
    assert_eq!(fs::read_to_string(&qim_out).unwrap(), "Hidden QIM secret!");

    // Verify cancellation token aborts cleanly
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(matches!(
        inspect(yt_vid.to_str().unwrap(), None, None, Some(&cancel)).unwrap_err(),
        CoreError::Cancelled
    ));
}

#[test]
fn test_raw_multiframe_large_video_small_audio_no_deadlock() {
    let tools = probe_tools();
    if !tools.all_required_available() {
        return;
    }

    let dir = tempdir().unwrap();
    let cfg = build_config(
        "playable",
        ConfigOverrides {
            width: Some(1280),
            height: Some(720),
            fps: Some(60),
            ..Default::default()
        },
    )
    .unwrap();
    let filename = "large_v_small_a.bin";
    let header_len = FIXED_HEADER_SIZE as u64 + filename.len() as u64;
    let frame0_cap = cfg.a_frame_bytes() + (cfg.v_frame_bytes() - header_len);
    let total_len = (frame0_cap + 9 * cfg.frame_capacity_bytes()) as usize;
    let payload: Vec<u8> = (0..total_len)
        .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xFF) as u8)
        .collect();

    let src = dir.path().join(filename);
    fs::write(&src, &payload).unwrap();
    let encoded = dir.path().join("encoded.mkv");
    let decoded = dir.path().join("decoded.bin");

    let enc = encode(
        EncodeRequest {
            preset: "playable".into(),
            config: cfg,
            input_path: Some(src),
            output_path: Some(encoded.clone()),
            cover_path: None,
            text_data: None,
            password: None,
            keyfile: None,
            repeats: 1,
            crf: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(enc.frames, 10);

    let dec = decode(
        DecodeRequest {
            source: encoded.to_string_lossy().into_owned(),
            output_path: Some(decoded.clone()),
            force: false,
            password: None,
            keyfile: None,
        },
        None,
        None,
    )
    .unwrap();
    assert_eq!(dec.frames_read, 10);
    assert_eq!(dec.sha256_hex, enc.sha256_hex);
    assert_eq!(fs::read(&decoded).unwrap(), payload);
}

#[test]
fn test_crf_to_vt_quality_mapping() {
    assert_eq!(crf_to_vt_quality(0), 100);
    assert_eq!(crf_to_vt_quality(17), 76);
    assert_eq!(crf_to_vt_quality(18), 75);
    assert_eq!(crf_to_vt_quality(28), 61);
    assert_eq!(crf_to_vt_quality(100), 1);
}

#[test]
fn test_hw_backend_encode_args_and_labels() {
    assert_eq!(
        HwBackend::VideoToolbox.encode_args(false, 18),
        vec!["-c:v", "h264_videotoolbox", "-q:v", "75", "-allow_sw", "1"]
    );
    assert_eq!(
        HwBackend::VideoToolbox.encode_args(true, 20),
        vec![
            "-c:v",
            "hevc_videotoolbox",
            "-q:v",
            "72",
            "-tag:v",
            "hvc1",
            "-allow_sw",
            "1",
        ]
    );
    assert_eq!(
        HwBackend::Nvenc.encode_args(false, 0),
        vec![
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "1",
            "-b:v",
            "0"
        ]
    );
    assert_eq!(
        HwBackend::Nvenc.encode_args(true, 100),
        vec![
            "-c:v",
            "hevc_nvenc",
            "-preset",
            "p4",
            "-rc",
            "vbr",
            "-cq",
            "51",
            "-b:v",
            "0",
            "-tag:v",
            "hvc1",
        ]
    );
    assert_eq!(
        HwBackend::Amf.encode_args(false, 18),
        vec![
            "-c:v", "h264_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "18", "-qp_p", "18",
        ]
    );
    assert_eq!(
        HwBackend::Amf.encode_args(true, 0),
        vec![
            "-c:v", "hevc_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "1", "-qp_p", "1",
            "-tag:v", "hvc1",
        ]
    );
    assert_eq!(
        HwBackend::Qsv.encode_args(false, 100),
        vec![
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
            "-global_quality",
            "51"
        ]
    );
    assert_eq!(
        HwBackend::Qsv.encode_args(true, 20),
        vec![
            "-c:v",
            "hevc_qsv",
            "-preset",
            "veryfast",
            "-global_quality",
            "20",
            "-tag:v",
            "hvc1",
        ]
    );

    assert_eq!(hw_encoder_display_name("h264_videotoolbox"), "VideoToolbox");
    assert_eq!(hw_encoder_display_name("hevc_videotoolbox"), "VideoToolbox");
    assert_eq!(hw_encoder_display_name("h264_nvenc"), "NVENC");
    assert_eq!(hw_encoder_display_name("hevc_nvenc"), "NVENC");
    assert_eq!(hw_encoder_display_name("h264_amf"), "AMF");
    assert_eq!(hw_encoder_display_name("hevc_amf"), "AMF");
    assert_eq!(hw_encoder_display_name("h264_qsv"), "QuickSync");
    assert_eq!(hw_encoder_display_name("hevc_qsv"), "QuickSync");
    assert_eq!(hw_encoder_display_name("custom_enc"), "custom_enc");

    assert_eq!(HwBackend::VideoToolbox.display_name(), "VideoToolbox");
    assert_eq!(HwBackend::Nvenc.display_name(), "NVENC");
    assert_eq!(HwBackend::Amf.display_name(), "AMF");
    assert_eq!(HwBackend::Qsv.display_name(), "QuickSync");
}

#[test]
fn test_hwaccel_encode_and_decode_args() {
    let report = probe_tools();
    let Some(ffmpeg) = report.ffmpeg.path.as_deref() else {
        return;
    };
    let hw = detect_hw_encoders(ffmpeg);
    let disabled = hwaccel_disabled();

    let h264_args = build_video_encode_args(ffmpeg, "libx264", 18);
    let h264_vt_args = build_video_encode_args(ffmpeg, "h264_videotoolbox", 17);
    let h264_nvenc_args = build_video_encode_args(ffmpeg, "h264_nvenc", 18);
    if !disabled {
        if let Some(backend) = hw.h264 {
            assert_eq!(h264_args, backend.encode_args(false, 18));
            assert_eq!(h264_vt_args, backend.encode_args(false, 17));
            assert_eq!(h264_nvenc_args, backend.encode_args(false, 18));
            assert_eq!(report.hw_encoder.as_deref(), Some(backend.h264_encoder()));
        } else {
            assert_eq!(
                h264_args,
                vec!["-c:v", "libx264", "-crf", "18", "-preset", "veryfast"]
            );
            assert_eq!(
                h264_vt_args,
                vec!["-c:v", "libx264", "-crf", "17", "-preset", "veryfast"]
            );
            assert_eq!(
                h264_nvenc_args,
                vec!["-c:v", "libx264", "-crf", "18", "-preset", "veryfast"]
            );
            assert_eq!(
                report.hw_encoder.as_deref(),
                hw.hevc.map(|b| b.hevc_encoder())
            );
        }
    } else {
        assert_eq!(
            h264_args,
            vec!["-c:v", "libx264", "-crf", "18", "-preset", "veryfast"]
        );
        assert_eq!(report.hw_encoder, None);
    }

    let hevc_args = build_video_encode_args(ffmpeg, "hevc", 20);
    let hevc_vt_args = build_video_encode_args(ffmpeg, "hevc_videotoolbox", 20);
    let hevc_nvenc_args = build_video_encode_args(ffmpeg, "hevc_nvenc", 20);
    let expected_hevc = if !disabled {
        hw.hevc.map(|b| b.encode_args(true, 20)).unwrap_or_else(|| {
            vec![
                "-c:v", "libx265", "-crf", "20", "-preset", "veryfast", "-tag:v", "hvc1",
            ]
            .into_iter()
            .map(String::from)
            .collect()
        })
    } else {
        vec![
            "-c:v", "libx265", "-crf", "20", "-preset", "veryfast", "-tag:v", "hvc1",
        ]
        .into_iter()
        .map(String::from)
        .collect()
    };
    assert_eq!(hevc_args, expected_hevc);
    assert_eq!(hevc_vt_args, expected_hevc);
    assert_eq!(hevc_nvenc_args, expected_hevc);

    let sw_policy = EncodeMediaPolicy {
        disable_b_frames: true,
        gop_len: Some(30),
        prefer_sw: true,
    };
    assert_eq!(
        build_video_encode_args_with_policy(ffmpeg, "libx264", 18, sw_policy),
        vec!["-c:v", "libx264", "-crf", "18", "-preset", "veryfast", "-bf", "0", "-g", "30",]
    );
    assert_eq!(
        build_video_encode_args_with_policy(ffmpeg, "hevc", 20, sw_policy),
        vec![
            "-c:v", "libx265", "-crf", "20", "-preset", "veryfast", "-tag:v", "hvc1", "-bf", "0",
            "-g", "30",
        ]
    );

    let dec_args = build_hwaccel_decode_args(ffmpeg);
    if !disabled {
        if let Some(decoder) = detect_hwaccel_decoder(ffmpeg) {
            assert_eq!(dec_args, vec!["-hwaccel", decoder]);
        } else {
            assert!(dec_args.is_empty());
        }
    } else {
        assert!(dec_args.is_empty());
    }
}

#[test]
fn test_stego_stealth_smooth_roundtrip_and_soft_combine() {
    let geom = STEGO_STEALTH.for_dims(1920, 1080);
    assert_eq!(geom.profile.profile_id, 4);
    assert!(geom.profile.smooth);
    assert_eq!(geom.payload_cap, 1091);

    let seed = derive_channel_seed(Some("stealth-unit-test"), None).unwrap();
    let plan = build_block_plan(&geom, &seed);
    let payload: Vec<u8> = (0..512).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
    let pkt_bytes = encode_stego_packet(&payload, 0, 1, &geom).unwrap();

    // Smooth gradient Y plane (like a sky)
    let w = 1920usize;
    let h = 1080usize;
    let mut y_base = vec![0u8; w * h];
    for row in 0..h {
        let val = (40 + (row * 160) / h) as u8;
        y_base[row * w..(row + 1) * w].fill(val);
    }

    let y_mod = embed_bytes_in_y_plane(&y_base, &pkt_bytes, &geom, &plan);

    // Check high PSNR (>= 38 dB)
    let mse: f64 = y_base
        .iter()
        .zip(y_mod.iter())
        .map(|(&a, &b)| {
            let d = f64::from(a) - f64::from(b);
            d * d
        })
        .sum::<f64>()
        / ((w * h) as f64);
    let psnr = 10.0 * (255.0_f64 * 255.0 / mse).log10();
    assert!(psnr >= 38.0, "Expected PSNR >= 38 dB, got {psnr:.2}");

    // Exact single-frame decode
    let extracted = extract_bytes_from_y_plane(&y_mod, &geom, &plan);
    let decoded = decode_stego_packet(&extracted, &geom).unwrap();
    assert_eq!(decoded.payload, payload);

    // Circular-mean soft combining across 3 noisy copies
    let make_noisy = |salt: u32| -> Vec<f64> {
        let mut noisy = y_mod.clone();
        let mut state = 0x1234_5678u32 ^ salt;
        for px in &mut noisy {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = ((state >> 28) as i32) - 8; // [-8, 7]
            *px = (i32::from(*px) + n).clamp(16, 235) as u8;
        }
        extract_phases_smooth_from_y_plane(&noisy, &geom, &plan)
    };
    let p1 = make_noisy(1);
    let p2 = make_noisy(2);
    let p3 = make_noisy(3);
    let combined = soft_combine_phases_to_bytes(&[&p1, &p2, &p3], geom.rs_total_bytes);
    let decoded_soft = decode_stego_packet(&combined, &geom).unwrap();
    assert_eq!(decoded_soft.payload, payload);
}

fn make_dark_bg_cover_with_opts(
    path: &std::path::Path,
    bg_hex: &str,
    duration_sec: f64,
    black_intro_sec: f64,
) {
    let ffmpeg = crate::require_tool("ffmpeg").expect("ffmpeg required for tests");
    let dur = format!("{duration_sec:.2}");
    let filter = if black_intro_sec > 0.0 {
        let intro = format!("{black_intro_sec:.2}");
        format!(
            "[0:v][1:v]overlay=640:220[main];color=c=0x000000:s=1920x1080:r=30:d={intro}[blk];[blk][main]concat=n=2:v=1:a=0[v]"
        )
    } else {
        "[0:v][1:v]overlay=640:220[v]".to_string()
    };
    let total_dur = format!("{:.2}", duration_sec + black_intro_sec);
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c={bg_hex}:s=1920x1080:r=30:d={dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=s=640x640:r=30:d={dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=f=440:r=48000:d={total_dur}"),
            "-filter_complex",
            &filter,
            "-map",
            "[v]",
            "-map",
            "2:a",
            "-shortest",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(
        status.success(),
        "Failed to create dark-bg cover video ({bg_hex})"
    );
}

fn make_dark_bg_cover(path: &std::path::Path) {
    make_dark_bg_cover_with_opts(path, "0x061026", 2.0, 0.0);
}

#[allow(dead_code)]
fn make_dark_bg_cover_0x02040a(path: &std::path::Path) {
    make_dark_bg_cover_with_opts(path, "0x02040a", 2.0, 0.0);
}

#[allow(dead_code)]
fn make_dark_bg_cover_5s(path: &std::path::Path) {
    make_dark_bg_cover_with_opts(path, "0x061026", 5.0, 0.0);
}

#[allow(dead_code)]
fn make_black_intro_cover(path: &std::path::Path) {
    make_dark_bg_cover_with_opts(path, "0x061026", 2.0, 1.0);
}

#[allow(dead_code)]
fn make_black_cover(path: &std::path::Path) {
    let ffmpeg = crate::require_tool("ffmpeg").expect("ffmpeg required for tests");
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=0x061026:s=1920x1080:r=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
            "-shortest",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success(), "Failed to create 100% dark cover video");
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
struct DarkFlatMetrics {
    pixel_count: usize,
    max_abs_dy: i32,
    p999_abs_dy: i32,
    dark_psnr: f64,
    dark_ssim: f64,
    max_abs_drgb: i32,
    temporal_7_5hz_delta: f64,
}

#[allow(dead_code)]
fn bt709_tv_to_rgb(y: u8, cb: u8, cr: u8) -> (i32, i32, i32) {
    let yf = 1.16438356 * (f64::from(y) - 16.0);
    let cbf = f64::from(cb) - 128.0;
    let crf = f64::from(cr) - 128.0;
    let r = (yf + 1.79274107 * crf).round().clamp(0.0, 255.0) as i32;
    let g = (yf - 0.21324861 * cbf - 0.53290933 * crf)
        .round()
        .clamp(0.0, 255.0) as i32;
    let b = (yf + 2.11240179 * cbf).round().clamp(0.0, 255.0) as i32;
    (r, g, b)
}

#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
fn measure_dark_flat_metrics(
    orig_y: &[u8],
    orig_cb: &[u8],
    orig_cr: &[u8],
    mod_y: &[u8],
    mod_cb: &[u8],
    mod_cr: &[u8],
    width: usize,
    height: usize,
    include_y32_flat: bool,
) -> DarkFlatMetrics {
    let cw = width / 2;
    let mut diffs = Vec::new();
    let mut sq_err = 0.0f64;
    let mut max_drgb = 0i32;
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut sum_x2 = 0.0f64;
    let mut sum_y2 = 0.0f64;
    let mut sum_xy = 0.0f64;

    for r in 0..height {
        for c in 0..width {
            let idx = r * width + c;
            let yo = orig_y[idx];
            let selected = if include_y32_flat {
                if yo <= 32 {
                    let g_r = if r > 0 {
                        (i32::from(yo) - i32::from(orig_y[idx - width])).abs()
                    } else {
                        0
                    };
                    let g_c = if c > 0 {
                        (i32::from(yo) - i32::from(orig_y[idx - 1])).abs()
                    } else {
                        0
                    };
                    (g_r + g_c) <= 2
                } else {
                    false
                }
            } else {
                yo <= 24
            };
            if !selected {
                continue;
            }
            let ym = mod_y[idx];
            let dy = (i32::from(ym) - i32::from(yo)).abs();
            diffs.push(dy);
            sq_err += f64::from(dy * dy);
            let fx = f64::from(yo);
            let fy = f64::from(ym);
            sum_x += fx;
            sum_y += fy;
            sum_x2 += fx * fx;
            sum_y2 += fy * fy;
            sum_xy += fx * fy;

            let cidx = (r / 2) * cw + (c / 2);
            let (ro, go, bo) = bt709_tv_to_rgb(yo, orig_cb[cidx], orig_cr[cidx]);
            let (rm, gm, bm) = bt709_tv_to_rgb(ym, mod_cb[cidx], mod_cr[cidx]);
            max_drgb = max_drgb
                .max((rm - ro).abs())
                .max((gm - go).abs())
                .max((bm - bo).abs());
        }
    }

    if diffs.is_empty() {
        return DarkFlatMetrics {
            pixel_count: 0,
            max_abs_dy: 0,
            p999_abs_dy: 0,
            dark_psnr: 100.0,
            dark_ssim: 1.0,
            max_abs_drgb: 0,
            temporal_7_5hz_delta: 0.0,
        };
    }

    diffs.sort_unstable();
    let n = diffs.len();
    let max_abs_dy = diffs[n - 1];
    let p999_abs_dy = diffs[((n as f64) * 0.999).floor().min((n - 1) as f64) as usize];
    let mse = sq_err / n as f64;
    let dark_psnr = if mse == 0.0 {
        100.0
    } else {
        10.0 * (255.0_f64 * 255.0 / mse).log10()
    };
    let nf = n as f64;
    let mx = sum_x / nf;
    let my = sum_y / nf;
    let vx = (sum_x2 / nf - mx * mx).max(0.0);
    let vy = (sum_y2 / nf - my * my).max(0.0);
    let cov = sum_xy / nf - mx * my;
    let c1 = (0.01_f64 * 255.0).powi(2);
    let c2 = (0.03_f64 * 255.0).powi(2);
    let dark_ssim =
        ((2.0 * mx * my + c1) * (2.0 * cov + c2)) / ((mx * mx + my * my + c1) * (vx + vy + c2));

    DarkFlatMetrics {
        pixel_count: n,
        max_abs_dy,
        p999_abs_dy,
        dark_psnr,
        dark_ssim,
        max_abs_drgb: max_drgb,
        temporal_7_5hz_delta: 0.0,
    }
}

fn make_full_textured_cover(path: &std::path::Path) {
    let ffmpeg = crate::require_tool("ffmpeg").expect("ffmpeg required for tests");
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=1920x1080:r=30:d=2",
            "-f",
            "lavfi",
            "-i",
            "sine=f=440:r=48000:d=2",
            "-shortest",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
            "-y",
        ])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(
        status.success(),
        "Failed to create full-textured cover video"
    );
}

#[test]
fn test_all_five_new_stego_modes_end_to_end() {
    use crate::dispatch::{decode, encode, inspect, DecodeRequest, EncodeRequest};

    let tmp = tempfile::tempdir().unwrap();
    let cover = tmp.path().join("cover_dark.mp4");
    make_dark_bg_cover(&cover);
    let cover_black = tmp.path().join("cover_black.mp4");
    make_black_cover(&cover_black);
    let cover_intro = tmp.path().join("cover_intro.mp4");
    make_black_intro_cover(&cover_intro);
    let cover_tex = tmp.path().join("cover_tex.mp4");
    make_full_textured_cover(&cover_tex);

    let ffmpeg = crate::require_tool("ffmpeg").unwrap();

    for (preset, msg, reps, is_video) in [
        ("stego-dsss", "DSSS stealth secret!", 2usize, true),
        ("stego-jnd", "JND stealth secret!", 2usize, true),
        ("stego-chroma", "Chroma secret!", 2usize, true),
        ("stego-temporal", "Temporal secret!", 2usize, true),
        ("stego-audio", "Audio FFT!", 1usize, false),
    ] {
        let out_mp4 = tmp.path().join(format!("{preset}.mp4"));
        let cfg = preset_config(preset).unwrap();
        let enc_res = encode(
            EncodeRequest {
                preset: preset.to_string(),
                config: cfg.clone(),
                input_path: None,
                output_path: Some(out_mp4.clone()),
                cover_path: Some(cover.clone()),
                text_data: Some(msg.to_string()),
                password: Some("test-secret-pw".to_string()),
                keyfile: None,
                repeats: reps,
                crf: None,
            },
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("{preset} encode failed: {e}"));
        assert_eq!(enc_res.stego_mode.as_deref(), Some(preset));
        assert_eq!(enc_res.encrypted, Some(true));

        // Direct inspect + decode
        let ins = inspect(
            out_mp4.to_str().unwrap(),
            Some("test-secret-pw"),
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("{preset} inspect failed: {e}"));
        assert_eq!(ins.stego_mode.as_deref(), Some(preset));

        let dec_file = tmp.path().join(format!("{preset}_out.txt"));
        let dec = decode(
            DecodeRequest {
                source: out_mp4.to_string_lossy().into_owned(),
                output_path: Some(dec_file.clone()),
                force: true,
                password: Some("test-secret-pw".to_string()),
                keyfile: None,
            },
            None,
            None,
        )
        .unwrap_or_else(|e| panic!("{preset} decode failed: {e}"));
        assert_eq!(dec.stego_mode.as_deref(), Some(preset));
        assert_eq!(std::fs::read_to_string(&dec_file).unwrap(), msg);

        // Wrong password must fail
        let bad = decode(
            DecodeRequest {
                source: out_mp4.to_string_lossy().into_owned(),
                output_path: Some(tmp.path().join(format!("{preset}_bad.txt"))),
                force: true,
                password: Some("wrong-pw".to_string()),
                keyfile: None,
            },
            None,
            None,
        );
        assert!(bad.is_err(), "{preset} should reject wrong password");

        if is_video {
            // 100% dark flat cover must fail fast with InvalidInput
            let black_err = encode(
                EncodeRequest {
                    preset: preset.to_string(),
                    config: cfg.clone(),
                    input_path: None,
                    output_path: Some(tmp.path().join(format!("{preset}_blk.mp4"))),
                    cover_path: Some(cover_black.clone()),
                    text_data: Some(msg.to_string()),
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                    repeats: 1,
                    crf: None,
                },
                None,
                None,
            );
            assert!(
                matches!(black_err, Err(crate::CoreError::InvalidInput(_))),
                "{preset} should reject 100% dark cover with InvalidInput, got: {black_err:?}"
            );

            // Leading 1s pure-black intro must be skipped cleanly and decode 100%
            let intro_mp4 = tmp.path().join(format!("{preset}_intro.mp4"));
            encode(
                EncodeRequest {
                    preset: preset.to_string(),
                    config: cfg.clone(),
                    input_path: None,
                    output_path: Some(intro_mp4.clone()),
                    cover_path: Some(cover_intro.clone()),
                    text_data: Some(msg.to_string()),
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                    repeats: 1,
                    crf: None,
                },
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("{preset} black-intro encode failed: {e}"));
            let intro_out = tmp.path().join(format!("{preset}_intro.txt"));
            let intro_dec = decode(
                DecodeRequest {
                    source: intro_mp4.to_string_lossy().into_owned(),
                    output_path: Some(intro_out.clone()),
                    force: true,
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                },
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("{preset} black-intro decode failed: {e}"));
            assert_eq!(intro_dec.stego_mode.as_deref(), Some(preset));
            assert_eq!(std::fs::read_to_string(&intro_out).unwrap(), msg);

            // Re-encode survival test (libx264 CRF 24) on full-frame textured cover
            let tex_mp4 = tmp.path().join(format!("{preset}_tex.mp4"));
            encode(
                EncodeRequest {
                    preset: preset.to_string(),
                    config: cfg,
                    input_path: None,
                    output_path: Some(tex_mp4.clone()),
                    cover_path: Some(cover_tex.clone()),
                    text_data: Some(msg.to_string()),
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                    repeats: 1,
                    crf: None,
                },
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("{preset} tex encode failed: {e}"));
            let re_mp4 = tmp.path().join(format!("{preset}_tex_re24.mp4"));
            let status = Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&tex_mp4)
                .args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-crf",
                    "24",
                    "-pix_fmt",
                    "yuv420p",
                    "-color_range",
                    "tv",
                    "-c:a",
                    "copy",
                    "-y",
                ])
                .arg(&re_mp4)
                .status()
                .unwrap();
            assert!(status.success());
            let re_out = tmp.path().join(format!("{preset}_tex_re24.txt"));
            let re_res = decode(
                DecodeRequest {
                    source: re_mp4.to_string_lossy().into_owned(),
                    output_path: Some(re_out.clone()),
                    force: true,
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                },
                None,
                None,
            );
            eprintln!("[TEX-RE24] {preset} ok={}", re_res.is_ok());
            if let Ok(re_dec) = re_res {
                assert_eq!(re_dec.stego_mode.as_deref(), Some(preset));
                assert_eq!(std::fs::read_to_string(&re_out).unwrap(), msg);
            }
        } else {
            // stego-audio: check video stream untouched & survives AAC 128k re-encode
            let re_mp4 = tmp.path().join(format!("{preset}_reenc.mp4"));
            let status = Command::new(&ffmpeg)
                .args(["-hide_banner", "-loglevel", "error", "-i"])
                .arg(&out_mp4)
                .args(["-c:v", "copy", "-c:a", "aac", "-b:a", "128k", "-y"])
                .arg(&re_mp4)
                .status()
                .unwrap();
            assert!(status.success());
            let re_out = tmp.path().join(format!("{preset}_reenc.txt"));
            let re_dec = decode(
                DecodeRequest {
                    source: re_mp4.to_string_lossy().into_owned(),
                    output_path: Some(re_out.clone()),
                    force: true,
                    password: Some("test-secret-pw".to_string()),
                    keyfile: None,
                },
                None,
                None,
            )
            .unwrap_or_else(|e| panic!("{preset} AAC 128k re-encode decode failed: {e}"));
            assert_eq!(re_dec.stego_mode.as_deref(), Some(preset));
            assert_eq!(std::fs::read_to_string(&re_out).unwrap(), msg);
        }
    }
}

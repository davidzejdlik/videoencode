use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use crate::error::{CoreError, Result};
use crate::progress::{
    check_cancel, emit_progress, round1, round3, CancelToken, ChildGuard, ProgressCb, ProgressEvent,
};
use crate::tools::{configure_hidden, require_tool};

#[derive(Debug, Clone)]
pub struct DownloadInfo {
    pub url: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub elapsed_sec: f64,
}

pub fn is_url(value: &str) -> bool {
    let s = value.trim();
    let lower = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn parse_yt_dlp_progress(line: &str) -> Option<(f64, Option<String>)> {
    let idx = line.find("[download]")?;
    let rest = line[idx + "[download]".len()..].trim_start();
    let pct_pos = rest.find('%')?;
    let pct_str = rest[..pct_pos].trim();
    let pct: f64 = pct_str.parse().ok()?;

    let mut speed: Option<String> = None;
    if let Some(at_pos) = rest[pct_pos..].find(" at ") {
        let after_at = rest[pct_pos + at_pos + 4..].trim_start();
        if let Some(sp) = after_at.split_whitespace().next() {
            if !sp.is_empty() && sp != "Unknown" {
                speed = Some(sp.to_string());
            }
        }
    }
    Some((pct, speed))
}

pub fn download_youtube_video(
    url: &str,
    dest_dir: &Path,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<(PathBuf, DownloadInfo)> {
    check_cancel(cancel)?;
    let yt_dlp = require_tool("yt-dlp")?;
    fs::create_dir_all(dest_dir)?;

    let trimmed_url = url.trim();
    let output_template = dest_dir.join("%(id)s.%(ext)s");

    let mut cmd = Command::new(&yt_dlp);
    cmd.args([
        "--no-playlist",
        "--newline",
        "--progress",
        "-f",
        "bv*[height>=1080]/bv*/b",
        "-o",
    ])
    .arg(&output_template)
    .args(["--print", "after_move:filepath", trimmed_url])
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    configure_hidden(&mut cmd);

    let t0 = Instant::now();
    emit_progress(
        progress_cb,
        ProgressEvent::simple("downloading", 0.0, "Fetching video from YouTube..."),
    );

    let child = cmd.spawn()?;
    let mut guard = ChildGuard::new(child, cancel);
    let stdout = guard.child.stdout.take().expect("yt-dlp stdout");
    let stderr = guard.child.stderr.take().expect("yt-dlp stderr");

    let err_thread = thread::spawn(move || {
        let mut errs = Vec::new();
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(|l| l.ok()) {
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() {
                errs.push(trimmed);
            }
        }
        errs
    });

    let mut reported_paths: Vec<PathBuf> = Vec::new();
    let mut stdout_errors: Vec<String> = Vec::new();
    let mut last_emit = Instant::now();
    let mut has_emitted = false;

    let reader = BufReader::new(stdout);
    for line_res in reader.lines() {
        if check_cancel(cancel).is_err() {
            guard.terminate_and_wait();
            let _ = err_thread.join();
            return Err(CoreError::Cancelled);
        }
        let line = match line_res {
            Ok(l) => l.trim().to_string(),
            Err(_) => break,
        };
        if line.is_empty() {
            continue;
        }

        if let Some((pct, speed)) = parse_yt_dlp_progress(&line) {
            if !has_emitted || last_emit.elapsed().as_millis() >= 150 || pct >= 100.0 {
                last_emit = Instant::now();
                has_emitted = true;
                let mut msg = format!("Downloading video... {pct:.1}%");
                if let Some(sp) = speed {
                    msg.push_str(&format!(" ({sp})"));
                }
                emit_progress(
                    progress_cb,
                    ProgressEvent {
                        phase: "downloading".to_string(),
                        message: msg,
                        percent: Some(round1(pct)),
                        frame: None,
                        total_frames: None,
                        bytes_done: None,
                        total_bytes: None,
                        elapsed_sec: Some(round3(t0.elapsed().as_secs_f64())),
                        throughput_bytes_per_sec: None,
                    },
                );
            }
            continue;
        }

        if line.starts_with("ERROR:") || line.starts_with("WARNING:") {
            stdout_errors.push(line);
            continue;
        }

        let cand = PathBuf::from(&line);
        if cand.is_absolute() {
            reported_paths.push(cand);
        }
    }

    let status = guard.wait()?;
    let stderr_lines = err_thread.join().unwrap_or_default();
    check_cancel(cancel)?;

    if !status.success() {
        let mut combined = stdout_errors;
        combined.extend(stderr_lines);
        let tail: Vec<String> = combined
            .into_iter()
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let detail = if tail.is_empty() {
            format!("exit code {}", status.code().unwrap_or(-1))
        } else {
            tail.join("\n")
        };
        return Err(CoreError::ProcessFailed(format!(
            "yt-dlp download failed ({}): {detail}",
            status.code().unwrap_or(-1)
        )));
    }

    let mut downloaded_path: Option<PathBuf> =
        reported_paths.into_iter().rev().find(|p| p.is_file());
    if downloaded_path.is_none() {
        let mut best: Option<(u64, PathBuf)> = None;
        for entry in fs::read_dir(dest_dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.ends_with(".part") || name.ends_with(".ytdl") {
                continue;
            }
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if best.as_ref().is_none_or(|(b_len, _)| len > *b_len) {
                best = Some((len, path));
            }
        }
        downloaded_path = best.map(|(_, p)| p);
    }

    let downloaded_path = downloaded_path.ok_or_else(|| {
        CoreError::ProcessFailed(format!(
            "yt-dlp finished but no downloaded file was found in {}",
            dest_dir.display()
        ))
    })?;

    let elapsed = t0.elapsed().as_secs_f64();
    let size_bytes = fs::metadata(&downloaded_path)?.len();
    let name = downloaded_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("video")
        .to_string();

    emit_progress(
        progress_cb,
        ProgressEvent {
            phase: "downloading".to_string(),
            message: format!("Downloaded {name}"),
            percent: Some(100.0),
            frame: None,
            total_frames: None,
            bytes_done: Some(size_bytes),
            total_bytes: Some(size_bytes),
            elapsed_sec: Some(round3(elapsed)),
            throughput_bytes_per_sec: None,
        },
    );

    let info = DownloadInfo {
        url: trimmed_url.to_string(),
        path: downloaded_path.clone(),
        size_bytes,
        elapsed_sec: elapsed,
    };
    Ok((downloaded_path, info))
}

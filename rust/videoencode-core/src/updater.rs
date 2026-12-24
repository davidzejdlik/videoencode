use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::progress::{
    check_cancel, emit_progress, round1, CancelToken, ProgressCb, ProgressEvent,
};
#[cfg(target_os = "windows")]
use crate::tools::configure_hidden;

pub const GITHUB_REPO: &str = "davidzejdlik/videoencode";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub release_notes: String,
    pub asset_name: String,
    pub asset_download_url: String,
    pub asset_size: u64,
    pub checksums_download_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateInstallResult {
    pub version: String,
    pub verified_sha256: String,
    pub relaunch_initiated: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

pub fn platform_asset_name() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("videoencode-windows-x86_64.zip")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("videoencode-linux-x86_64.tar.gz")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("videoencode-macos-arm64.dmg")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )))]
    {
        None
    }
}

pub fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let trimmed = tag.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = stripped.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    let target = filename.trim();
    if target.is_empty() {
        return None;
    }
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let hash = parts.next()?.trim();
        let rest = parts.next()?.trim();
        let entry_name = rest.strip_prefix('*').unwrap_or(rest).trim();
        let basename = entry_name.rsplit(['/', '\\']).next().unwrap_or(entry_name);
        if (entry_name == target || basename == target)
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn verify_file_sha256(path: &Path, expected_hex: &str) -> Result<String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CoreError::Format(format!(
            "Invalid expected SHA-256 hex digest: {expected_hex}"
        )));
    }
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        return Err(CoreError::Format(format!(
            "SHA-256 verification failed for {}: expected {expected}, got {actual}",
            path.display()
        )));
    }
    Ok(actual)
}

fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(REQUEST_TIMEOUT)
        .timeout_read(REQUEST_TIMEOUT)
        .build()
}

fn user_agent() -> String {
    format!("videoencode/{CURRENT_VERSION}")
}

pub fn check_for_updates() -> Result<UpdateInfo> {
    let asset_name = platform_asset_name().ok_or_else(|| {
        CoreError::InvalidInput(
            "In-app updates are not available for this OS/architecture.".to_string(),
        )
    })?;

    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let resp = http_agent()
        .get(&url)
        .set("User-Agent", &user_agent())
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(404, _) => CoreError::Format(
                "No published GitHub release found yet. Publish a versioned release tag (e.g. v0.1.0) to enable updates.".to_string(),
            ),
            other => CoreError::Format(format!("Failed to check for updates: {other}")),
        })?;

    let body = resp
        .into_string()
        .map_err(|e| CoreError::Format(format!("Failed to read release response: {e}")))?;
    let release: GithubRelease = serde_json::from_str(&body)
        .map_err(|e| CoreError::Format(format!("Failed to parse GitHub release JSON: {e}")))?;

    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| {
            CoreError::Format(format!(
                "Release {} does not contain expected asset '{asset_name}'.",
                release.tag_name
            ))
        })?;

    let checksums_download_url = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUMS_ASSET_NAME)
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_default();

    let update_available = is_newer_version(CURRENT_VERSION, &release.tag_name);

    Ok(UpdateInfo {
        current_version: CURRENT_VERSION.to_string(),
        latest_version: release.tag_name,
        update_available,
        release_url: release.html_url,
        release_notes: release.body.unwrap_or_default(),
        asset_name: asset.name.clone(),
        asset_download_url: asset.browser_download_url.clone(),
        asset_size: asset.size,
        checksums_download_url,
    })
}

pub fn download_and_verify_update(
    info: &UpdateInfo,
    dest_dir: &Path,
    cancel: Option<&CancelToken>,
    progress: Option<&ProgressCb>,
) -> Result<(PathBuf, String)> {
    if info.checksums_download_url.trim().is_empty() {
        return Err(CoreError::Format(format!(
            "Release {} is missing '{CHECKSUMS_ASSET_NAME}'; refusing to install unverified update.",
            info.latest_version
        )));
    }
    if info.asset_download_url.trim().is_empty() || info.asset_name.trim().is_empty() {
        return Err(CoreError::Format(
            "Update metadata is missing the download URL or asset name.".to_string(),
        ));
    }

    fs::create_dir_all(dest_dir)?;
    check_cancel(cancel)?;

    emit_progress(
        progress,
        ProgressEvent::simple(
            "updating",
            0.0,
            format!("Fetching {CHECKSUMS_ASSET_NAME}..."),
        ),
    );

    let checksums_text = http_agent()
        .get(&info.checksums_download_url)
        .set("User-Agent", &user_agent())
        .call()
        .map_err(|e| CoreError::Format(format!("Failed to download {CHECKSUMS_ASSET_NAME}: {e}")))?
        .into_string()
        .map_err(|e| CoreError::Format(format!("Failed to read {CHECKSUMS_ASSET_NAME}: {e}")))?;

    let expected_sha256 = parse_sha256sums(&checksums_text, &info.asset_name).ok_or_else(|| {
        CoreError::Format(format!(
            "No valid SHA-256 checksum entry for '{}' found in {CHECKSUMS_ASSET_NAME}.",
            info.asset_name
        ))
    })?;

    check_cancel(cancel)?;

    let archive_path = dest_dir.join(&info.asset_name);
    let download_agent = ureq::AgentBuilder::new()
        .timeout_connect(REQUEST_TIMEOUT)
        .timeout_read(Duration::from_secs(120))
        .build();
    let resp = download_agent
        .get(&info.asset_download_url)
        .set("User-Agent", &user_agent())
        .call()
        .map_err(|e| CoreError::Format(format!("Failed to download {}: {e}", info.asset_name)))?;

    let total_bytes = resp
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(info.asset_size);

    let mut reader = resp.into_reader();
    let mut out = File::create(&archive_path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut bytes_done = 0u64;
    let t0 = Instant::now();
    let mut last_emit = Instant::now();

    loop {
        if let Err(e) = check_cancel(cancel) {
            drop(out);
            let _ = fs::remove_file(&archive_path);
            return Err(e);
        }
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&archive_path);
                return Err(CoreError::Io(e));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = out.write_all(&buf[..n]) {
            drop(out);
            let _ = fs::remove_file(&archive_path);
            return Err(CoreError::Io(e));
        }
        hasher.update(&buf[..n]);
        bytes_done += n as u64;

        if progress.is_some()
            && (last_emit.elapsed().as_millis() >= 150
                || (total_bytes > 0 && bytes_done >= total_bytes))
        {
            let elapsed = t0.elapsed().as_secs_f64().max(1e-6);
            let pct = if total_bytes > 0 {
                ((bytes_done as f64 * 95.0) / total_bytes as f64).min(95.0)
            } else {
                50.0
            };
            emit_progress(
                progress,
                ProgressEvent {
                    phase: "updating".to_string(),
                    message: format!("Downloading {}", info.latest_version),
                    percent: Some(round1(pct)),
                    frame: None,
                    total_frames: None,
                    bytes_done: Some(bytes_done),
                    total_bytes: (total_bytes > 0).then_some(total_bytes),
                    elapsed_sec: Some(elapsed),
                    throughput_bytes_per_sec: Some(bytes_done as f64 / elapsed),
                },
            );
            last_emit = Instant::now();
        }
    }
    out.flush()?;
    drop(out);

    emit_progress(
        progress,
        ProgressEvent::simple("updating", 97.0, "Verifying SHA-256 checksum..."),
    );

    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(&archive_path);
        return Err(CoreError::Format(format!(
            "SHA-256 verification failed for {}: expected {expected_sha256}, got {actual_sha256}",
            info.asset_name
        )));
    }

    Ok((archive_path, actual_sha256))
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn find_file_recursive(root: &Path, target_name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, target_name) {
                return Some(found);
            }
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == target_name)
            .unwrap_or(false)
        {
            return Some(path);
        }
    }
    None
}

pub fn install_update_and_relaunch(
    info: &UpdateInfo,
    cancel: Option<&CancelToken>,
    progress: Option<&ProgressCb>,
) -> Result<UpdateInstallResult> {
    let temp_dir = std::env::temp_dir().join(format!("videoencode-update-{}", std::process::id()));
    if temp_dir.exists() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    fs::create_dir_all(&temp_dir)?;

    let (archive_path, verified_sha256) =
        download_and_verify_update(info, &temp_dir, cancel, progress)?;

    #[cfg(target_os = "windows")]
    {
        emit_progress(
            progress,
            ProgressEvent::simple("updating", 99.0, "Extracting update..."),
        );
        let extract_dir = temp_dir.join("extracted");
        fs::create_dir_all(&extract_dir)?;

        let src_escaped = archive_path.to_string_lossy().replace('\'', "''");
        let dst_escaped = extract_dir.to_string_lossy().replace('\'', "''");
        let ps_script = format!(
            "Expand-Archive -LiteralPath '{src_escaped}' -DestinationPath '{dst_escaped}' -Force"
        );
        let mut ps_cmd = Command::new("powershell.exe");
        ps_cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps_script]);
        configure_hidden(&mut ps_cmd);
        let status = ps_cmd.status()?;
        if !status.success() {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(CoreError::ProcessFailed(
                "Failed to extract Windows update archive.".to_string(),
            ));
        }

        let current_exe = std::env::current_exe()?;
        let install_dir = current_exe.parent().ok_or_else(|| {
            CoreError::Format("Unable to determine executable parent directory.".to_string())
        })?;
        let new_gui =
            find_file_recursive(&extract_dir, "videoencode-gui.exe").ok_or_else(|| {
                let _ = fs::remove_dir_all(&temp_dir);
                CoreError::Format(
                    "Extracted update archive is missing 'videoencode-gui.exe'.".to_string(),
                )
            })?;
        let new_cli = find_file_recursive(&extract_dir, "videoencode.exe");
        let target_cli = install_dir.join("videoencode.exe");

        let pid = std::process::id();
        let script_path = temp_dir.join("apply_update.cmd");
        let mut script = format!(
            "@echo off\r\n\
             setlocal\r\n\
             :wait_loop\r\n\
             tasklist /FI \"PID eq {pid}\" 2>NUL | find \"{pid}\" >NUL\r\n\
             if not errorlevel 1 (\r\n\
               timeout /t 1 /nobreak >NUL\r\n\
               goto wait_loop\r\n\
             )\r\n\
             copy /Y \"{}\" \"{}\" >NUL\r\n",
            new_gui.display(),
            current_exe.display()
        );
        if let Some(cli_src) = new_cli {
            script.push_str(&format!(
                "if exist \"{}\" copy /Y \"{}\" \"{}\" >NUL\r\n",
                target_cli.display(),
                cli_src.display(),
                target_cli.display()
            ));
        }
        script.push_str(&format!(
            "start \"\" \"{}\"\r\n\
             rmdir /S /Q \"{}\"\r\n",
            current_exe.display(),
            temp_dir.display()
        ));
        fs::write(&script_path, script)?;

        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/C", &script_path.to_string_lossy()]);
        configure_hidden(&mut cmd);
        cmd.spawn()?;

        Ok(UpdateInstallResult {
            version: info.latest_version.clone(),
            verified_sha256: verified_sha256.clone(),
            relaunch_initiated: true,
            message: format!(
                "Verified SHA-256 ({verified_sha256}). Restarting to apply {}...",
                info.latest_version
            ),
        })
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;

        emit_progress(
            progress,
            ProgressEvent::simple("updating", 99.0, "Installing update..."),
        );
        let extract_dir = temp_dir.join("extracted");
        fs::create_dir_all(&extract_dir)?;

        let status = Command::new("tar")
            .args(["-xzf"])
            .arg(&archive_path)
            .args(["-C"])
            .arg(&extract_dir)
            .status()?;
        if !status.success() {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(CoreError::ProcessFailed(
                "Failed to extract Linux update archive.".to_string(),
            ));
        }

        let current_exe = std::env::current_exe()?;
        let install_dir = current_exe.parent().ok_or_else(|| {
            CoreError::Format("Unable to determine executable parent directory.".to_string())
        })?;
        let new_gui = find_file_recursive(&extract_dir, "videoencode-gui").ok_or_else(|| {
            let _ = fs::remove_dir_all(&temp_dir);
            CoreError::Format("Extracted update archive is missing 'videoencode-gui'.".to_string())
        })?;

        let replace_atomic = |src: &Path, dst: &Path| -> Result<()> {
            let staged = dst.with_extension("new");
            fs::copy(src, &staged)?;
            let mut perms = fs::metadata(&staged)?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&staged, perms)?;
            fs::rename(&staged, dst)?;
            Ok(())
        };

        if let Err(err) = replace_atomic(&new_gui, &current_exe) {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(err);
        }

        let target_cli = install_dir.join("videoencode");
        if target_cli.exists() {
            if let Some(new_cli) = find_file_recursive(&extract_dir, "videoencode") {
                replace_atomic(&new_cli, &target_cli)?;
            }
        }

        let _ = fs::remove_dir_all(&temp_dir);
        Command::new(&current_exe).spawn()?;

        Ok(UpdateInstallResult {
            version: info.latest_version.clone(),
            verified_sha256: verified_sha256.clone(),
            relaunch_initiated: true,
            message: format!(
                "Verified SHA-256 ({verified_sha256}). Restarting into {}...",
                info.latest_version
            ),
        })
    }

    #[cfg(target_os = "macos")]
    {
        emit_progress(
            progress,
            ProgressEvent::simple("updating", 100.0, "Opening verified DMG..."),
        );
        Command::new("open").arg(&archive_path).spawn()?;
        Ok(UpdateInstallResult {
            version: info.latest_version.clone(),
            verified_sha256: verified_sha256.clone(),
            relaunch_initiated: false,
            message: format!(
                "Verified SHA-256 ({verified_sha256}). Opened {} — drag VideoEncode.app to Applications to finish updating.",
                info.asset_name
            ),
        })
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = (archive_path, verified_sha256);
        let _ = fs::remove_dir_all(&temp_dir);
        Err(CoreError::InvalidInput(
            "In-app update installation is not supported on this platform.".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_parse_semver_and_compare() {
        assert_eq!(parse_semver("v0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_semver("V1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("2.10.4-rc1"), Some((2, 10, 4)));
        assert_eq!(parse_semver("0.2.0+build.12"), Some((0, 2, 0)));
        assert_eq!(parse_semver("0.1"), None);
        assert_eq!(parse_semver("0.1.2.3"), None);
        assert_eq!(parse_semver("not-a-version"), None);

        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("v0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.1.0", "invalid"));
    }

    #[test]
    fn test_parse_sha256sums_formats() {
        let hash_win = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hash_lin = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789";
        let hash_mac = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let content = format!(
            "# comment line\n\
             {hash_win}  videoencode-windows-x86_64.zip\n\
             {hash_lin} *videoencode-linux-x86_64.tar.gz\n\
             {hash_mac}  artifacts/videoencode-macos-arm64.dmg\n\
             notahash  broken.zip\n"
        );

        assert_eq!(
            parse_sha256sums(&content, "videoencode-windows-x86_64.zip").as_deref(),
            Some(hash_win)
        );
        assert_eq!(
            parse_sha256sums(&content, "videoencode-linux-x86_64.tar.gz").as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789")
        );
        assert_eq!(
            parse_sha256sums(&content, "videoencode-macos-arm64.dmg").as_deref(),
            Some(hash_mac)
        );
        assert_eq!(parse_sha256sums(&content, "broken.zip"), None);
        assert_eq!(parse_sha256sums(&content, "missing.zip"), None);
    }

    #[test]
    fn test_verify_file_sha256_match_and_mismatch() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("sample.bin");
        fs::write(&file_path, b"hello videoencode").unwrap();

        let expected = hex::encode(Sha256::digest(b"hello videoencode"));
        assert_eq!(verify_file_sha256(&file_path, &expected).unwrap(), expected);
        assert_eq!(
            verify_file_sha256(&file_path, &expected.to_ascii_uppercase()).unwrap(),
            expected
        );

        let wrong = "0".repeat(64);
        assert!(verify_file_sha256(&file_path, &wrong).is_err());
        assert!(verify_file_sha256(&file_path, "too-short").is_err());
    }
}

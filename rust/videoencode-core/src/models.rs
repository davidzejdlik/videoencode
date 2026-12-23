use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{CoreError, Result};
use crate::progress::{
    check_cancel, emit_progress, round1, round3, CancelToken, ProgressCb, ProgressEvent,
};
use crate::tools::configure_hidden;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub preset: &'static str,
    pub filename: &'static str,
    pub url: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
    pub license: &'static str,
    pub payload_bits: u32,
    pub format: &'static str,
    pub min_ram_gb: u32,
    pub requires_videoseal_pkg: bool,
}

/// Verified upstream model registry.
/// DVMark (arXiv:2104.12734) and DINVMark (arXiv:2509.17416) are intentionally excluded
/// because neither paper has official public code or pretrained weights upstream.
pub const MODEL_REGISTRY: &[ModelSpec] = &[
    ModelSpec {
        id: "videoseal-1.0",
        display_name: "Meta Video Seal v1.0",
        preset: "stego-videoseal",
        filename: "y_256b_img.jit",
        url: "https://dl.fbaipublicfiles.com/videoseal/y_256b_img.jit",
        size_bytes: 228_524_815,
        sha256: "5c7a4581c36fc6090aafdcfb3999123bae5172a4847f22e2da4e7fd1a39d1e1b",
        license: "MIT",
        payload_bits: 256,
        format: "TorchScript (.jit)",
        min_ram_gb: 8,
        requires_videoseal_pkg: false,
    },
    ModelSpec {
        id: "pixelseal",
        display_name: "Meta Pixel Seal",
        preset: "stego-pixelseal",
        filename: "checkpoint.pth",
        url: "https://dl.fbaipublicfiles.com/videoseal/pixelseal/checkpoint.pth",
        size_bytes: 1_237_429_197,
        sha256: "0c5665cff20eb6ce1b5aaa7d91c19dafb418bfee32d02dd3344e4ed60d9d75bd",
        license: "MIT",
        payload_bits: 256,
        format: "PyTorch checkpoint (.pth)",
        min_ram_gb: 8,
        requires_videoseal_pkg: true,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WeightStatus {
    NotDownloaded,
    CachedVerified,
    CorruptMismatch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub ready: bool,
    pub python_path: Option<String>,
    pub torch_version: Option<String>,
    pub mps: bool,
    pub cuda: bool,
    pub device: Option<String>,
    pub has_videoseal: bool,
    pub setup_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatusEntry {
    pub id: String,
    pub display_name: String,
    pub preset: String,
    pub filename: String,
    pub url: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub license: String,
    pub payload_bits: u32,
    pub format: String,
    pub min_ram_gb: u32,
    pub requires_videoseal_pkg: bool,
    pub weight_status: WeightStatus,
    pub local_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsListReport {
    pub cache_dir: String,
    pub runtime: RuntimeStatus,
    pub models: Vec<ModelStatusEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelVerifyEntry {
    pub id: String,
    pub weight_status: WeightStatus,
    pub local_path: Option<String>,
    pub expected_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsVerifyReport {
    pub ok: bool,
    pub cache_dir: String,
    pub results: Vec<ModelVerifyEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsCheckReport {
    pub ok: bool,
    pub cache_dir: String,
    pub runtime: RuntimeStatus,
    pub models: Vec<ModelStatusEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDownloadResult {
    pub id: String,
    pub local_path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub already_cached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRemoveResult {
    pub id: String,
    pub removed: bool,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelManifest {
    id: String,
    filename: String,
    sha256: String,
    size_bytes: u64,
    license: String,
    downloaded_at_unix: u64,
}

pub fn get_model_spec(model_id: &str) -> Result<&'static ModelSpec> {
    MODEL_REGISTRY
        .iter()
        .find(|s| s.id == model_id)
        .ok_or_else(|| {
            let known: Vec<&str> = MODEL_REGISTRY.iter().map(|s| s.id).collect();
            CoreError::InvalidInput(format!(
                "Unknown model {model_id:?}. Available: {}",
                known.join(", ")
            ))
        })
}

pub fn app_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("videoencode");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("videoencode");
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(home)
                .join("AppData")
                .join("Local")
                .join("videoencode");
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("videoencode");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("videoencode");
        }
    }
    PathBuf::from(".videoencode")
}

pub fn models_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("VIDEOENCODE_MODEL_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    app_data_dir().join("models")
}

pub fn managed_venv_dir() -> PathBuf {
    app_data_dir().join("venv")
}

pub fn model_file_path(spec: &ModelSpec) -> PathBuf {
    models_dir().join(spec.id).join(spec.filename)
}

fn manifest_path(spec: &ModelSpec) -> PathBuf {
    models_dir().join(spec.id).join("manifest.json")
}

pub fn discover_python_candidates() -> Vec<PathBuf> {
    let mut cands = Vec::new();
    if let Ok(env_py) = std::env::var("VIDEOENCODE_PYTHON") {
        let t = env_py.trim();
        if !t.is_empty() {
            cands.push(PathBuf::from(t));
        }
    }
    let venv = managed_venv_dir();
    #[cfg(windows)]
    cands.push(venv.join("Scripts").join("python.exe"));
    #[cfg(not(windows))]
    cands.push(venv.join("bin").join("python3"));

    if let Ok(active) = std::env::var("VIRTUAL_ENV") {
        let t = active.trim();
        if !t.is_empty() {
            let vp = PathBuf::from(t);
            #[cfg(windows)]
            cands.push(vp.join("Scripts").join("python.exe"));
            #[cfg(not(windows))]
            cands.push(vp.join("bin").join("python"));
        }
    }

    for name in ["python3", "python"] {
        if let Ok(p) = which::which(name) {
            cands.push(p);
        }
    }
    #[cfg(not(windows))]
    {
        for extra in [
            "/opt/homebrew/bin/python3",
            "/usr/local/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/Current/bin/python3",
        ] {
            cands.push(PathBuf::from(extra));
        }
    }

    let mut out = Vec::new();
    for p in cands {
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub fn probe_python_runtime() -> RuntimeStatus {
    let venv = managed_venv_dir();
    #[cfg(windows)]
    let pip = venv.join("Scripts").join("pip.exe");
    #[cfg(not(windows))]
    let pip = venv.join("bin").join("pip");
    let setup_command = format!(
        "python3 -m venv \"{}\" && \"{}\" install torch torchvision numpy",
        venv.display(),
        pip.display()
    );

    let probe_code = "import json, torch, numpy; import importlib.util as u; print(json.dumps({'torch': torch.__version__, 'mps': bool(getattr(torch.backends, 'mps', None) and torch.backends.mps.is_available()), 'cuda': bool(torch.cuda.is_available()), 'videoseal': u.find_spec('videoseal') is not None}))";

    #[derive(Deserialize)]
    struct ProbeOut {
        torch: String,
        mps: bool,
        cuda: bool,
        videoseal: bool,
    }

    for cand in discover_python_candidates() {
        let mut cmd = Command::new(&cand);
        cmd.args(["-c", probe_code]);
        configure_hidden(&mut cmd);
        let Ok(out) = cmd.output() else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let Some(last_line) = stdout.lines().rev().find(|l| !l.trim().is_empty()) else {
            continue;
        };
        if let Ok(parsed) = serde_json::from_str::<ProbeOut>(last_line.trim()) {
            let device = if parsed.mps {
                "mps"
            } else if parsed.cuda {
                "cuda"
            } else {
                "cpu"
            };
            return RuntimeStatus {
                ready: true,
                python_path: Some(cand.to_string_lossy().into_owned()),
                torch_version: Some(parsed.torch),
                mps: parsed.mps,
                cuda: parsed.cuda,
                device: Some(device.to_string()),
                has_videoseal: parsed.videoseal,
                setup_command,
            };
        }
    }

    RuntimeStatus {
        ready: false,
        python_path: None,
        torch_version: None,
        mps: false,
        cuda: false,
        device: None,
        has_videoseal: false,
        setup_command,
    }
}

pub fn compute_file_sha256(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn evaluate_weight_status(spec: &ModelSpec, verify_hash: bool) -> (WeightStatus, Option<String>) {
    let path = model_file_path(spec);
    if !path.is_file() {
        return (WeightStatus::NotDownloaded, None);
    }
    let path_str = path.to_string_lossy().into_owned();
    let Ok(meta) = fs::metadata(&path) else {
        return (WeightStatus::NotDownloaded, None);
    };
    if meta.len() != spec.size_bytes {
        return (WeightStatus::CorruptMismatch, Some(path_str));
    }
    if verify_hash {
        match compute_file_sha256(&path) {
            Ok(d) if d == spec.sha256 => (WeightStatus::CachedVerified, Some(path_str)),
            _ => (WeightStatus::CorruptMismatch, Some(path_str)),
        }
    } else {
        let mp = manifest_path(spec);
        if let Ok(raw) = fs::read_to_string(&mp) {
            if let Ok(man) = serde_json::from_str::<ModelManifest>(&raw) {
                if man.sha256 != spec.sha256 {
                    return (WeightStatus::CorruptMismatch, Some(path_str));
                }
            }
        }
        (WeightStatus::CachedVerified, Some(path_str))
    }
}

fn build_entry(spec: &ModelSpec, verify_hash: bool, usable: Option<bool>) -> ModelStatusEntry {
    let (weight_status, local_path) = evaluate_weight_status(spec, verify_hash);
    ModelStatusEntry {
        id: spec.id.to_string(),
        display_name: spec.display_name.to_string(),
        preset: spec.preset.to_string(),
        filename: spec.filename.to_string(),
        url: spec.url.to_string(),
        size_bytes: spec.size_bytes,
        sha256: spec.sha256.to_string(),
        license: spec.license.to_string(),
        payload_bits: spec.payload_bits,
        format: spec.format.to_string(),
        min_ram_gb: spec.min_ram_gb,
        requires_videoseal_pkg: spec.requires_videoseal_pkg,
        weight_status,
        local_path,
        usable,
    }
}

pub fn list_models(verify_hash: bool) -> ModelsListReport {
    let runtime = probe_python_runtime();
    let models = MODEL_REGISTRY
        .iter()
        .map(|s| build_entry(s, verify_hash, None))
        .collect();
    ModelsListReport {
        cache_dir: models_dir().to_string_lossy().into_owned(),
        runtime,
        models,
    }
}

pub fn verify_models(model_id: Option<&str>) -> Result<ModelsVerifyReport> {
    let specs: Vec<&ModelSpec> = match model_id {
        Some(id) => vec![get_model_spec(id)?],
        None => MODEL_REGISTRY.iter().collect(),
    };
    let mut ok = true;
    let mut results = Vec::new();
    for spec in specs {
        let (weight_status, local_path) = evaluate_weight_status(spec, true);
        if weight_status != WeightStatus::CachedVerified {
            ok = false;
        }
        results.push(ModelVerifyEntry {
            id: spec.id.to_string(),
            weight_status,
            local_path,
            expected_sha256: spec.sha256.to_string(),
        });
    }
    Ok(ModelsVerifyReport {
        ok,
        cache_dir: models_dir().to_string_lossy().into_owned(),
        results,
    })
}

pub fn check_models(model_id: Option<&str>) -> Result<ModelsCheckReport> {
    let runtime = probe_python_runtime();
    let specs: Vec<&ModelSpec> = match model_id {
        Some(id) => vec![get_model_spec(id)?],
        None => MODEL_REGISTRY.iter().collect(),
    };
    let mut ok = runtime.ready;
    let mut models = Vec::new();
    for spec in specs {
        let (weight_status, local_path) = evaluate_weight_status(spec, true);
        let item_ok = weight_status == WeightStatus::CachedVerified
            && runtime.ready
            && (!spec.requires_videoseal_pkg || runtime.has_videoseal);
        if !item_ok {
            ok = false;
        }
        models.push(ModelStatusEntry {
            id: spec.id.to_string(),
            display_name: spec.display_name.to_string(),
            preset: spec.preset.to_string(),
            filename: spec.filename.to_string(),
            url: spec.url.to_string(),
            size_bytes: spec.size_bytes,
            sha256: spec.sha256.to_string(),
            license: spec.license.to_string(),
            payload_bits: spec.payload_bits,
            format: spec.format.to_string(),
            min_ram_gb: spec.min_ram_gb,
            requires_videoseal_pkg: spec.requires_videoseal_pkg,
            weight_status,
            local_path,
            usable: Some(item_ok),
        });
    }
    Ok(ModelsCheckReport {
        ok,
        cache_dir: models_dir().to_string_lossy().into_owned(),
        runtime,
        models,
    })
}

pub fn remove_model(model_id: &str) -> Result<ModelRemoveResult> {
    let spec = get_model_spec(model_id)?;
    let dir = models_dir().join(spec.id);
    let mut removed = false;
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
        removed = true;
    }
    Ok(ModelRemoveResult {
        id: spec.id.to_string(),
        removed,
        path: dir.to_string_lossy().into_owned(),
    })
}

#[cfg(unix)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc == 0 {
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    } else {
        None
    }
}

#[cfg(windows)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut free_avail: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_avail,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Some(free_avail)
    } else {
        None
    }
}

#[cfg(all(not(unix), not(windows)))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

pub fn download_model(
    model_id: &str,
    force: bool,
    cancel: Option<&CancelToken>,
    progress_cb: Option<&ProgressCb>,
) -> Result<ModelDownloadResult> {
    check_cancel(cancel)?;
    let spec = get_model_spec(model_id)?;
    let dest_dir = models_dir().join(spec.id);
    fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(spec.filename);
    let part = dest_dir.join(format!("{}.part", spec.filename));

    if !force && dest.is_file() {
        if let Ok(meta) = fs::metadata(&dest) {
            if meta.len() == spec.size_bytes {
                if let Ok(d) = compute_file_sha256(&dest) {
                    if d == spec.sha256 {
                        return Ok(ModelDownloadResult {
                            id: spec.id.to_string(),
                            local_path: dest.to_string_lossy().into_owned(),
                            size_bytes: spec.size_bytes,
                            sha256: d,
                            already_cached: true,
                        });
                    }
                }
            }
        }
    }

    let required = ((spec.size_bytes as f64) * 2.2) as u64;
    if let Some(free) = available_disk_bytes(&dest_dir) {
        if free < required {
            return Err(CoreError::InvalidInput(format!(
                "Insufficient disk space in {}: need {} B free, have {} B",
                dest_dir.display(),
                required,
                free
            )));
        }
    }

    let resp = ureq::get(spec.url)
        .set("User-Agent", "videoencode/0.1")
        .call()
        .map_err(|e| CoreError::Format(format!("Download failed for {}: {e}", spec.id)))?;

    let mut reader = resp.into_reader();
    let mut out = File::create(&part)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut bytes_done = 0u64;
    let t0 = Instant::now();
    let mut last_emit = Instant::now();

    loop {
        if let Err(e) = check_cancel(cancel) {
            drop(out);
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                drop(out);
                let _ = fs::remove_file(&part);
                return Err(CoreError::Io(e));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = out.write_all(&buf[..n]) {
            drop(out);
            let _ = fs::remove_file(&part);
            return Err(CoreError::Io(e));
        }
        hasher.update(&buf[..n]);
        bytes_done += n as u64;
        if progress_cb.is_some()
            && (last_emit.elapsed().as_millis() >= 200 || bytes_done >= spec.size_bytes)
        {
            let elapsed = t0.elapsed().as_secs_f64().max(1e-6);
            let pct = ((bytes_done as f64 * 100.0) / spec.size_bytes.max(1) as f64).min(100.0);
            emit_progress(
                progress_cb,
                ProgressEvent {
                    phase: "downloading".to_string(),
                    message: format!("Downloading {}", spec.id),
                    percent: Some(round1(pct)),
                    frame: None,
                    total_frames: None,
                    bytes_done: Some(bytes_done),
                    total_bytes: Some(spec.size_bytes),
                    elapsed_sec: Some(round3(elapsed)),
                    throughput_bytes_per_sec: Some(round1(bytes_done as f64 / elapsed)),
                },
            );
            last_emit = Instant::now();
        }
    }
    out.flush()?;
    drop(out);

    let digest = hex::encode(hasher.finalize());
    if bytes_done != spec.size_bytes || digest != spec.sha256 {
        let _ = fs::remove_file(&part);
        return Err(CoreError::Format(format!(
            "Checksum/size mismatch for {}: expected {} ({} B), got {} ({} B)",
            spec.id, spec.sha256, spec.size_bytes, digest, bytes_done
        )));
    }

    fs::rename(&part, &dest)?;
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let man = ModelManifest {
        id: spec.id.to_string(),
        filename: spec.filename.to_string(),
        sha256: digest.clone(),
        size_bytes: bytes_done,
        license: spec.license.to_string(),
        downloaded_at_unix: now_unix,
    };
    let man_json =
        serde_json::to_string_pretty(&man).map_err(|e| CoreError::Format(e.to_string()))?;
    fs::write(manifest_path(spec), man_json)?;

    Ok(ModelDownloadResult {
        id: spec.id.to_string(),
        local_path: dest.to_string_lossy().into_owned(),
        size_bytes: bytes_done,
        sha256: digest,
        already_cached: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_only_verified_models_no_dvmark() {
        assert_eq!(MODEL_REGISTRY.len(), 2);
        for spec in MODEL_REGISTRY {
            assert_eq!(spec.sha256.len(), 64);
            assert!(spec.size_bytes > 100_000_000);
            assert!(!spec.id.contains("dvmark"));
            assert!(!spec.id.contains("dinvmark"));
        }
        assert!(get_model_spec("videoseal-1.0").is_ok());
        assert!(get_model_spec("pixelseal").is_ok());
        assert!(get_model_spec("dvmark").is_err());
    }

    #[test]
    fn model_dir_env_override_and_missing_status() {
        let td = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("VIDEOENCODE_MODEL_DIR");
        std::env::set_var("VIDEOENCODE_MODEL_DIR", td.path());
        let (st, p) = evaluate_weight_status(get_model_spec("videoseal-1.0").unwrap(), false);
        assert_eq!(st, WeightStatus::NotDownloaded);
        assert!(p.is_none());
        match prev {
            Some(v) => std::env::set_var("VIDEOENCODE_MODEL_DIR", v),
            None => std::env::remove_var("VIDEOENCODE_MODEL_DIR"),
        }
    }
}

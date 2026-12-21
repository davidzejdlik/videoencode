use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressEvent {
    pub phase: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_frames: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_done: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_sec: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub throughput_bytes_per_sec: Option<f64>,
}

impl ProgressEvent {
    pub fn simple(phase: impl Into<String>, percent: f64, message: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            message: message.into(),
            percent: Some(round1(percent)),
            frame: None,
            total_frames: None,
            bytes_done: None,
            total_bytes: None,
            elapsed_sec: None,
            throughput_bytes_per_sec: None,
        }
    }
}

pub type ProgressCb = dyn Fn(ProgressEvent) + Send + Sync;

pub fn emit_progress(cb: Option<&ProgressCb>, event: ProgressEvent) {
    if let Some(f) = cb {
        f(event);
    }
}

pub fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    pids: Arc<Mutex<Vec<u32>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self {
            cancelled,
            pids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(CoreError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let pids = {
            let guard = self.pids.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for pid in pids {
            kill_pid(pid);
        }
    }

    pub fn register_pid(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            if !guard.contains(&pid) {
                guard.push(pid);
            }
        }
        if self.is_cancelled() {
            kill_pid(pid);
        }
    }

    pub fn unregister_pid(&self, pid: u32) {
        if let Ok(mut guard) = self.pids.lock() {
            guard.retain(|&p| p != pid);
        }
    }
}

pub struct ChildGuard<'a> {
    pub child: Child,
    pid: u32,
    cancel: Option<&'a CancelToken>,
}

impl<'a> ChildGuard<'a> {
    pub fn new(child: Child, cancel: Option<&'a CancelToken>) -> Self {
        let pid = child.id();
        if let Some(tok) = cancel {
            tok.register_pid(pid);
        }
        Self { child, pid, cancel }
    }

    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let res = self.child.wait();
        if let Some(tok) = self.cancel {
            tok.unregister_pid(self.pid);
        }
        res
    }

    pub fn terminate_and_wait(&mut self) {
        terminate_child(&mut self.child);
        if let Some(tok) = self.cancel {
            tok.unregister_pid(self.pid);
        }
    }
}

impl<'a> Drop for ChildGuard<'a> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(tok) = self.cancel {
            tok.unregister_pid(self.pid);
        }
    }
}

pub fn terminate_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        unsafe {
            let handle: HANDLE = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
}

pub fn check_cancel(cancel: Option<&CancelToken>) -> Result<()> {
    if let Some(tok) = cancel {
        tok.check()
    } else {
        Ok(())
    }
}

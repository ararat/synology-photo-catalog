//! Pause / resume Synology indexing services (Synology Photos, Media Server,
//! `synoindexd`, ...) during the initial sort so DSM does not re-index and
//! re-thumbnail every moved file while the sort is running.
//!
//! Requires the package to run as root. Only services that were actually running
//! are stopped, and exactly those are restarted. The list of stopped services is
//! persisted so a crash or restart still brings them back (`recover_on_startup`).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::settings::IndexingSettings;

const SYNOPKG: &str = "/usr/syno/bin/synopkg";
const SYNOSYSTEMCTL: &str = "/usr/syno/bin/synosystemctl";
const SYSTEMCTL: &str = "/bin/systemctl";

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PausedState {
    pub packages: Vec<String>,
    pub services: Vec<String>,
    pub paused_at: i64,
    pub reason: String,
}

fn state_file(var_dir: &Path) -> PathBuf {
    var_dir.join("indexing-paused.json")
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() < 64 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '@')
}

fn run(cmd: &str, args: &[&str]) -> Option<(bool, String)> {
    if !Path::new(cmd).exists() {
        return None;
    }
    let out = Command::new(cmd).args(args).output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some((out.status.success(), text.trim().to_string()))
}

/// `Some(true)` running, `Some(false)` stopped or not installed, `None` if synopkg is unavailable.
pub fn package_running(name: &str) -> Option<bool> {
    let (_, text) = run(SYNOPKG, &["is_onoff", name])?;
    let t = text.to_lowercase();
    Some(t.contains("turned on") || t.contains("is on"))
}

pub fn service_active(name: &str) -> Option<bool> {
    if let Some((_, text)) = run(SYNOSYSTEMCTL, &["get-active-status", name]) {
        let t = text.trim().to_lowercase();
        return Some(t == "active" || t.starts_with("active"));
    }
    let (ok, text) = run(SYSTEMCTL, &["is-active", name])?;
    Some(ok && text.trim() == "active")
}

fn stop_service(name: &str) -> bool {
    run(SYNOSYSTEMCTL, &["stop", name])
        .or_else(|| run(SYSTEMCTL, &["stop", name]))
        .map(|(ok, _)| ok)
        .unwrap_or(false)
}

fn start_service(name: &str) -> bool {
    run(SYNOSYSTEMCTL, &["start", name])
        .or_else(|| run(SYSTEMCTL, &["start", name]))
        .map(|(ok, _)| ok)
        .unwrap_or(false)
}

pub fn is_paused(var_dir: &Path) -> Option<PausedState> {
    std::fs::read_to_string(state_file(var_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// Current state of every configured package/service.
pub fn status(cfg: &IndexingSettings, var_dir: &Path) -> serde_json::Value {
    let packages: Vec<_> = cfg
        .packages
        .iter()
        .filter(|n| valid_name(n))
        .map(|n| serde_json::json!({ "name": n, "running": package_running(n) }))
        .collect();
    let services: Vec<_> = cfg
        .services
        .iter()
        .filter(|n| valid_name(n))
        .map(|n| serde_json::json!({ "name": n, "running": service_active(n) }))
        .collect();
    let available = Path::new(SYNOPKG).exists();
    #[cfg(unix)]
    let is_root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let is_root = false;
    serde_json::json!({
        "available": available,
        "is_root": is_root,
        "paused": is_paused(var_dir),
        "packages": packages,
        "services": services,
    })
}

/// Stop every configured package/service that is currently running.
pub fn pause(cfg: &IndexingSettings, var_dir: &Path, reason: &str) -> Result<PausedState> {
    if let Some(existing) = is_paused(var_dir) {
        return Ok(existing);
    }
    let mut state = PausedState {
        paused_at: crate::jobs::now_secs(),
        reason: reason.to_string(),
        ..Default::default()
    };
    // Persist intent first so even a crash mid-way restarts whatever we stop.
    for name in cfg.packages.iter().filter(|n| valid_name(n)) {
        if package_running(name) == Some(true) {
            state.packages.push(name.clone());
            std::fs::write(state_file(var_dir), serde_json::to_vec(&state)?)?;
            if let Some((ok, text)) = run(SYNOPKG, &["stop", name]) {
                eprintln!("indexing: stop package {} -> {} {}", name, ok, text);
            }
        }
    }
    for name in cfg.services.iter().filter(|n| valid_name(n)) {
        if service_active(name) == Some(true) {
            state.services.push(name.clone());
            std::fs::write(state_file(var_dir), serde_json::to_vec(&state)?)?;
            let ok = stop_service(name);
            eprintln!("indexing: stop service {} -> {}", name, ok);
        }
    }
    std::fs::write(state_file(var_dir), serde_json::to_vec(&state)?)?;
    Ok(state)
}

/// Restart exactly what `pause` stopped.
pub fn resume(var_dir: &Path) -> Result<serde_json::Value> {
    let state = match is_paused(var_dir) {
        Some(s) => s,
        None => return Ok(serde_json::json!({ "resumed": false, "reason": "not paused" })),
    };
    let mut results = Vec::new();
    for name in &state.services {
        let ok = start_service(name);
        results.push(serde_json::json!({ "service": name, "started": ok }));
    }
    for name in &state.packages {
        let ok = run(SYNOPKG, &["start", name]).map(|(ok, _)| ok).unwrap_or(false);
        results.push(serde_json::json!({ "package": name, "started": ok }));
    }
    std::fs::remove_file(state_file(var_dir))?; // our own state file
    eprintln!("indexing: resumed {:?}", results);
    Ok(serde_json::json!({ "resumed": true, "results": results }))
}

/// Called at startup: if a previous run left indexing paused, turn it back on.
pub fn recover_on_startup(var_dir: &Path) {
    if is_paused(var_dir).is_some() {
        match resume(var_dir) {
            Ok(v) => eprintln!("indexing: restored services left paused by a previous run: {}", v),
            Err(e) => eprintln!("indexing: could not restore services: {:#}", e),
        }
    }
}

/// Pauses on creation (if enabled) and always resumes on drop, even on error or panic.
pub struct PauseGuard {
    var_dir: Option<PathBuf>,
}

impl PauseGuard {
    pub fn new(enabled: bool, cfg: &IndexingSettings, var_dir: &Path, reason: &str) -> Self {
        if !enabled {
            return Self { var_dir: None };
        }
        let already = is_paused(var_dir).is_some();
        match pause(cfg, var_dir, reason) {
            // If the user paused manually before, leave it paused when we finish.
            Ok(_) if !already => Self { var_dir: Some(var_dir.to_path_buf()) },
            Ok(_) => Self { var_dir: None },
            Err(e) => {
                eprintln!("indexing: pause failed: {:#}", e);
                Self { var_dir: Some(var_dir.to_path_buf()) }
            }
        }
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        if let Some(ref d) = self.var_dir {
            if let Err(e) = resume(d) {
                eprintln!("indexing: resume failed: {:#}", e);
            }
        }
    }
}

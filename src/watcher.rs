//! Incoming ("to be sorted") folder watcher.
//!
//! New photos copied into the folder are picked up (inotify wake-up on Linux,
//! polling fallback everywhere), and once a file has stopped changing for
//! `settle_secs` (copy finished, including slow SMB copies) it is indexed,
//! optionally AI-labeled, checked against the library for exact duplicates
//! (verified byte-for-byte -> duplicates folder) and otherwise sorted with the
//! same rules and templates as the initial sort. Every move is journaled.

use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::database::Database;
use crate::journal::{self, CatalogUpdate, Mover};
use crate::paths::{compare_files, containing_root, CompareResult};
use crate::scanner::is_ignored_name;
use crate::settings::Settings;

#[derive(Debug, Clone, Serialize)]
pub struct WatchEvent {
    pub at: i64,
    pub path: String,
    pub outcome: String,
    pub dest: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct WatcherStatus {
    pub enabled: bool,
    pub folder: String,
    pub mode: String,
    pub last_check: Option<i64>,
    pub waiting_to_settle: usize,
    pub processed_total: u64,
    pub sorted_total: u64,
    pub duplicates_total: u64,
    pub errors_total: u64,
    pub last_error: Option<String>,
    pub recent: VecDeque<WatchEvent>,
}

impl WatcherStatus {
    fn push(&mut self, ev: WatchEvent) {
        self.recent.push_front(ev);
        self.recent.truncate(50);
    }
}

#[cfg(target_os = "linux")]
struct Inotify {
    fd: i32,
    watched: HashSet<PathBuf>,
}

#[cfg(target_os = "linux")]
impl Inotify {
    fn new() -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            None
        } else {
            Some(Self { fd, watched: HashSet::new() })
        }
    }
    fn watch(&mut self, dir: &Path) {
        use std::os::unix::ffi::OsStrExt;
        if self.watched.contains(dir) {
            return;
        }
        if let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) {
            let mask = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_CREATE;
            let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
            if wd >= 0 {
                self.watched.insert(dir.to_path_buf());
            }
        }
    }
    /// Wait up to `timeout` for any event; drains the queue. True if something happened.
    fn wait(&self, timeout: Duration) -> bool {
        let mut pfd = libc::pollfd { fd: self.fd, events: libc::POLLIN, revents: 0 };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r <= 0 {
            return false;
        }
        let mut buf = [0u8; 8192];
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
        true
    }
}

#[cfg(target_os = "linux")]
impl Drop for Inotify {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct Inotify;

#[cfg(not(target_os = "linux"))]
impl Inotify {
    fn new() -> Option<Self> {
        None
    }
    fn watch(&mut self, _dir: &Path) {}
    fn wait(&self, timeout: Duration) -> bool {
        std::thread::sleep(timeout);
        false
    }
}

fn is_temp_name(name: &str) -> bool {
    let l = name.to_lowercase();
    name.starts_with('.')
        || l.ends_with(".part")
        || l.ends_with(".tmp")
        || l.ends_with(".crdownload")
        || l.ends_with(".download")
        || l.ends_with(".pcpart")
}

/// List candidate files (and directories, for inotify) under the incoming folder.
fn list_incoming(root: &Path, dirs: &mut Vec<PathBuf>) -> Vec<(PathBuf, u64, i64)> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !(is_ignored_name(e.file_name()) || e.file_name().to_string_lossy().starts_with('@')));
    for e in walker.flatten() {
        if e.file_type().is_dir() {
            dirs.push(e.path().to_path_buf());
            continue;
        }
        if !e.file_type().is_file() || is_temp_name(&e.file_name().to_string_lossy()) {
            continue;
        }
        if let Ok(m) = e.metadata() {
            out.push((e.path().to_path_buf(), m.len(), crate::scanner::extract_modified_time_nanos(&m)));
        }
    }
    out
}

/// Process files that finished copying. Called with the work lock held.
pub fn process_batch(db_path: &Path, s: &Settings, roots: &[PathBuf], files: &[PathBuf], status: &Mutex<WatcherStatus>) -> anyhow::Result<()> {
    let mut db = Database::open(db_path)?;
    let run_id = journal::create_run(&db, "incoming")?;
    let incoming = s.incoming.folder.trim_end_matches('/').to_string();
    let (mut sorted, mut dups, mut errors) = (0u64, 0u64, 0u64);
    for f in files {
        let fs = f.to_string_lossy().to_string();
        let root = match containing_root(f, roots) {
            Some(r) => r,
            None => {
                errors += 1;
                continue;
            }
        };
        let record = |outcome: String, dest: Option<String>| {
            let mut st = status.lock().unwrap();
            st.processed_total += 1;
            st.push(WatchEvent { at: crate::jobs::now_secs(), path: fs.clone(), outcome, dest });
        };
        if db.index_files_now(&[(f.clone(), root)])? == 0 {
            record("could not read the file; left in place".into(), None);
            errors += 1;
            continue;
        }
        if s.incoming.use_ai && s.ai.enabled {
            if let Err(e) = crate::vision::label_file(&db, &s.ai, &fs) {
                status.lock().unwrap().last_error = Some(format!("AI: {:#}", e));
            }
        }
        let mut facts = match crate::sorter::facts_for_path(&db, &fs)? {
            Some(x) => x,
            None => continue,
        };
        let mover = Mover { db: &db, run_id, roots };

        // 1. Exact duplicate of a photo already in the library?
        if s.incoming.dedupe_against_library && !s.dedupe.quarantine_root.trim().is_empty() {
            if let Some(hash) = facts.file_hash.clone() {
                let candidates: Vec<String> = {
                    let mut stmt = db.conn().prepare(
                        "SELECT path FROM images WHERE file_size = ?1 AND file_hash = ?2 AND path != ?3 LIMIT 20",
                    )?;
                    let it = stmt.query_map(rusqlite::params![facts.size as i64, hash, fs], |r| r.get::<_, String>(0))?;
                    it.filter_map(|r| r.ok()).filter(|p| !p.starts_with(&format!("{}/", incoming))).collect()
                };
                let master = candidates
                    .into_iter()
                    .find(|c| matches!(compare_files(f, Path::new(c)), Ok(CompareResult::Identical { .. })));
                if let Some(master) = master {
                    let q = crate::sorter::quarantine_path(f, s, roots, None);
                    match mover.move_file(f, &q, "duplicate:incoming_matches_library", CatalogUpdate::Forget) {
                        Ok(fin) => {
                            dups += 1;
                            record(format!("duplicate of {}", master), Some(fin.to_string_lossy().to_string()));
                        }
                        Err(e) => {
                            errors += 1;
                            record(format!("error: {:#}", e), None);
                        }
                    }
                    continue;
                }
            }
        }

        // 2. Sort with the normal rules.
        facts.source_root = Some(incoming.clone());
        let placement = crate::sorter::place(&facts, s);
        match placement.dest {
            None => record(format!("left in place by rule '{}'", placement.rule), None),
            Some(dest) => match crate::sorter::move_one(&mover, s, roots, f, &dest, "incoming") {
                Ok((st, fin)) => {
                    if st == "moved" {
                        sorted += 1;
                    } else {
                        dups += 1;
                    }
                    record(
                        if st == "moved" { format!("sorted (rule: {})", placement.rule) } else { "identical file already at destination".into() },
                        Some(fin.to_string_lossy().to_string()),
                    );
                }
                Err(e) => {
                    errors += 1;
                    record(format!("error: {:#}", e), None);
                }
            },
        }
    }
    let summary = serde_json::json!({ "sorted": sorted, "duplicates": dups, "errors": errors });
    if sorted + dups == 0 {
        db.conn().execute("DELETE FROM runs WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM moves WHERE run_id = ?1)", rusqlite::params![run_id])?;
    } else {
        journal::finish_run(&db, run_id, "completed", &summary)?;
    }
    let mut st = status.lock().unwrap();
    st.sorted_total += sorted;
    st.duplicates_total += dups;
    st.errors_total += errors;
    Ok(())
}

/// Start the watcher thread. It reads the live settings on every cycle, so
/// enabling/disabling or changing the folder in the UI takes effect immediately.
pub fn spawn(db_path: PathBuf, settings: Arc<RwLock<Settings>>, roots: Vec<PathBuf>, status: Arc<Mutex<WatcherStatus>>) {
    std::thread::spawn(move || {
        let mut seen: HashMap<PathBuf, (u64, i64, Instant)> = HashMap::new();
        // Files handled but left in place (unsupported, skipped by a rule, errors):
        // ignored until their size or mtime changes.
        let mut parked: HashMap<PathBuf, (u64, i64)> = HashMap::new();
        let mut inotify: Option<Inotify> = None;
        let mut current_folder = String::new();
        loop {
            let s = settings.read().unwrap().clone();
            let folder = s.incoming.folder.trim_end_matches('/').to_string();
            if !s.incoming.enabled || folder.is_empty() {
                {
                    let mut st = status.lock().unwrap();
                    st.enabled = false;
                    st.folder = folder;
                    st.mode = "off".into();
                }
                inotify = None;
                current_folder.clear();
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            if folder != current_folder {
                seen.clear();
                parked.clear();
                inotify = Inotify::new();
                current_folder = folder.clone();
            }
            let root = PathBuf::from(&folder);
            if !root.is_dir() {
                if crate::paths::is_within_any(&root, &roots) {
                    let _ = journal::create_dirs_like_parent(&root);
                }
                if !root.is_dir() {
                    status.lock().unwrap().last_error = Some(format!("Incoming folder does not exist: {}", folder));
                    std::thread::sleep(Duration::from_secs(30));
                    continue;
                }
            }
            let mut dirs = Vec::new();
            let files = list_incoming(&root, &mut dirs);
            if let Some(ref mut ino) = inotify {
                for d in &dirs {
                    ino.watch(d);
                }
            }
            let settle = Duration::from_secs(s.incoming.settle_secs.max(5));
            let now = Instant::now();
            let now_ns = (crate::jobs::now_secs() as i64) * 1_000_000_000;
            let mut ready = Vec::new();
            let mut waiting = 0usize;
            let mut present: HashSet<PathBuf> = HashSet::new();
            for (p, size, mtime) in files {
                present.insert(p.clone());
                if parked.get(&p) == Some(&(size, mtime)) {
                    continue;
                }
                parked.remove(&p);
                if crate::formats::classify_path(&p).is_none() {
                    parked.insert(p.clone(), (size, mtime));
                    status.lock().unwrap().push(WatchEvent {
                        at: crate::jobs::now_secs(),
                        path: p.to_string_lossy().to_string(),
                        outcome: "not a supported photo format; left in place".into(),
                        dest: None,
                    });
                    continue;
                }
                match seen.get(&p) {
                    Some(&(s0, m0, since)) if s0 == size && m0 == mtime => {
                        let old_enough = now_ns.saturating_sub(mtime) >= settle.as_nanos() as i64;
                        if now.duration_since(since) >= settle && old_enough && size > 0 {
                            ready.push(p);
                        } else {
                            waiting += 1;
                        }
                    }
                    _ => {
                        seen.insert(p, (size, mtime, now));
                        waiting += 1;
                    }
                }
            }
            seen.retain(|p, _| present.contains(p));
            parked.retain(|p, _| present.contains(p));
            {
                let mut st = status.lock().unwrap();
                st.enabled = true;
                st.folder = folder.clone();
                st.mode = if inotify.is_some() { "inotify + polling".into() } else { "polling".into() };
                st.last_check = Some(crate::jobs::now_secs());
                st.waiting_to_settle = waiting + ready.len();
            }
            if !ready.is_empty() {
                match crate::jobs::try_acquire_work("incoming folder") {
                    Ok(_guard) => {
                        if let Err(e) = process_batch(&db_path, &s, &roots, &ready, &status) {
                            let mut st = status.lock().unwrap();
                            st.errors_total += 1;
                            st.last_error = Some(format!("{:#}", e));
                        }
                        for p in &ready {
                            seen.remove(p);
                            if let Ok(m) = std::fs::metadata(p) {
                                parked.insert(p.clone(), (m.len(), crate::scanner::extract_modified_time_nanos(&m)));
                            }
                        }
                        continue;
                    }
                    Err(_) => {} // another task is running: try again next cycle
                }
            }
            let wait = if waiting > 0 || !ready.is_empty() {
                (settle / 2).max(Duration::from_secs(3))
            } else {
                Duration::from_secs(s.incoming.poll_secs.clamp(5, 3600))
            };
            match inotify {
                Some(ref ino) => {
                    if ino.wait(wait) {
                        // Let a burst of events from one copy batch arrive before rescanning.
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
                None => std::thread::sleep(wait),
            }
        }
    });
}

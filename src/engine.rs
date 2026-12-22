//! Streaming, low-memory, crash-resumable background scan engine.
//!
//! Uses bounded `crossbeam-channel` queues (`scanner -> I/O workers -> batched
//! SQLite writer`) with compact `xxh3_128` path-hash caching and real-time
//! atomic progress telemetry so millions of photos can be indexed on a 2 GB RAM
//! Synology DS418play with low, predictable memory usage.

use anyhow::Result;
use crossbeam_channel::bounded;
use rayon::prelude::*;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_128;

use crate::database::{Database, IndexedPhoto};
use crate::hasher::hash_file_streaming;
use crate::metadata::inspect_file_header;
use crate::scanner::{canonicalize_roots, stream_scan_directories_excluding, ScanEntry};

/// Configuration for a single scan execution.
#[derive(Debug, Clone)]
pub struct ScanConfig {
    pub db_path: PathBuf,
    pub roots: Vec<PathBuf>,
    pub io_threads: usize,
    pub follow_symlinks: bool,
    pub skip_empty: bool,
    pub batch_size: usize,
    /// Folders never scanned (duplicates folder, incoming drop folder).
    pub exclude_dirs: Vec<PathBuf>,
}

impl ScanConfig {
    pub fn new(db_path: PathBuf, roots: Vec<PathBuf>) -> Self {
        Self {
            db_path,
            roots,
            io_threads: num_cpus::get().clamp(2, 4),
            follow_symlinks: false,
            skip_empty: true,
            batch_size: 500,
            exclude_dirs: Vec::new(),
        }
    }
}

/// Live atomic counters updated per-file so the Web UI sees instant progress
/// without waiting for SQLite batch commits.
#[derive(Default)]
pub struct LiveScanCounters {
    pub discovered: AtomicU64,
    pub cached: AtomicU64,
    pub indexed: AtomicU64,
    pub full_hashed: AtomicU64,
    pub errors: AtomicU64,
    pub current_path: Mutex<Option<String>>,
}

impl LiveScanCounters {
    pub fn reset(&self) {
        self.discovered.store(0, Ordering::Relaxed);
        self.cached.store(0, Ordering::Relaxed);
        self.indexed.store(0, Ordering::Relaxed);
        self.full_hashed.store(0, Ordering::Relaxed);
        self.errors.store(0, Ordering::Relaxed);
        *self.current_path.lock().unwrap() = None;
    }

    pub fn set_current_path(&self, path: String) {
        if let Ok(mut guard) = self.current_path.try_lock() {
            *guard = Some(path);
        }
    }
}

/// Live progress snapshot exposed by `/api/scans/current`.
#[derive(Debug, Clone, Serialize)]
pub struct ScanStatusSnapshot {
    pub running: bool,
    pub scan_id: Option<i64>,
    pub phase: String,
    /// 0=idle, 1=loading_cache, 2=scanning_and_indexing, 3=pruning, 4=full_hashing, 5=done
    pub phase_step: u8,
    pub roots: Vec<String>,
    pub files_discovered: u64,
    pub files_cached: u64,
    pub files_indexed: u64,
    pub files_full_hash_total: u64,
    pub files_full_hashed: u64,
    pub stale_pruned: u64,
    pub errors: u64,
    pub current_path: Option<String>,
    pub elapsed_secs: u64,
    pub files_per_sec: f64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub last_error: Option<String>,
}

impl Default for ScanStatusSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            scan_id: None,
            phase: "idle".to_string(),
            phase_step: 0,
            roots: Vec::new(),
            files_discovered: 0,
            files_cached: 0,
            files_indexed: 0,
            files_full_hash_total: 0,
            files_full_hashed: 0,
            stale_pruned: 0,
            errors: 0,
            current_path: None,
            elapsed_secs: 0,
            files_per_sec: 0.0,
            started_at: None,
            finished_at: None,
            last_error: None,
        }
    }
}

/// Coordinates a single active background scan for the HTTP server.
pub struct ScanManager {
    db_path: PathBuf,
    default_roots: Vec<PathBuf>,
    io_threads: usize,
    follow_symlinks: bool,
    skip_empty: bool,
    status: Arc<Mutex<ScanStatusSnapshot>>,
    live: Arc<LiveScanCounters>,
    cancel_flag: Arc<AtomicBool>,
    exclude_dirs: Mutex<Vec<PathBuf>>,
}

impl ScanManager {
    pub fn new(
        db_path: PathBuf,
        default_roots: Vec<PathBuf>,
        io_threads: usize,
        follow_symlinks: bool,
        skip_empty: bool,
    ) -> Self {
        Self {
            db_path,
            default_roots,
            io_threads: io_threads.max(1),
            follow_symlinks,
            skip_empty,
            status: Arc::new(Mutex::new(ScanStatusSnapshot::default())),
            live: Arc::new(LiveScanCounters::default()),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            exclude_dirs: Mutex::new(Vec::new()),
        }
    }

    /// Folders the next scans must skip (kept in step with the settings).
    pub fn set_exclude_dirs(&self, dirs: Vec<PathBuf>) {
        *self.exclude_dirs.lock().unwrap() = dirs;
    }

    pub fn exclude_dirs(&self) -> Vec<PathBuf> {
        self.exclude_dirs.lock().unwrap().clone()
    }

    pub fn io_threads(&self) -> usize {
        self.io_threads
    }

    /// Scan config for running a scan inside another job (which already holds the work lock).
    pub fn config_for(&self, roots: Vec<PathBuf>) -> ScanConfig {
        ScanConfig {
            db_path: self.db_path.clone(),
            roots,
            io_threads: self.io_threads,
            follow_symlinks: self.follow_symlinks,
            skip_empty: self.skip_empty,
            batch_size: 500,
            exclude_dirs: self.exclude_dirs(),
        }
    }

    pub fn default_roots(&self) -> &[PathBuf] {
        &self.default_roots
    }

    /// Return an up-to-the-millisecond snapshot by merging atomic live counters.
    pub fn status(&self) -> ScanStatusSnapshot {
        let mut snap = self.status.lock().unwrap().clone();
        if snap.running {
            snap.files_discovered = self.live.discovered.load(Ordering::Relaxed);
            snap.files_cached = self.live.cached.load(Ordering::Relaxed);
            snap.files_indexed = self.live.indexed.load(Ordering::Relaxed);
            snap.files_full_hashed = self.live.full_hashed.load(Ordering::Relaxed);
            snap.errors = self.live.errors.load(Ordering::Relaxed);
            snap.current_path = self.live.current_path.lock().unwrap().clone();
        }
        if let Some(started) = snap.started_at {
            let end = snap.finished_at.unwrap_or_else(now_unix_secs);
            let elapsed = end.saturating_sub(started) as u64;
            snap.elapsed_secs = elapsed;
            let processed = if snap.phase == "full_hashing" {
                snap.files_full_hashed
            } else {
                snap.files_discovered
            };
            snap.files_per_sec = if elapsed > 0 {
                ((processed as f64 / elapsed as f64) * 10.0).round() / 10.0
            } else {
                processed as f64
            };
        }
        snap
    }

    pub fn cancel(&self) -> bool {
        let guard = self.status.lock().unwrap();
        if guard.running {
            self.cancel_flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Launch a background scan. Returns `Ok(false)` if a scan is already running.
    pub fn start_scan(&self, roots_override: Option<Vec<PathBuf>>) -> Result<bool> {
        let roots = match roots_override {
            Some(r) if !r.is_empty() => r,
            _ => self.default_roots.clone(),
        };
        if roots.is_empty() {
            anyhow::bail!("No scan roots configured");
        }

        // Validate roots upfront before spawning
        let _ = canonicalize_roots(&roots)?;

        // Only one heavy disk task at a time (sort, verify, moves, incoming batch, ...).
        let work_guard = match crate::jobs::try_acquire_work("scan") {
            Ok(g) => g,
            Err(other) => {
                if other == "scan" {
                    return Ok(false);
                }
                anyhow::bail!("Busy: {} is running", other);
            }
        };

        self.live.reset();
        {
            let mut guard = self.status.lock().unwrap();
            if guard.running {
                return Ok(false);
            }
            *guard = ScanStatusSnapshot {
                running: true,
                phase: "starting".to_string(),
                phase_step: 1,
                roots: roots.iter().map(|p| p.display().to_string()).collect(),
                started_at: Some(now_unix_secs()),
                ..Default::default()
            };
        }

        self.cancel_flag.store(false, Ordering::Relaxed);

        let config = ScanConfig {
            db_path: self.db_path.clone(),
            roots,
            io_threads: self.io_threads,
            follow_symlinks: self.follow_symlinks,
            skip_empty: self.skip_empty,
            batch_size: 500,
            exclude_dirs: self.exclude_dirs(),
        };

        let status_arc = Arc::clone(&self.status);
        let live_arc = Arc::clone(&self.live);
        let cancel_arc = Arc::clone(&self.cancel_flag);

        thread::spawn(move || {
            let _work_guard = work_guard;
            if let Err(err) = run_scan_with_live(&config, &status_arc, &live_arc, &cancel_arc) {
                let mut guard = status_arc.lock().unwrap();
                guard.running = false;
                guard.phase = "failed".to_string();
                guard.finished_at = Some(now_unix_secs());
                guard.last_error = Some(err.to_string());
            }
        });

        Ok(true)
    }
}

enum DbMessage {
    TouchSeen(String),
    Upsert(IndexedPhoto),
}

/// Run a complete incremental scan synchronously, updating `status` live.
pub fn run_scan_blocking(
    config: &ScanConfig,
    status: &Arc<Mutex<ScanStatusSnapshot>>,
    cancel: &Arc<AtomicBool>,
) -> Result<ScanStatusSnapshot> {
    let live = Arc::new(LiveScanCounters::default());
    run_scan_with_live(config, status, &live, cancel)
}

fn run_scan_with_live(
    config: &ScanConfig,
    status: &Arc<Mutex<ScanStatusSnapshot>>,
    live: &Arc<LiveScanCounters>,
    cancel: &Arc<AtomicBool>,
) -> Result<ScanStatusSnapshot> {
    let canon_roots = canonicalize_roots(&config.roots)?;
    let root_strings: Vec<String> = canon_roots
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    let mut db = Database::open(&config.db_path)?;
    let scan_id = db.start_scan_record(&root_strings)?;

    {
        let mut s = status.lock().unwrap();
        s.running = true;
        s.scan_id = Some(scan_id);
        s.phase = "loading_cache".to_string();
        s.phase_step = 1;
        s.roots = root_strings.clone();
        if s.started_at.is_none() {
            s.started_at = Some(now_unix_secs());
        }
    }

    // 1. Preload compact (xxh3_128(path) -> (size, mtime)) only for target roots (~32 B/row)
    let cache_map = Arc::new(db.load_cache_map_for_roots(&root_strings)?);

    {
        let mut s = status.lock().unwrap();
        s.phase = "scanning_and_indexing".to_string();
        s.phase_step = 2;
    }

    // 2. Bounded streaming pipeline: Scanner -> I/O Workers -> Single Batched DB Writer
    // Small 512-item bounds keep RAM flat while saturating NAS HDD I/O.
    let (scan_tx, scan_rx) = bounded::<ScanEntry>(512);
    let (db_tx, db_rx) = bounded::<DbMessage>(512);

    // Scanner thread
    let scanner_roots = canon_roots.clone();
    let scanner_excludes = config.exclude_dirs.clone();
    let follow_symlinks = config.follow_symlinks;
    let skip_empty = config.skip_empty;
    let scanner_cancel = Arc::clone(cancel);
    let scanner_handle = thread::spawn(move || {
        stream_scan_directories_excluding(
            &scanner_roots,
            &scanner_excludes,
            follow_symlinks,
            skip_empty,
            &scanner_cancel,
            &scan_tx,
        )
    });

    // I/O worker threads (strictly read-only file opens)
    let worker_count = config.io_threads.max(1);
    let mut worker_handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let rx = scan_rx.clone();
        let tx = db_tx.clone();
        let cache = Arc::clone(&cache_map);
        let cancel_w = Arc::clone(cancel);
        let live_w = Arc::clone(live);

        worker_handles.push(thread::spawn(move || {
            for entry in rx {
                if cancel_w.load(Ordering::Relaxed) {
                    break;
                }
                let n = live_w.discovered.fetch_add(1, Ordering::Relaxed) + 1;
                let path_str = entry.path.to_string_lossy().to_string();
                if n % 16 == 1 {
                    live_w.set_current_path(path_str.clone());
                }

                let path_hash = xxh3_128(path_str.as_bytes());
                if let Some(&(cached_size, cached_mtime)) = cache.get(&path_hash) {
                    if cached_size == entry.size && cached_mtime == entry.modified_time {
                        live_w.cached.fetch_add(1, Ordering::Relaxed);
                        if tx.send(DbMessage::TouchSeen(path_str)).is_err() {
                            break;
                        }
                        continue;
                    }
                }

                match inspect_file_header(&entry.path, entry.size) {
                    Ok(insp) => {
                        live_w.indexed.fetch_add(1, Ordering::Relaxed);
                        let item = IndexedPhoto {
                            entry,
                            metadata: insp.metadata,
                            partial_hash: insp.partial_hash,
                            full_hash: insp.full_hash,
                        };
                        if tx.send(DbMessage::Upsert(item)).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        live_w.errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    // Drop our local sender clones so db_rx closes when all workers finish
    drop(scan_rx);
    drop(db_tx);

    // Batched SQLite writer loop on current thread
    let batch_size = config.batch_size.max(100);
    let mut touch_buf: Vec<String> = Vec::with_capacity(batch_size);
    let mut upsert_buf: Vec<IndexedPhoto> = Vec::with_capacity(batch_size);

    for msg in db_rx {
        match msg {
            DbMessage::TouchSeen(p) => {
                touch_buf.push(p);
                if touch_buf.len() >= batch_size {
                    db.batch_touch_seen(&touch_buf, scan_id)?;
                    touch_buf.clear();
                    sync_counters(status, live);
                }
            }
            DbMessage::Upsert(item) => {
                upsert_buf.push(item);
                if upsert_buf.len() >= batch_size {
                    db.batch_upsert_indexed(&upsert_buf, scan_id)?;
                    upsert_buf.clear();
                    sync_counters(status, live);
                }
            }
        }
    }

    // Flush remaining buffered rows
    if !touch_buf.is_empty() {
        db.batch_touch_seen(&touch_buf, scan_id)?;
        touch_buf.clear();
    }
    if !upsert_buf.is_empty() {
        db.batch_upsert_indexed(&upsert_buf, scan_id)?;
        upsert_buf.clear();
    }

    // Join scanner and workers, then immediately free cache_map RAM before phase 3 & 4
    let _ = scanner_handle.join();
    for h in worker_handles {
        let _ = h.join();
    }
    drop(cache_map);
    sync_counters(status, live);

    if cancel.load(Ordering::Relaxed) {
        let snap = finalize_scan(&db, status, live, scan_id, "cancelled", 0, 0)?;
        db.checkpoint_wal();
        return Ok(snap);
    }

    // 3. Prune stale DB rows under scanned roots that were not seen in this scan
    {
        let mut s = status.lock().unwrap();
        s.phase = "pruning".to_string();
        s.phase_step = 3;
    }
    let stale_pruned = db.prune_unseen_for_roots(&root_strings, scan_id)?;

    // 4. Full-hash ONLY files that collide on (file_size, partial_hash) across the entire DB
    {
        let mut s = status.lock().unwrap();
        s.phase = "full_hashing".to_string();
        s.phase_step = 4;
        s.stale_pruned = stale_pruned;
    }

    let to_full_hash = db.get_files_needing_full_hash()?;
    let full_total = to_full_hash.len() as u64;
    {
        let mut s = status.lock().unwrap();
        s.files_full_hash_total = full_total;
    }

    let mut total_full_hashed = 0u64;
    if !to_full_hash.is_empty() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(worker_count)
            .build()?;

        // Process in chunks of 250 so progress updates & SQLite commits happen frequently
        for chunk in to_full_hash.chunks(250) {
            if cancel.load(Ordering::Relaxed) {
                let snap = finalize_scan(
                    &db,
                    status,
                    live,
                    scan_id,
                    "cancelled",
                    total_full_hashed,
                    stale_pruned,
                )?;
                db.checkpoint_wal();
                return Ok(snap);
            }

            let hashed: Vec<(String, u128)> = pool.install(|| {
                chunk
                    .par_iter()
                    .filter_map(|(path_str, _)| {
                        if cancel.load(Ordering::Relaxed) {
                            return None;
                        }
                        live.set_current_path(path_str.clone());
                        match hash_file_streaming(std::path::Path::new(path_str)) {
                            Ok(h) => {
                                live.full_hashed.fetch_add(1, Ordering::Relaxed);
                                Some((path_str.clone(), h))
                            }
                            Err(_) => {
                                live.errors.fetch_add(1, Ordering::Relaxed);
                                None
                            }
                        }
                    })
                    .collect()
            });

            total_full_hashed += hashed.len() as u64;
            db.batch_update_full_hashes(&hashed)?;

            {
                let mut s = status.lock().unwrap();
                s.files_full_hashed = total_full_hashed;
                s.errors = live.errors.load(Ordering::Relaxed);
            }
        }
    }

    let snap = finalize_scan(
        &db,
        status,
        live,
        scan_id,
        "completed",
        total_full_hashed,
        stale_pruned,
    )?;
    db.checkpoint_wal();
    Ok(snap)
}

fn sync_counters(status: &Arc<Mutex<ScanStatusSnapshot>>, live: &Arc<LiveScanCounters>) {
    let mut s = status.lock().unwrap();
    s.files_discovered = live.discovered.load(Ordering::Relaxed);
    s.files_cached = live.cached.load(Ordering::Relaxed);
    s.files_indexed = live.indexed.load(Ordering::Relaxed);
    s.files_full_hashed = live.full_hashed.load(Ordering::Relaxed);
    s.errors = live.errors.load(Ordering::Relaxed);
}

fn finalize_scan(
    db: &Database,
    status: &Arc<Mutex<ScanStatusSnapshot>>,
    live: &Arc<LiveScanCounters>,
    scan_id: i64,
    final_state: &str,
    full_hashed: u64,
    stale_pruned: u64,
) -> Result<ScanStatusSnapshot> {
    let now = now_unix_secs();
    let snap = {
        let mut s = status.lock().unwrap();
        s.running = false;
        s.phase = final_state.to_string();
        s.phase_step = if final_state == "completed" { 5 } else { s.phase_step };
        s.files_discovered = live.discovered.load(Ordering::Relaxed);
        s.files_cached = live.cached.load(Ordering::Relaxed);
        s.files_indexed = live.indexed.load(Ordering::Relaxed);
        s.files_full_hashed = full_hashed;
        s.stale_pruned = stale_pruned;
        s.errors = live.errors.load(Ordering::Relaxed);
        s.current_path = None;
        s.finished_at = Some(now);
        if let Some(started) = s.started_at {
            let elapsed = now.saturating_sub(started) as u64;
            s.elapsed_secs = elapsed;
            s.files_per_sec = if elapsed > 0 {
                ((s.files_discovered as f64 / elapsed as f64) * 10.0).round() / 10.0
            } else {
                s.files_discovered as f64
            };
        }
        s.clone()
    };

    db.finish_scan_record(
        scan_id,
        final_state,
        snap.files_discovered,
        snap.files_indexed,
        full_hashed,
        stale_pruned,
    )?;

    Ok(snap)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

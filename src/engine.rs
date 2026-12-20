//! Streaming, low-memory, crash-resumable background scan engine.
//!
//! Uses bounded `crossbeam-channel` queues (`scanner -> I/O workers -> batched
//! SQLite writer`) so millions of photos can be indexed on a 2 GB RAM Synology
//! DS418play with constant memory usage and live progress reporting.

use anyhow::Result;
use crossbeam_channel::bounded;
use rayon::prelude::*;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::database::{Database, IndexedPhoto};
use crate::hasher::hash_file_streaming;
use crate::metadata::inspect_file_header;
use crate::scanner::{canonicalize_roots, stream_scan_directories, ScanEntry};

/// Configuration for a single scan execution.
#[derive(Debug, Clone)]
pub struct ScanConfig {
    pub db_path: PathBuf,
    pub roots: Vec<PathBuf>,
    pub io_threads: usize,
    pub follow_symlinks: bool,
    pub skip_empty: bool,
    pub batch_size: usize,
}

impl ScanConfig {
    pub fn new(db_path: PathBuf, roots: Vec<PathBuf>) -> Self {
        Self {
            db_path,
            roots,
            io_threads: num_cpus::get().clamp(2, 4),
            follow_symlinks: false,
            skip_empty: true,
            batch_size: 2000,
        }
    }
}

/// Live progress snapshot exposed by `/api/scans/current`.
#[derive(Debug, Clone, Serialize)]
pub struct ScanStatusSnapshot {
    pub running: bool,
    pub scan_id: Option<i64>,
    pub phase: String,
    pub roots: Vec<String>,
    pub files_discovered: u64,
    pub files_cached: u64,
    pub files_indexed: u64,
    pub files_full_hash_total: u64,
    pub files_full_hashed: u64,
    pub stale_pruned: u64,
    pub errors: u64,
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
            roots: Vec::new(),
            files_discovered: 0,
            files_cached: 0,
            files_indexed: 0,
            files_full_hash_total: 0,
            files_full_hashed: 0,
            stale_pruned: 0,
            errors: 0,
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
    cancel_flag: Arc<AtomicBool>,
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
            cancel_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn default_roots(&self) -> &[PathBuf] {
        &self.default_roots
    }

    pub fn status(&self) -> ScanStatusSnapshot {
        self.status.lock().unwrap().clone()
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

        {
            let mut guard = self.status.lock().unwrap();
            if guard.running {
                return Ok(false);
            }
            *guard = ScanStatusSnapshot {
                running: true,
                phase: "starting".to_string(),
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
            batch_size: 2000,
        };

        let status_arc = Arc::clone(&self.status);
        let cancel_arc = Arc::clone(&self.cancel_flag);

        thread::spawn(move || {
            if let Err(err) = run_scan_blocking(&config, &status_arc, &cancel_arc) {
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
        s.roots = root_strings.clone();
        if s.started_at.is_none() {
            s.started_at = Some(now_unix_secs());
        }
    }

    // 1. Preload (path -> (size, mtime)) once into RAM
    let cache_map = Arc::new(db.load_cache_map()?);

    {
        let mut s = status.lock().unwrap();
        s.phase = "scanning_and_indexing".to_string();
    }

    // 2. Bounded streaming pipeline: Scanner -> I/O Workers -> Single Batched DB Writer
    let (scan_tx, scan_rx) = bounded::<ScanEntry>(4096);
    let (db_tx, db_rx) = bounded::<DbMessage>(4096);

    let discovered_ctr = Arc::new(AtomicU64::new(0));
    let cached_ctr = Arc::new(AtomicU64::new(0));
    let indexed_ctr = Arc::new(AtomicU64::new(0));
    let errors_ctr = Arc::new(AtomicU64::new(0));

    // Scanner thread
    let scanner_roots = canon_roots.clone();
    let follow_symlinks = config.follow_symlinks;
    let skip_empty = config.skip_empty;
    let scanner_cancel = Arc::clone(cancel);
    let scanner_handle = thread::spawn(move || {
        stream_scan_directories(
            &scanner_roots,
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
        let disc = Arc::clone(&discovered_ctr);
        let cach = Arc::clone(&cached_ctr);
        let ind = Arc::clone(&indexed_ctr);
        let errs = Arc::clone(&errors_ctr);

        worker_handles.push(thread::spawn(move || {
            for entry in rx {
                if cancel_w.load(Ordering::Relaxed) {
                    break;
                }
                disc.fetch_add(1, Ordering::Relaxed);
                let path_str = entry.path.to_string_lossy().to_string();

                if let Some(&(cached_size, cached_mtime)) = cache.get(&path_str) {
                    if cached_size == entry.size && cached_mtime == entry.modified_time {
                        cach.fetch_add(1, Ordering::Relaxed);
                        if tx.send(DbMessage::TouchSeen(path_str)).is_err() {
                            break;
                        }
                        continue;
                    }
                }

                match inspect_file_header(&entry.path, entry.size) {
                    Ok(insp) => {
                        ind.fetch_add(1, Ordering::Relaxed);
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
                        errs.fetch_add(1, Ordering::Relaxed);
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
                    sync_counters(
                        status,
                        &discovered_ctr,
                        &cached_ctr,
                        &indexed_ctr,
                        &errors_ctr,
                    );
                }
            }
            DbMessage::Upsert(item) => {
                upsert_buf.push(item);
                if upsert_buf.len() >= batch_size {
                    db.batch_upsert_indexed(&upsert_buf, scan_id)?;
                    upsert_buf.clear();
                    sync_counters(
                        status,
                        &discovered_ctr,
                        &cached_ctr,
                        &indexed_ctr,
                        &errors_ctr,
                    );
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

    // Join scanner and workers
    let _ = scanner_handle.join();
    for h in worker_handles {
        let _ = h.join();
    }
    sync_counters(
        status,
        &discovered_ctr,
        &cached_ctr,
        &indexed_ctr,
        &errors_ctr,
    );

    if cancel.load(Ordering::Relaxed) {
        let snap = finalize_scan(&db, status, scan_id, "cancelled", 0, 0)?;
        return Ok(snap);
    }

    // 3. Prune files under scanned roots that were not seen in this scan
    {
        let mut s = status.lock().unwrap();
        s.phase = "pruning".to_string();
    }
    let stale_pruned = db.prune_unseen_for_roots(&root_strings, scan_id)?;

    // 4. Full-hash ONLY files that collide on (file_size, partial_hash) across the entire DB
    {
        let mut s = status.lock().unwrap();
        s.phase = "full_hashing".to_string();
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

        // Process in chunks of 500 so progress updates & SQLite commits happen incrementally
        for chunk in to_full_hash.chunks(500) {
            if cancel.load(Ordering::Relaxed) {
                let snap =
                    finalize_scan(&db, status, scan_id, "cancelled", total_full_hashed, stale_pruned)?;
                return Ok(snap);
            }

            let chunk_errs = AtomicU64::new(0);
            let hashed: Vec<(String, u128)> = pool.install(|| {
                chunk
                    .par_iter()
                    .filter_map(|(path_str, _)| {
                        if cancel.load(Ordering::Relaxed) {
                            return None;
                        }
                        match hash_file_streaming(std::path::Path::new(path_str)) {
                            Ok(h) => Some((path_str.clone(), h)),
                            Err(_) => {
                                chunk_errs.fetch_add(1, Ordering::Relaxed);
                                None
                            }
                        }
                    })
                    .collect()
            });

            errors_ctr.fetch_add(chunk_errs.load(Ordering::Relaxed), Ordering::Relaxed);
            total_full_hashed += hashed.len() as u64;
            db.batch_update_full_hashes(&hashed)?;

            {
                let mut s = status.lock().unwrap();
                s.files_full_hashed = total_full_hashed;
                s.errors = errors_ctr.load(Ordering::Relaxed);
            }
        }
    }

    let snap = finalize_scan(&db, status, scan_id, "completed", total_full_hashed, stale_pruned)?;
    Ok(snap)
}

fn sync_counters(
    status: &Arc<Mutex<ScanStatusSnapshot>>,
    discovered: &AtomicU64,
    cached: &AtomicU64,
    indexed: &AtomicU64,
    errors: &AtomicU64,
) {
    let mut s = status.lock().unwrap();
    s.files_discovered = discovered.load(Ordering::Relaxed);
    s.files_cached = cached.load(Ordering::Relaxed);
    s.files_indexed = indexed.load(Ordering::Relaxed);
    s.errors = errors.load(Ordering::Relaxed);
}

fn finalize_scan(
    db: &Database,
    status: &Arc<Mutex<ScanStatusSnapshot>>,
    scan_id: i64,
    final_state: &str,
    full_hashed: u64,
    stale_pruned: u64,
) -> Result<ScanStatusSnapshot> {
    let snap = {
        let mut s = status.lock().unwrap();
        s.running = false;
        s.phase = final_state.to_string();
        s.files_full_hashed = full_hashed;
        s.stale_pruned = stale_pruned;
        s.finished_at = Some(now_unix_secs());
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

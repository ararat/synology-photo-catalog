//! SQLite catalog & deduplication database tuned for Synology NAS (low RAM,
//! WAL mode, batched transactions, `scan_id` watermark pruning, and fast
//! exact + cross-format duplicate queries).

use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use xxhash_rust::xxh3::xxh3_128;

use crate::formats::{canonical_format_label, FormatCategory};
use crate::metadata::PhotoMetadata;
use crate::scanner::ScanEntry;

/// A fully inspected file ready to be upserted into SQLite.
#[derive(Debug, Clone)]
pub struct IndexedPhoto {
    pub entry: ScanEntry,
    pub metadata: PhotoMetadata,
    pub partial_hash: u128,
    pub full_hash: Option<u128>,
}

/// Serializable photo record returned by API & Web UI endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoRecord {
    pub id: i64,
    pub path: String,
    pub dir_path: String,
    pub file_name: String,
    pub stem: String,
    pub extension: String,
    pub format_label: String,
    pub format_category: FormatCategory,
    pub size: u64,
    pub modified_time: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub date_taken: Option<String>,
    pub year_taken: Option<i32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub iso: Option<u32>,
    pub aperture: Option<f64>,
    pub shutter_speed: Option<String>,
    pub focal_length_mm: Option<f64>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
}

/// A group of byte-for-byte identical files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExactDuplicateGroup {
    pub hash: String,
    pub size: u64,
    pub wasted_bytes: u64,
    pub file_count: usize,
    pub files: Vec<PhotoRecord>,
}

/// A group of files representing the same image in different formats (e.g. `JPG + CR2`, `JPG + PSD`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FormatDuplicateGroup {
    pub group_id: String,
    pub match_reason: String,
    pub formats: Vec<String>,
    pub format_pair: String,
    pub categories: Vec<String>,
    pub total_size: u64,
    pub file_count: usize,
    pub files: Vec<PhotoRecord>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct ExactDupFilter {
    pub path_contains: Option<String>,
    pub min_size: Option<u64>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExactDupPage {
    pub total_groups: usize,
    pub total_duplicate_files: usize,
    pub total_wasted_bytes: u64,
    pub groups: Vec<ExactDuplicateGroup>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct FormatDupFilter {
    pub path_contains: Option<String>,
    /// Filter by format or pair substring, e.g. `"PSD"`, `"RAW"`, `"JPG + PSD"`, `"CR2"`.
    pub format_filter: Option<String>,
    /// Filter by match reason: `"stem_and_exif"`, `"same_folder_stem"`, or `"exif_match"`.
    pub match_reason: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FormatDupPage {
    pub total_groups: usize,
    pub total_files: usize,
    pub total_size: u64,
    pub groups: Vec<FormatDuplicateGroup>,
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct CatalogFilter {
    pub q: Option<String>,
    pub category: Option<String>,
    pub extension: Option<String>,
    pub camera: Option<String>,
    pub year: Option<i32>,
    pub min_size: Option<u64>,
    pub sort: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogPage {
    pub total_matches: usize,
    pub photos: Vec<PhotoRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BucketCount {
    pub label: String,
    pub count: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogStats {
    pub total_files: u64,
    pub total_bytes: u64,
    pub files_with_exif: u64,
    pub files_hashed: u64,
    pub exact_duplicate_groups: u64,
    pub exact_duplicate_files: u64,
    pub exact_wasted_bytes: u64,
    pub format_duplicate_groups: u64,
    pub format_duplicate_files: u64,
    pub by_category: Vec<BucketCount>,
    pub by_extension: Vec<BucketCount>,
    pub by_year: Vec<BucketCount>,
    pub by_camera: Vec<BucketCount>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanHistoryRow {
    pub id: i64,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub status: String,
    pub roots: Vec<String>,
    pub files_scanned: u64,
    pub files_new_or_changed: u64,
    pub files_full_hashed: u64,
    pub stale_pruned: u64,
}

/// SQLite database wrapper.
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Open or create a SQLite catalog database tuned for low-RAM NAS workloads (writer).
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "cache_size", -16000)?; // 16 MB cap for 2 GB RAM NAS
        conn.pragma_update(None, "temp_store", "FILE")?; // spill big sorts to disk, never OOM
        conn.pragma_update(None, "mmap_size", 0i64)?; // let Linux page cache manage RAM
        conn.pragma_update(None, "journal_size_limit", 67_108_864i64)?; // 64 MB WAL cap
        conn.pragma_update(None, "wal_autocheckpoint", 1000)?; // checkpoint every ~4 MB
        conn.busy_timeout(std::time::Duration::from_secs(10))?;

        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    /// Open an existing catalog database in lightweight read-only mode for HTTP queries.
    /// Uses an 8 MB cache and `mmap_size = 0` so concurrent Web UI requests stay tiny in RAM.
    pub fn open_readonly(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Self::open(path);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.pragma_update(None, "query_only", true)?;
        conn.pragma_update(None, "cache_size", -8000)?; // 8 MB cap per HTTP worker
        conn.pragma_update(None, "temp_store", "FILE")?;
        conn.pragma_update(None, "mmap_size", 0i64)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(Self { conn })
    }

    /// Checkpoint and truncate the SQLite WAL file after a scan completes.
    pub fn checkpoint_wal(&self) {
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    /// Create an in-memory database for unit tests.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self { conn };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS scans (
                id INTEGER PRIMARY KEY,
                started_at INTEGER NOT NULL,
                finished_at INTEGER,
                status TEXT NOT NULL,
                roots TEXT NOT NULL,
                files_scanned INTEGER NOT NULL DEFAULT 0,
                files_new_or_changed INTEGER NOT NULL DEFAULT 0,
                files_full_hashed INTEGER NOT NULL DEFAULT 0,
                stale_pruned INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS images (
                id INTEGER PRIMARY KEY,
                path TEXT UNIQUE NOT NULL,
                root_path TEXT NOT NULL,
                dir_path TEXT NOT NULL,
                file_name TEXT NOT NULL,
                stem TEXT NOT NULL,
                extension TEXT NOT NULL,
                format_category TEXT NOT NULL,
                file_size INTEGER NOT NULL,
                modified_time INTEGER NOT NULL,
                last_seen_scan_id INTEGER NOT NULL DEFAULT 0,
                partial_hash BLOB,
                file_hash BLOB,
                width INTEGER,
                height INTEGER,
                orientation INTEGER,
                date_taken TEXT,
                year_taken INTEGER,
                camera_make TEXT,
                camera_model TEXT,
                lens_model TEXT,
                iso INTEGER,
                aperture REAL,
                shutter_speed TEXT,
                focal_length_mm REAL,
                gps_lat REAL,
                gps_lon REAL
            );

            CREATE INDEX IF NOT EXISTS idx_images_size ON images(file_size);
            CREATE INDEX IF NOT EXISTS idx_images_partial
                ON images(file_size, partial_hash) WHERE partial_hash IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_images_exact_dedup
                ON images(file_size, file_hash) WHERE file_hash IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_images_dir_stem ON images(dir_path, stem);
            CREATE INDEX IF NOT EXISTS idx_images_exif_match
                ON images(date_taken, camera_model) WHERE date_taken IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_images_root_scan
                ON images(root_path, last_seen_scan_id);
            CREATE INDEX IF NOT EXISTS idx_images_year ON images(year_taken);
            CREATE INDEX IF NOT EXISTS idx_images_camera ON images(camera_model);
            CREATE INDEX IF NOT EXISTS idx_images_category ON images(format_category);

            -- Move journal: every file move is recorded BEFORE it happens so it can be undone.
            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY,
                kind TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                finished_at INTEGER,
                status TEXT NOT NULL,
                moved INTEGER NOT NULL DEFAULT 0,
                summary TEXT,
                undone_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS moves (
                id INTEGER PRIMARY KEY,
                run_id INTEGER NOT NULL,
                src TEXT NOT NULL,
                dst TEXT NOT NULL,
                size INTEGER NOT NULL,
                reason TEXT NOT NULL,
                state TEXT NOT NULL,
                note TEXT,
                created_at INTEGER NOT NULL,
                undone_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS idx_moves_run ON moves(run_id, id);
            CREATE INDEX IF NOT EXISTS idx_moves_state ON moves(state);

            -- Current initial-sort plan (one row per photo under the sort sources).
            CREATE TABLE IF NOT EXISTS sort_plan (
                id INTEGER PRIMARY KEY,
                path TEXT UNIQUE NOT NULL,
                dest TEXT,
                action TEXT NOT NULL,
                rule TEXT,
                date_source TEXT,
                dup_of TEXT,
                size INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL DEFAULT 'planned',
                final_path TEXT,
                note TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_sort_plan_action ON sort_plan(action, status);

            -- Duplicate cleanup: one row per file in an exact-duplicate group.
            CREATE TABLE IF NOT EXISTS dup_plan (
                path TEXT PRIMARY KEY,
                group_hash TEXT NOT NULL,
                keep_path TEXT NOT NULL,
                bucket TEXT NOT NULL,
                size INTEGER NOT NULL,
                extension TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'UNVERIFIED',
                bytes_checked INTEGER NOT NULL DEFAULT 0,
                verified_at INTEGER,
                verified_mtime INTEGER,
                moved_to TEXT,
                note TEXT,
                classify_id INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_dup_plan_bucket ON dup_plan(bucket, status);
            CREATE INDEX IF NOT EXISTS idx_dup_plan_group ON dup_plan(group_hash);
            CREATE TABLE IF NOT EXISTS dup_keep_override (
                group_hash TEXT PRIMARY KEY,
                keep_path TEXT NOT NULL
            );

            -- AI (vision LLM) content labels.
            CREATE TABLE IF NOT EXISTS ai_labels (
                path TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                tags TEXT,
                description TEXT,
                model TEXT,
                labeled_at INTEGER NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    /// Raw connection access for the sorter, cleanup and journal modules.
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Keep the catalog in step after a file was moved inside the library.
    pub fn relocate_path(&self, old: &str, new: &str, new_root: Option<&str>) -> Result<()> {
        let np = Path::new(new);
        let dir = np.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let name = np.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let stem = crate::formats::normalized_stem(np);
        // A stale row may already sit at the new path (e.g. from an older scan): drop it first.
        self.conn.execute("DELETE FROM images WHERE path = ?1 AND path != ?2", params![new, old])?;
        self.conn.execute(
            "UPDATE images SET path = ?1, dir_path = ?2, file_name = ?3, stem = ?4,
                    root_path = COALESCE(?5, root_path)
             WHERE path = ?6",
            params![new, dir, name, stem, new_root, old],
        )?;
        self.conn.execute("DELETE FROM ai_labels WHERE path = ?1 AND path != ?2", params![new, old])?;
        self.conn.execute("UPDATE ai_labels SET path = ?1 WHERE path = ?2", params![new, old])?;
        Ok(())
    }

    /// Remove a file from the catalog (used when it is moved to the duplicates folder,
    /// which is never scanned, so it stops showing up as a duplicate).
    pub fn forget_path(&self, path: &str) -> Result<()> {
        self.conn.execute("DELETE FROM images WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Fetch one catalog record by exact path.
    pub fn get_photo_by_path(&self, path: &str) -> Result<Option<PhotoRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, path, dir_path, file_name, stem, extension, format_category,
                    file_size, modified_time, width, height, date_taken, year_taken,
                    camera_make, camera_model, lens_model, iso, aperture,
                    shutter_speed, focal_length_mm, gps_lat, gps_lon
             FROM images WHERE path = ?1",
        )?;
        let mut rows = stmt.query_map(params![path], photo_record_from_row)?;
        Ok(match rows.next() {
            Some(r) => Some(r?),
            None => None,
        })
    }

    /// EXIF orientation for thumbnail rotation.
    pub fn get_orientation(&self, path: &str) -> Option<u32> {
        self.conn
            .query_row("SELECT orientation FROM images WHERE path = ?1", params![path], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .ok()
            .flatten()
            .map(|v| v as u32)
    }

    /// Index (or re-index) specific files with a full hash, e.g. after an undo or for
    /// files that arrive in the incoming folder.
    pub fn index_files_now(&mut self, files: &[(PathBuf, PathBuf)]) -> Result<usize> {
        let mut rows = Vec::new();
        for (path, root) in files {
            let meta = match std::fs::symlink_metadata(path) {
                Ok(m) if m.is_file() => m,
                _ => continue,
            };
            let (extension, format_category) = match crate::formats::classify_path(path) {
                Some(x) => x,
                None => continue,
            };
            let insp = match crate::metadata::inspect_file_header(path, meta.len()) {
                Ok(i) => i,
                Err(_) => continue,
            };
            let full = match insp.full_hash {
                Some(h) => Some(h),
                None => crate::hasher::hash_file_streaming(path).ok(),
            };
            let entry = ScanEntry {
                path: path.clone(),
                root_path: root.clone(),
                dir_path: path.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
                file_name: path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
                stem: crate::formats::normalized_stem(path),
                extension,
                format_category,
                size: meta.len(),
                modified_time: crate::scanner::extract_modified_time_nanos(&meta),
            };
            rows.push(IndexedPhoto {
                entry,
                metadata: insp.metadata,
                partial_hash: insp.partial_hash,
                full_hash: full,
            });
        }
        let n = rows.len();
        // Keep last_seen_scan_id at the latest scan so the next prune does not drop them.
        let scan_id: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM scans", [], |r| r.get(0))
            .unwrap_or(0);
        self.batch_upsert_indexed(&rows, scan_id)?;
        Ok(n)
    }

    /// Record the start of a new scan and return its monotonic `scan_id`.
    pub fn start_scan_record(&self, roots: &[String]) -> Result<i64> {
        let now = now_unix_secs();
        let roots_json = serde_json::to_string(roots)?;
        self.conn.execute(
            "INSERT INTO scans (started_at, status, roots) VALUES (?1, 'running', ?2)",
            params![now, roots_json],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Update a scan record when it completes, cancels, or fails.
    pub fn finish_scan_record(
        &self,
        scan_id: i64,
        status: &str,
        files_scanned: u64,
        files_new_or_changed: u64,
        files_full_hashed: u64,
        stale_pruned: u64,
    ) -> Result<()> {
        let now = now_unix_secs();
        self.conn.execute(
            "UPDATE scans
             SET finished_at = ?1,
                 status = ?2,
                 files_scanned = ?3,
                 files_new_or_changed = ?4,
                 files_full_hashed = ?5,
                 stale_pruned = ?6
             WHERE id = ?7",
            params![
                now,
                status,
                files_scanned as i64,
                files_new_or_changed as i64,
                files_full_hashed as i64,
                stale_pruned as i64,
                scan_id
            ],
        )?;
        Ok(())
    }

    /// List recent scans ordered newest first.
    pub fn get_scan_history(&self, limit: usize) -> Result<Vec<ScanHistoryRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, started_at, finished_at, status, roots,
                    files_scanned, files_new_or_changed, files_full_hashed, stale_pruned
             FROM scans
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let roots_str: String = row.get(4)?;
            let roots: Vec<String> = serde_json::from_str(&roots_str).unwrap_or_default();
            Ok(ScanHistoryRow {
                id: row.get(0)?,
                started_at: row.get(1)?,
                finished_at: row.get(2)?,
                status: row.get(3)?,
                roots,
                files_scanned: row.get::<_, i64>(5)? as u64,
                files_new_or_changed: row.get::<_, i64>(6)? as u64,
                files_full_hashed: row.get::<_, i64>(7)? as u64,
                stale_pruned: row.get::<_, i64>(8)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Preload `(xxh3_128(path) -> (file_size, modified_time))` for the target roots
    /// so workers skip unchanged files in RAM using ~32 bytes/row instead of full heap Strings.
    pub fn load_cache_map_for_roots(&self, roots: &[String]) -> Result<HashMap<u128, (u64, i64)>> {
        let mut map = HashMap::new();
        if roots.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT path, file_size, modified_time FROM images")?;
            let rows = stmt.query_map([], |row| {
                let path: String = row.get(0)?;
                let size: i64 = row.get(1)?;
                let mtime: i64 = row.get(2)?;
                Ok((xxh3_128(path.as_bytes()), (size as u64, mtime)))
            })?;
            for r in rows {
                let (k, v) = r?;
                map.insert(k, v);
            }
        } else {
            let placeholders = vec!["?"; roots.len()].join(", ");
            let sql = format!(
                "SELECT path, file_size, modified_time FROM images WHERE root_path IN ({})",
                placeholders
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params_vec: Vec<rusqlite::types::Value> =
                roots.iter().map(|r| r.clone().into()).collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |row| {
                let path: String = row.get(0)?;
                let size: i64 = row.get(1)?;
                let mtime: i64 = row.get(2)?;
                Ok((xxh3_128(path.as_bytes()), (size as u64, mtime)))
            })?;
            for r in rows {
                let (k, v) = r?;
                map.insert(k, v);
            }
        }
        Ok(map)
    }

    /// Preload `(xxh3_128(path) -> (file_size, modified_time))` across the entire DB.
    pub fn load_cache_map(&self) -> Result<HashMap<u128, (u64, i64)>> {
        self.load_cache_map_for_roots(&[])
    }

    /// Stamp `last_seen_scan_id` on unchanged files in a single transaction.
    pub fn batch_touch_seen(&mut self, paths: &[String], scan_id: i64) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("UPDATE images SET last_seen_scan_id = ?1 WHERE path = ?2")?;
            for path in paths {
                stmt.execute(params![scan_id, path])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Batch upsert newly discovered or modified files with their EXIF, dimensions, and hashes.
    pub fn batch_upsert_indexed(&mut self, rows: &[IndexedPhoto], scan_id: i64) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO images (
                    path, root_path, dir_path, file_name, stem, extension, format_category,
                    file_size, modified_time, last_seen_scan_id,
                    partial_hash, file_hash,
                    width, height, orientation,
                    date_taken, year_taken, camera_make, camera_model, lens_model,
                    iso, aperture, shutter_speed, focal_length_mm, gps_lat, gps_lon
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10,
                    ?11, ?12,
                    ?13, ?14, ?15,
                    ?16, ?17, ?18, ?19, ?20,
                    ?21, ?22, ?23, ?24, ?25, ?26
                 )
                 ON CONFLICT(path) DO UPDATE SET
                    root_path = excluded.root_path,
                    dir_path = excluded.dir_path,
                    file_name = excluded.file_name,
                    stem = excluded.stem,
                    extension = excluded.extension,
                    format_category = excluded.format_category,
                    file_size = excluded.file_size,
                    modified_time = excluded.modified_time,
                    last_seen_scan_id = excluded.last_seen_scan_id,
                    partial_hash = excluded.partial_hash,
                    file_hash = excluded.file_hash,
                    width = excluded.width,
                    height = excluded.height,
                    orientation = excluded.orientation,
                    date_taken = excluded.date_taken,
                    year_taken = excluded.year_taken,
                    camera_make = excluded.camera_make,
                    camera_model = excluded.camera_model,
                    lens_model = excluded.lens_model,
                    iso = excluded.iso,
                    aperture = excluded.aperture,
                    shutter_speed = excluded.shutter_speed,
                    focal_length_mm = excluded.focal_length_mm,
                    gps_lat = excluded.gps_lat,
                    gps_lon = excluded.gps_lon",
            )?;

            for item in rows {
                let partial_bytes = item.partial_hash.to_le_bytes();
                let full_bytes = item.full_hash.map(|h| h.to_le_bytes());
                let m = &item.metadata;

                stmt.execute(params![
                    item.entry.path.to_string_lossy().as_ref(),
                    item.entry.root_path.to_string_lossy().as_ref(),
                    &item.entry.dir_path,
                    &item.entry.file_name,
                    &item.entry.stem,
                    &item.entry.extension,
                    item.entry.format_category.as_str(),
                    item.entry.size as i64,
                    item.entry.modified_time,
                    scan_id,
                    partial_bytes.as_slice(),
                    full_bytes.as_ref().map(|b| b.as_slice()),
                    m.width.map(|v| v as i64),
                    m.height.map(|v| v as i64),
                    m.orientation.map(|v| v as i64),
                    m.date_taken.as_deref(),
                    m.year_taken,
                    m.camera_make.as_deref(),
                    m.camera_model.as_deref(),
                    m.lens_model.as_deref(),
                    m.iso.map(|v| v as i64),
                    m.aperture,
                    m.shutter_speed.as_deref(),
                    m.focal_length_mm,
                    m.gps_lat,
                    m.gps_lon,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete rows under `roots` that were not seen in `scan_id` (zero filesystem `stat` calls).
    pub fn prune_unseen_for_roots(&mut self, roots: &[String], scan_id: i64) -> Result<u64> {
        let mut total_deleted = 0u64;
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "DELETE FROM images WHERE root_path = ?1 AND last_seen_scan_id != ?2",
            )?;
            for root in roots {
                let deleted = stmt.execute(params![root, scan_id])?;
                total_deleted += deleted as u64;
            }
        }
        tx.commit()?;
        Ok(total_deleted)
    }

    /// Return all files lacking a full `file_hash` whose `(file_size, partial_hash)`
    /// collides with at least one other file in the entire database.
    pub fn get_files_needing_full_hash(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT i.path, i.file_size
             FROM images i
             INNER JOIN (
                 SELECT file_size, partial_hash
                 FROM images
                 WHERE partial_hash IS NOT NULL
                 GROUP BY file_size, partial_hash
                 HAVING COUNT(*) > 1
             ) c ON i.file_size = c.file_size AND i.partial_hash = c.partial_hash
             WHERE i.file_hash IS NULL
             ORDER BY i.dir_path, i.file_name",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Persist full `xxHash3-128` digests in a single transaction.
    pub fn batch_update_full_hashes(&mut self, updates: &[(String, u128)]) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare("UPDATE images SET file_hash = ?1 WHERE path = ?2")?;
            for (path, hash) in updates {
                let bytes = hash.to_le_bytes();
                stmt.execute(params![bytes.as_slice(), path])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Query paginated exact byte-for-byte duplicate groups.
    ///
    /// Computes totals and paginates `(file_size, file_hash)` keys directly in SQL,
    /// then hydrates full `PhotoRecord` rows ONLY for the groups on the requested page
    /// so browsing 100k+ duplicate files uses minimal RAM.
    pub fn query_exact_duplicates(&self, filter: &ExactDupFilter) -> Result<ExactDupPage> {
        let mut where_parts = vec!["file_hash IS NOT NULL".to_string()];
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(min_size) = filter.min_size {
            where_parts.push("file_size >= ?".to_string());
            bind_vals.push((min_size as i64).into());
        }
        let where_sql = where_parts.join(" AND ");

        let path_needle = filter
            .path_contains
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        let having_sql = if let Some(ref needle) = path_needle {
            bind_vals.push(format!("%{}%", needle).into());
            "HAVING COUNT(*) > 1 AND MAX(CASE WHEN LOWER(path) LIKE ? THEN 1 ELSE 0 END) = 1"
        } else {
            "HAVING COUNT(*) > 1"
        };

        // 1. Summary totals in a single lightweight SQL aggregate
        let summary_sql = format!(
            "SELECT COUNT(*), COALESCE(SUM(cnt), 0), COALESCE(SUM(file_size * (cnt - 1)), 0)
             FROM (
                 SELECT file_size, COUNT(*) AS cnt
                 FROM images
                 WHERE {where_sql}
                 GROUP BY file_size, file_hash
                 {having_sql}
             )"
        );
        let (total_groups, total_duplicate_files, total_wasted_bytes): (i64, i64, i64) =
            self.conn.query_row(
                &summary_sql,
                rusqlite::params_from_iter(bind_vals.iter()),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;

        let offset = filter.offset.unwrap_or(0);
        let limit = filter.limit.unwrap_or(100);
        if limit == 0 || total_groups == 0 {
            return Ok(ExactDupPage {
                total_groups: total_groups as usize,
                total_duplicate_files: total_duplicate_files as usize,
                total_wasted_bytes: total_wasted_bytes as u64,
                groups: Vec::new(),
            });
        }

        // 2. Paginate ONLY the group keys in SQL
        let page_keys_sql = format!(
            "SELECT file_size, file_hash
             FROM images
             WHERE {where_sql}
             GROUP BY file_size, file_hash
             {having_sql}
             ORDER BY (file_size * (COUNT(*) - 1)) DESC, file_size DESC, MIN(path) ASC
             LIMIT ? OFFSET ?"
        );
        let mut key_binds = bind_vals;
        let sql_limit: i64 = if limit == usize::MAX {
            -1
        } else {
            limit.min(i64::MAX as usize) as i64
        };
        key_binds.push(sql_limit.into());
        key_binds.push((offset.min(i64::MAX as usize) as i64).into());

        let mut key_stmt = self.conn.prepare(&page_keys_sql)?;
        let keys: Vec<(i64, Vec<u8>)> = key_stmt
            .query_map(rusqlite::params_from_iter(key_binds.iter()), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        // 3. Hydrate full PhotoRecord rows ONLY for the selected page's groups
        let mut file_stmt = self.conn.prepare(
            "SELECT id, path, dir_path, file_name, stem, extension, format_category,
                    file_size, modified_time, width, height, date_taken, year_taken,
                    camera_make, camera_model, lens_model, iso, aperture,
                    shutter_speed, focal_length_mm, gps_lat, gps_lon
             FROM images
             WHERE file_size = ?1 AND file_hash = ?2
             ORDER BY path ASC",
        )?;

        let mut groups = Vec::with_capacity(keys.len());
        for (size_i64, hash_bytes) in keys {
            if hash_bytes.len() != 16 {
                continue;
            }
            let hash = u128::from_le_bytes(hash_bytes.as_slice().try_into().unwrap());
            let mut files: Vec<PhotoRecord> = file_stmt
                .query_map(params![size_i64, hash_bytes.as_slice()], photo_record_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            push_exact_group(&mut groups, size_i64 as u64, hash, &mut files);
        }

        Ok(ExactDupPage {
            total_groups: total_groups as usize,
            total_duplicate_files: total_duplicate_files as usize,
            total_wasted_bytes: total_wasted_bytes as u64,
            groups,
        })
    }

    /// Query **Format Duplicates**: files representing the same image in different
    /// formats (e.g., `JPG + CR2`, `JPG + PSD`, `CR2 + PSD`).
    ///
    /// Runs Union-Find over lightweight `(id, format, category, size)` nodes and
    /// hydrates full `PhotoRecord` rows ONLY for the paginated page (0 rows when
    /// `limit == Some(0)` in `get_stats()`), reducing RAM usage by >10x.
    pub fn query_format_duplicates(&self, filter: &FormatDupFilter) -> Result<FormatDupPage> {
        struct LiteNode {
            format_label: String,
            format_category: FormatCategory,
            size: u64,
            path_lower: Option<String>,
        }

        let path_needle = filter
            .path_contains
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());
        let need_path = path_needle.is_some();

        let mut by_id: HashMap<i64, LiteNode> = HashMap::new();
        let mut stem_groups: Vec<Vec<i64>> = Vec::new();
        {
            let sql = if need_path {
                "SELECT i.id, i.dir_path, i.stem, i.extension, i.format_category, i.file_size, i.path
                 FROM images i
                 INNER JOIN (
                     SELECT dir_path, stem
                     FROM images
                     WHERE stem != ''
                     GROUP BY dir_path, stem
                     HAVING COUNT(*) > 1
                 ) s ON i.dir_path = s.dir_path AND i.stem = s.stem
                 ORDER BY i.dir_path, i.stem, i.id"
            } else {
                "SELECT i.id, i.dir_path, i.stem, i.extension, i.format_category, i.file_size, ''
                 FROM images i
                 INNER JOIN (
                     SELECT dir_path, stem
                     FROM images
                     WHERE stem != ''
                     GROUP BY dir_path, stem
                     HAVING COUNT(*) > 1
                 ) s ON i.dir_path = s.dir_path AND i.stem = s.stem
                 ORDER BY i.dir_path, i.stem, i.id"
            };
            let mut stmt = self.conn.prepare(sql)?;
            let mut cur_key: Option<(String, String)> = None;
            let mut cur_ids: Vec<i64> = Vec::new();

            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let dir: String = row.get(1)?;
                let stem: String = row.get(2)?;
                let ext: String = row.get(3)?;
                let cat: String = row.get(4)?;
                let size: i64 = row.get(5)?;
                let path: String = row.get(6)?;
                Ok((id, dir, stem, ext, cat, size as u64, path))
            })?;
            for row in rows {
                let (id, dir, stem, ext, cat, size, path) = row?;
                by_id.entry(id).or_insert_with(|| LiteNode {
                    format_label: canonical_format_label(&ext),
                    format_category: FormatCategory::from_db_str(&cat),
                    size,
                    path_lower: if need_path {
                        Some(path.to_lowercase())
                    } else {
                        None
                    },
                });
                let key = (dir, stem);
                match &cur_key {
                    Some(k) if *k == key => cur_ids.push(id),
                    _ => {
                        if cur_ids.len() > 1 {
                            stem_groups.push(std::mem::take(&mut cur_ids));
                        }
                        cur_ids = vec![id];
                        cur_key = Some(key);
                    }
                }
            }
            if cur_ids.len() > 1 {
                stem_groups.push(cur_ids);
            }
        }

        let mut exif_groups: Vec<Vec<i64>> = Vec::new();
        {
            let sql = if need_path {
                "SELECT i.id, i.date_taken, i.camera_model, i.extension, i.format_category, i.file_size, i.path
                 FROM images i
                 INNER JOIN (
                     SELECT date_taken, camera_model
                     FROM images
                     WHERE date_taken IS NOT NULL AND date_taken != ''
                       AND camera_model IS NOT NULL AND camera_model != ''
                     GROUP BY date_taken, camera_model
                     HAVING COUNT(*) > 1
                 ) e ON i.date_taken = e.date_taken AND i.camera_model = e.camera_model
                 ORDER BY i.date_taken, i.camera_model, i.id"
            } else {
                "SELECT i.id, i.date_taken, i.camera_model, i.extension, i.format_category, i.file_size, ''
                 FROM images i
                 INNER JOIN (
                     SELECT date_taken, camera_model
                     FROM images
                     WHERE date_taken IS NOT NULL AND date_taken != ''
                       AND camera_model IS NOT NULL AND camera_model != ''
                     GROUP BY date_taken, camera_model
                     HAVING COUNT(*) > 1
                 ) e ON i.date_taken = e.date_taken AND i.camera_model = e.camera_model
                 ORDER BY i.date_taken, i.camera_model, i.id"
            };
            let mut stmt = self.conn.prepare(sql)?;
            let mut cur_key: Option<(String, String)> = None;
            let mut cur_ids: Vec<i64> = Vec::new();

            let rows = stmt.query_map([], |row| {
                let id: i64 = row.get(0)?;
                let dt: String = row.get(1)?;
                let cam: String = row.get(2)?;
                let ext: String = row.get(3)?;
                let cat: String = row.get(4)?;
                let size: i64 = row.get(5)?;
                let path: String = row.get(6)?;
                Ok((id, dt, cam, ext, cat, size as u64, path))
            })?;
            for row in rows {
                let (id, dt, cam, ext, cat, size, path) = row?;
                by_id.entry(id).or_insert_with(|| LiteNode {
                    format_label: canonical_format_label(&ext),
                    format_category: FormatCategory::from_db_str(&cat),
                    size,
                    path_lower: if need_path {
                        Some(path.to_lowercase())
                    } else {
                        None
                    },
                });
                let key = (dt, cam);
                match &cur_key {
                    Some(k) if *k == key => cur_ids.push(id),
                    _ => {
                        if cur_ids.len() > 1 {
                            exif_groups.push(std::mem::take(&mut cur_ids));
                        }
                        cur_ids = vec![id];
                        cur_key = Some(key);
                    }
                }
            }
            if cur_ids.len() > 1 {
                exif_groups.push(cur_ids);
            }
        }

        // Merge overlapping stem & EXIF groups via Union-Find
        let mut parent: HashMap<i64, i64> = by_id.keys().map(|&id| (id, id)).collect();
        let mut has_stem_edge: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let mut has_exif_edge: std::collections::HashSet<i64> = std::collections::HashSet::new();

        for group in &stem_groups {
            let first = group[0];
            for &id in group {
                uf_union(&mut parent, first, id);
                has_stem_edge.insert(id);
            }
        }
        for group in &exif_groups {
            let first = group[0];
            for &id in group {
                uf_union(&mut parent, first, id);
                has_exif_edge.insert(id);
            }
        }
        drop(stem_groups);
        drop(exif_groups);

        let mut components: HashMap<i64, Vec<i64>> = HashMap::new();
        for &id in by_id.keys() {
            let root = uf_find(&mut parent, id);
            components.entry(root).or_default().push(id);
        }
        drop(parent);

        let fmt_needle = filter
            .format_filter
            .as_ref()
            .map(|s| s.trim().to_uppercase())
            .filter(|s| !s.is_empty());
        let reason_needle = filter
            .match_reason
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty());

        struct LiteGroup {
            ids: Vec<i64>,
            min_id: i64,
            match_reason: &'static str,
            formats: Vec<String>,
            format_pair: String,
            categories: Vec<String>,
            total_size: u64,
        }

        let mut matching: Vec<LiteGroup> = Vec::new();
        for (_, mut ids) in components {
            if ids.len() < 2 {
                continue;
            }
            let mut formats_set: BTreeSet<String> = BTreeSet::new();
            let mut cats_set: BTreeSet<String> = BTreeSet::new();
            let mut total_size = 0u64;
            let mut path_ok = path_needle.is_none();

            for &id in &ids {
                if let Some(node) = by_id.get(&id) {
                    formats_set.insert(node.format_label.clone());
                    cats_set.insert(node.format_category.as_str().to_string());
                    total_size += node.size;
                    if !path_ok {
                        if let (Some(ref needle), Some(ref pl)) = (&path_needle, &node.path_lower) {
                            if pl.contains(needle) {
                                path_ok = true;
                            }
                        }
                    }
                }
            }
            if formats_set.len() < 2 || !path_ok {
                continue;
            }

            let stem_matched = ids.iter().any(|id| has_stem_edge.contains(id));
            let exif_matched = ids.iter().any(|id| has_exif_edge.contains(id));
            let match_reason = match (stem_matched, exif_matched) {
                (true, true) => "stem_and_exif",
                (true, false) => "same_folder_stem",
                (false, true) => "exif_match",
                (false, false) => "same_folder_stem",
            };
            if let Some(ref reason) = reason_needle {
                if match_reason != *reason {
                    continue;
                }
            }

            let formats: Vec<String> = formats_set.into_iter().collect();
            let format_pair = formats.join(" + ");
            let categories: Vec<String> = cats_set.into_iter().collect();

            if let Some(ref needle) = fmt_needle {
                let matches_pair = format_pair.to_uppercase().contains(needle);
                let matches_cat = match needle.as_str() {
                    "JPG+RAW" | "RAW" => {
                        categories.iter().any(|c| c == "raw")
                            && (needle == "RAW" || formats.iter().any(|f| f == "JPG"))
                    }
                    "JPG+PSD" | "PSD" => {
                        categories.iter().any(|c| c == "project")
                            && (needle == "PSD" || formats.iter().any(|f| f == "JPG"))
                    }
                    _ => false,
                };
                if !matches_pair && !matches_cat {
                    continue;
                }
            }

            ids.sort_unstable();
            let min_id = ids[0];
            matching.push(LiteGroup {
                ids,
                min_id,
                match_reason,
                formats,
                format_pair,
                categories,
                total_size,
            });
        }
        drop(by_id);
        drop(has_stem_edge);
        drop(has_exif_edge);

        let total_groups = matching.len();
        let total_files: usize = matching.iter().map(|g| g.ids.len()).sum();
        let total_size: u64 = matching.iter().map(|g| g.total_size).sum();

        let offset = filter.offset.unwrap_or(0);
        let limit = filter.limit.unwrap_or(100);
        if limit == 0 || matching.is_empty() {
            return Ok(FormatDupPage {
                total_groups,
                total_files,
                total_size,
                groups: Vec::new(),
            });
        }

        matching.sort_by(|a, b| {
            b.total_size
                .cmp(&a.total_size)
                .then_with(|| a.min_id.cmp(&b.min_id))
        });

        let page_slice: Vec<LiteGroup> = matching.into_iter().skip(offset).take(limit).collect();

        // Hydrate full PhotoRecord rows ONLY for the groups on this page
        let mut id_stmt = self.conn.prepare(
            "SELECT id, path, dir_path, file_name, stem, extension, format_category,
                    file_size, modified_time, width, height, date_taken, year_taken,
                    camera_make, camera_model, lens_model, iso, aperture,
                    shutter_speed, focal_length_mm, gps_lat, gps_lon
             FROM images
             WHERE id = ?1",
        )?;

        let mut groups = Vec::with_capacity(page_slice.len());
        for lg in page_slice {
            let mut files = Vec::with_capacity(lg.ids.len());
            for id in lg.ids {
                if let Ok(rec) = id_stmt.query_row(params![id], photo_record_from_row) {
                    files.push(rec);
                }
            }
            if files.len() < 2 {
                continue;
            }
            files.sort_by(|a, b| {
                a.format_label
                    .cmp(&b.format_label)
                    .then_with(|| a.path.cmp(&b.path))
            });
            let file_count = files.len();
            let group_id = format!("fmt-{}", files[0].id);
            groups.push(FormatDuplicateGroup {
                group_id,
                match_reason: lg.match_reason.to_string(),
                formats: lg.formats,
                format_pair: lg.format_pair,
                categories: lg.categories,
                total_size: lg.total_size,
                file_count,
                files,
            });
        }

        Ok(FormatDupPage {
            total_groups,
            total_files,
            total_size,
            groups,
        })
    }

    /// Search, filter, and sort the full photo catalog.
    pub fn query_photos(&self, filter: &CatalogFilter) -> Result<CatalogPage> {
        let mut clauses: Vec<String> = Vec::new();
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(q) = filter.q.as_ref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let pattern = format!("%{}%", q);
            clauses.push("(path LIKE ? OR camera_model LIKE ? OR lens_model LIKE ?)".to_string());
            bind_values.push(pattern.clone().into());
            bind_values.push(pattern.clone().into());
            bind_values.push(pattern.into());
        }
        if let Some(cat) = filter
            .category
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
        {
            clauses.push("format_category = ?".to_string());
            bind_values.push(cat.into());
        }
        if let Some(ext) = filter
            .extension
            .as_ref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
        {
            clauses.push("extension = ?".to_string());
            bind_values.push(ext.into());
        }
        if let Some(cam) = filter
            .camera
            .as_ref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            clauses.push("camera_model LIKE ?".to_string());
            bind_values.push(format!("%{}%", cam).into());
        }
        if let Some(year) = filter.year {
            clauses.push("year_taken = ?".to_string());
            bind_values.push((year as i64).into());
        }
        if let Some(min_size) = filter.min_size {
            clauses.push("file_size >= ?".to_string());
            bind_values.push((min_size as i64).into());
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let order_sql = match filter.sort.as_deref() {
            Some("size_desc") => "ORDER BY file_size DESC, path ASC",
            Some("size_asc") => "ORDER BY file_size ASC, path ASC",
            Some("date_desc") => "ORDER BY date_taken DESC NULLS LAST, path ASC",
            Some("date_asc") => "ORDER BY date_taken ASC NULLS LAST, path ASC",
            _ => "ORDER BY path ASC",
        };

        let count_sql = format!("SELECT COUNT(*) FROM images {}", where_sql);
        let total_matches: i64 = self.conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(bind_values.iter()),
            |row| row.get(0),
        )?;

        let limit = filter.limit.unwrap_or(100) as i64;
        let offset = filter.offset.unwrap_or(0) as i64;

        let select_sql = format!(
            "SELECT id, path, dir_path, file_name, stem, extension, format_category,
                    file_size, modified_time, width, height, date_taken, year_taken,
                    camera_make, camera_model, lens_model, iso, aperture,
                    shutter_speed, focal_length_mm, gps_lat, gps_lon
             FROM images {} {} LIMIT ? OFFSET ?",
            where_sql, order_sql
        );

        let mut query_vals = bind_values;
        query_vals.push(limit.into());
        query_vals.push(offset.into());

        let mut stmt = self.conn.prepare(&select_sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(query_vals.iter()),
            photo_record_from_row,
        )?;
        let mut photos = Vec::new();
        for r in rows {
            photos.push(r?);
        }

        Ok(CatalogPage {
            total_matches: total_matches as usize,
            photos,
        })
    }

    /// Fetch full catalog statistics including breakdowns by category, extension, year, and camera.
    pub fn get_stats(&self) -> Result<CatalogStats> {
        let (total_files, total_bytes, files_with_exif, files_hashed): (i64, i64, i64, i64) =
            self.conn.query_row(
                "SELECT COUNT(*),
                        COALESCE(SUM(file_size), 0),
                        SUM(CASE WHEN date_taken IS NOT NULL OR camera_model IS NOT NULL THEN 1 ELSE 0 END),
                        SUM(CASE WHEN file_hash IS NOT NULL THEN 1 ELSE 0 END)
                 FROM images",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    ))
                },
            )?;

        let (exact_groups, exact_files, exact_wasted): (i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(cnt), 0),
                    COALESCE(SUM(file_size * (cnt - 1)), 0)
             FROM (
                 SELECT file_size, COUNT(*) AS cnt
                 FROM images
                 WHERE file_hash IS NOT NULL
                 GROUP BY file_size, file_hash
                 HAVING COUNT(*) > 1
             )",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        let fmt_summary = self.query_format_duplicates(&FormatDupFilter {
            limit: Some(0),
            ..Default::default()
        })?;

        let by_category = self.query_buckets(
            "SELECT format_category, COUNT(*), COALESCE(SUM(file_size), 0)
             FROM images GROUP BY format_category ORDER BY COUNT(*) DESC",
        )?;
        let by_extension = self.query_buckets(
            "SELECT UPPER(extension), COUNT(*), COALESCE(SUM(file_size), 0)
             FROM images GROUP BY UPPER(extension) ORDER BY COUNT(*) DESC LIMIT 20",
        )?;
        let by_year = self.query_buckets(
            "SELECT COALESCE(CAST(year_taken AS TEXT), 'Unknown'), COUNT(*), COALESCE(SUM(file_size), 0)
             FROM images GROUP BY year_taken ORDER BY year_taken DESC NULLS LAST LIMIT 25",
        )?;
        let by_camera = self.query_buckets(
            "SELECT COALESCE(camera_model, 'Unknown'), COUNT(*), COALESCE(SUM(file_size), 0)
             FROM images GROUP BY camera_model ORDER BY COUNT(*) DESC LIMIT 20",
        )?;

        Ok(CatalogStats {
            total_files: total_files as u64,
            total_bytes: total_bytes as u64,
            files_with_exif: files_with_exif as u64,
            files_hashed: files_hashed as u64,
            exact_duplicate_groups: exact_groups as u64,
            exact_duplicate_files: exact_files as u64,
            exact_wasted_bytes: exact_wasted as u64,
            format_duplicate_groups: fmt_summary.total_groups as u64,
            format_duplicate_files: fmt_summary.total_files as u64,
            by_category,
            by_extension,
            by_year,
            by_camera,
        })
    }

    fn query_buckets(&self, sql: &str) -> Result<Vec<BucketCount>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(BucketCount {
                label: row.get(0)?,
                count: row.get::<_, i64>(1)? as u64,
                total_bytes: row.get::<_, i64>(2)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Clear all indexed images and scan history.
    pub fn clear(&self) -> Result<()> {
        self.conn.execute_batch("DELETE FROM images; DELETE FROM scans;")?;
        Ok(())
    }
}

fn push_exact_group(
    out: &mut Vec<ExactDuplicateGroup>,
    size: u64,
    hash: u128,
    files: &mut Vec<PhotoRecord>,
) {
    if files.len() > 1 {
        let taken = std::mem::take(files);
        let file_count = taken.len();
        let wasted_bytes = size * (file_count as u64 - 1);
        out.push(ExactDuplicateGroup {
            hash: format!("{:032x}", hash),
            size,
            wasted_bytes,
            file_count,
            files: taken,
        });
    } else {
        files.clear();
    }
}

fn photo_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PhotoRecord> {
    let ext: String = row.get(5)?;
    let cat_str: String = row.get(6)?;
    Ok(PhotoRecord {
        id: row.get(0)?,
        path: row.get(1)?,
        dir_path: row.get(2)?,
        file_name: row.get(3)?,
        stem: row.get(4)?,
        format_label: canonical_format_label(&ext),
        extension: ext,
        format_category: FormatCategory::from_db_str(&cat_str),
        size: row.get::<_, i64>(7)? as u64,
        modified_time: row.get(8)?,
        width: row.get::<_, Option<i64>>(9)?.map(|v| v as u32),
        height: row.get::<_, Option<i64>>(10)?.map(|v| v as u32),
        date_taken: row.get(11)?,
        year_taken: row.get(12)?,
        camera_make: row.get(13)?,
        camera_model: row.get(14)?,
        lens_model: row.get(15)?,
        iso: row.get::<_, Option<i64>>(16)?.map(|v| v as u32),
        aperture: row.get(17)?,
        shutter_speed: row.get(18)?,
        focal_length_mm: row.get(19)?,
        gps_lat: row.get(20)?,
        gps_lon: row.get(21)?,
    })
}

fn uf_find(parent: &mut HashMap<i64, i64>, x: i64) -> i64 {
    let p = parent[&x];
    if p != x {
        let root = uf_find(parent, p);
        parent.insert(x, root);
        root
    } else {
        x
    }
}

fn uf_union(parent: &mut HashMap<i64, i64>, a: i64, b: i64) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        parent.insert(rb, ra);
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

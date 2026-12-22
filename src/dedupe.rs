//! Duplicate cleanup: classify exact-duplicate groups against the user's
//! "originals" folders/patterns, verify every candidate byte-for-byte against its
//! keeper (the Rust port of `validate_duplicates.py`), then move verified
//! duplicates into a single duplicates folder through the undoable journal.
//! Nothing is ever deleted.
//!
//! Buckets (every file of every group gets a row, so everything is filterable):
//! * `keep`      the copy that stays (first match of the originals patterns, or the
//!   user's manual choice);
//! * `remove`    a duplicate outside the originals while a keeper exists -> moved after
//!   verification;
//! * `choose`    no copy is inside the originals, or an extra copy is inside them -> needs
//!   a manual "keep this one" decision in the UI;
//! * `protected` matches a protected pattern -> never moved.

use anyhow::Result;
use rayon::prelude::*;
use rusqlite::params;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::database::Database;
use crate::jobs::{now_secs, JobCtx};
use crate::journal::{self, CatalogUpdate, Mover};
use crate::paths::{compare_files, matches_any, CompareResult};
use crate::settings::Settings;

pub const VERIFIED: &str = "VERIFIED_100_IDENTICAL";

/// Recompute buckets for every exact-duplicate group. Keeps earlier verification
/// results when a file's keeper did not change.
pub fn classify(db_path: &Path, s: &Settings, ctx: &JobCtx) -> Result<serde_json::Value> {
    let originals = &s.dedupe.originals_patterns;
    let protected = &s.dedupe.protected_patterns;
    let mut db = Database::open(db_path)?;
    ctx.set_phase("classifying duplicate groups");
    let overrides: std::collections::HashMap<String, String> = {
        let mut stmt = db.conn().prepare("SELECT group_hash, keep_path FROM dup_keep_override")?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        it.collect::<rusqlite::Result<_>>()?
    };
    let classify_id = now_secs();
    let reader = Database::open(db_path)?;
    let mut stmt = reader.conn().prepare(
        "SELECT i.path, i.file_size, i.file_hash, i.extension
         FROM images i
         JOIN (SELECT file_size, file_hash FROM images WHERE file_hash IS NOT NULL
               GROUP BY file_size, file_hash HAVING COUNT(*) > 1) g
           ON g.file_size = i.file_size AND g.file_hash = i.file_hash
         ORDER BY i.file_size, i.file_hash, i.path",
    )?;
    let mut rows = stmt.query([])?;
    let tx = db.conn_mut().transaction()?;
    let mut counts = std::collections::BTreeMap::<String, u64>::new();
    {
        let mut up = tx.prepare(
            "INSERT INTO dup_plan (path, group_hash, keep_path, bucket, size, extension, status, classify_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'UNVERIFIED', ?7)
             ON CONFLICT(path) DO UPDATE SET
                group_hash = excluded.group_hash,
                bucket = excluded.bucket,
                size = excluded.size,
                extension = excluded.extension,
                classify_id = excluded.classify_id,
                status = CASE WHEN dup_plan.keep_path = excluded.keep_path AND dup_plan.status != 'MOVED'
                              THEN dup_plan.status ELSE 'UNVERIFIED' END,
                bytes_checked = CASE WHEN dup_plan.keep_path = excluded.keep_path THEN dup_plan.bytes_checked ELSE 0 END,
                moved_to = NULL,
                keep_path = excluded.keep_path",
        )?;
        let mut group: Vec<(String, i64, String)> = Vec::new();
        let mut group_key: Option<(i64, Vec<u8>)> = None;
        let mut flush = |group: &mut Vec<(String, i64, String)>, key: &(i64, Vec<u8>)| -> Result<()> {
            if group.len() < 2 {
                group.clear();
                return Ok(());
            }
            let hash_hex: String = key.1.iter().rev().map(|b| format!("{:02x}", b)).collect();
            let gid = format!("{}-{}", key.0, hash_hex);
            let in_orig: Vec<&String> = group.iter().map(|g| &g.0).filter(|p| matches_any(originals, p)).collect();
            let manual = overrides.get(&gid).filter(|k| group.iter().any(|g| &g.0 == *k));
            let keeper: Option<String> = manual.cloned().or_else(|| in_orig.first().map(|s| s.to_string()));
            let suggested = keeper.clone().unwrap_or_else(|| group[0].0.clone());
            for (path, size, ext) in group.iter() {
                let bucket = if Some(path) == keeper.as_ref() {
                    "keep"
                } else if matches_any(protected, path) {
                    "protected"
                } else if keeper.is_none() {
                    "choose"
                } else if manual.is_none() && matches_any(originals, path) {
                    // A second copy inside the originals: a person decides.
                    "choose"
                } else {
                    "remove"
                };
                *counts.entry(bucket.to_string()).or_insert(0) += 1;
                up.execute(params![path, gid, suggested, bucket, size, ext, classify_id])?;
            }
            group.clear();
            Ok(())
        };
        while let Some(r) = rows.next()? {
            if ctx.cancelled() {
                anyhow::bail!("cancelled");
            }
            let path: String = r.get(0)?;
            let size: i64 = r.get(1)?;
            let hash: Vec<u8> = r.get(2)?;
            let ext: String = r.get(3)?;
            let key = (size, hash);
            if group_key.as_ref() != Some(&key) {
                if let Some(k) = group_key.take() {
                    flush(&mut group, &k)?;
                }
                group_key = Some(key);
            }
            group.push((path, size, ext));
            ctx.inc_done();
        }
        if let Some(k) = group_key.take() {
            flush(&mut group, &k)?;
        }
    }
    // Rows from older classifications that are no longer duplicates (keep moved history).
    tx.execute("DELETE FROM dup_plan WHERE classify_id != ?1 AND status != 'MOVED'", params![classify_id])?;
    tx.commit()?;
    Ok(serde_json::json!({ "buckets": counts }))
}

#[derive(Debug, Clone)]
struct VerifyOutcome {
    status: &'static str,
    note: String,
    bytes: u64,
    mtime: i64,
}

/// The same checks as `validate_duplicates.py`, on local paths.
fn verify_pair(keep: &Path, cand: &Path, expected_size: u64) -> VerifyOutcome {
    let fail = |status: &'static str, note: String| VerifyOutcome { status, note, bytes: 0, mtime: 0 };
    let sk = match std::fs::symlink_metadata(keep) {
        Ok(m) => m,
        Err(_) => return fail("MISSING_KEEP_MASTER", "Keeper not found".into()),
    };
    let sc = match std::fs::symlink_metadata(cand) {
        Ok(m) => m,
        Err(_) => return fail("MISSING_REMOVE_FILE", "Duplicate not found".into()),
    };
    if sk.file_type().is_symlink() || sc.file_type().is_symlink() {
        return fail("SYMLINK_SKIPPED", "Symlink - skipped for safety".into());
    }
    if !sk.is_file() || !sc.is_file() {
        return fail("NOT_REGULAR_FILE", "Not a regular file - skipped for safety".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if sk.ino() == sc.ino() && sk.dev() == sc.dev() {
            return fail("SAME_INODE_HARDLINK", "Same inode (hardlink): moving would not free space".into());
        }
    }
    if sk.len() != sc.len() || sk.len() != expected_size {
        return fail("SIZE_MISMATCH", format!("Sizes differ: keep={} dup={} expected={}", sk.len(), sc.len(), expected_size));
    }
    let mtime = crate::scanner::extract_modified_time_nanos(&sc);
    match compare_files(keep, cand) {
        Ok(CompareResult::Identical { bytes }) => VerifyOutcome {
            status: VERIFIED,
            note: "100% full-file byte-for-byte match".into(),
            bytes,
            mtime,
        },
        Ok(CompareResult::Differ { offset }) => VerifyOutcome {
            status: "BYTES_DIFFER",
            note: format!("Byte mismatch in block at offset {}", offset),
            bytes: offset,
            mtime,
        },
        Err(e) => fail("IO_ERROR", format!("{:#}", e)),
    }
}

/// Verify every non-keeper row (remove + choose + protected) that is not verified yet.
pub fn verify(db_path: &Path, io_threads: usize, only_buckets: &[&str], ctx: &JobCtx) -> Result<serde_json::Value> {
    let db = Database::open(db_path)?;
    let buckets: Vec<String> = only_buckets.iter().map(|s| s.to_string()).collect();
    let placeholders = vec!["?"; buckets.len()].join(",");
    let sql = format!(
        "SELECT path, keep_path, size FROM dup_plan
         WHERE bucket IN ({}) AND status NOT IN ('{}', 'MOVED') ORDER BY keep_path, path",
        placeholders, VERIFIED
    );
    let todo: Vec<(String, String, i64)> = {
        let mut stmt = db.conn().prepare(&sql)?;
        let it = stmt.query_map(rusqlite::params_from_iter(buckets.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    ctx.set_phase("verifying byte-for-byte");
    ctx.set_total(todo.len() as u64);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(io_threads.clamp(1, 4)).build()?;
    let mut tally = std::collections::BTreeMap::<String, u64>::new();
    for chunk in todo.chunks(100) {
        if ctx.cancelled() {
            break;
        }
        let results: Vec<(String, VerifyOutcome)> = pool.install(|| {
            chunk
                .par_iter()
                .map(|(path, keep, size)| {
                    ctx.set_current(path);
                    let out = verify_pair(Path::new(keep), Path::new(path), *size as u64);
                    ctx.inc_done();
                    (path.clone(), out)
                })
                .collect()
        });
        let tx = db.conn().unchecked_transaction()?;
        {
            let mut up = tx.prepare(
                "UPDATE dup_plan SET status = ?1, note = ?2, bytes_checked = ?3, verified_at = ?4, verified_mtime = ?5 WHERE path = ?6",
            )?;
            for (path, o) in &results {
                if o.status != VERIFIED {
                    ctx.inc_error();
                }
                *tally.entry(o.status.to_string()).or_insert(0) += 1;
                up.execute(params![o.status, o.note, o.bytes as i64, now_secs(), o.mtime, path])?;
            }
        }
        tx.commit()?;
    }
    Ok(serde_json::json!({ "checked": tally }))
}

/// Move every verified `remove` row to the duplicates folder (journaled, undoable).
pub fn quarantine(db_path: &Path, s: &Settings, roots: &[PathBuf], ctx: &JobCtx) -> Result<serde_json::Value> {
    if s.dedupe.quarantine_root.trim().is_empty() {
        anyhow::bail!("Set the duplicates folder first");
    }
    let db = Database::open(db_path)?;
    let todo: Vec<(String, String, i64, Option<i64>)> = {
        let mut stmt = db.conn().prepare(
            "SELECT path, keep_path, size, verified_mtime FROM dup_plan
             WHERE bucket = 'remove' AND status = ?1 ORDER BY path",
        )?;
        let it = stmt.query_map(params![VERIFIED], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if todo.is_empty() {
        anyhow::bail!("No verified duplicates to move: run Classify and Verify first");
    }
    let run_id = journal::create_run(&db, "dedupe")?;
    let mover = Mover { db: &db, run_id, roots };
    ctx.set_phase("moving verified duplicates");
    ctx.set_total(todo.len() as u64);
    let (mut moved, mut skipped, mut failed, mut bytes) = (0u64, 0u64, 0u64, 0u64);
    for (path, keep, size, vmtime) in todo {
        if ctx.cancelled() {
            break;
        }
        ctx.set_current(&path);
        let src = PathBuf::from(&path);
        // Re-check at move time: still protected? keeper still there? changed since verify?
        let skip_reason: Option<String> = if matches_any(&s.dedupe.protected_patterns, &path) {
            Some("now matches a protected pattern".into())
        } else if !matches!(std::fs::metadata(&keep), Ok(m) if m.len() == size as u64) {
            Some("keeper missing or changed since verification".into())
        } else {
            match std::fs::symlink_metadata(&src) {
                Ok(m) if m.is_file() && m.len() == size as u64
                    && Some(crate::scanner::extract_modified_time_nanos(&m)) == vmtime =>
                {
                    // Size and mtime can be put back by tools (rsync -t, touch -r, photo
                    // apps), so compare every byte again right before the move.
                    match compare_files(Path::new(&keep), &src) {
                        Ok(CompareResult::Identical { bytes }) if bytes == size as u64 => None,
                        Ok(_) => Some("bytes differ from the keeper at move time".into()),
                        Err(e) => Some(format!("re-check failed: {:#}", e)),
                    }
                }
                Ok(_) => Some("duplicate changed since verification".into()),
                Err(_) => Some("duplicate no longer exists".into()),
            }
        };
        if let Some(reason) = skip_reason {
            skipped += 1;
            db.conn().execute(
                "UPDATE dup_plan SET status = 'CHANGED_SINCE_VERIFY', note = ?1 WHERE path = ?2",
                params![reason, path],
            )?;
            ctx.inc_done();
            continue;
        }
        let dest = crate::sorter::quarantine_path(&src, s, roots, None);
        match mover.move_file(&src, &dest, "duplicate:verified", CatalogUpdate::Forget) {
            Ok(fin) => {
                moved += 1;
                bytes += size as u64;
                db.conn().execute(
                    "UPDATE dup_plan SET status = 'MOVED', moved_to = ?1 WHERE path = ?2",
                    params![fin.to_string_lossy().as_ref(), path],
                )?;
                if s.sort.move_sidecars {
                    crate::sorter::move_sidecars(&mover, &src, &fin);
                }
            }
            Err(e) => {
                failed += 1;
                ctx.inc_error();
                db.conn().execute(
                    "UPDATE dup_plan SET note = ?1 WHERE path = ?2",
                    params![format!("move failed: {:#}", e), path],
                )?;
            }
        }
        ctx.inc_done();
    }
    let summary = serde_json::json!({ "run_id": run_id, "moved": moved, "bytes_freed": bytes, "skipped": skipped, "failed": failed });
    journal::finish_run(&db, run_id, if ctx.cancelled() { "cancelled" } else { "completed" }, &summary)?;
    Ok(summary)
}

/// Record the user's "keep this copy" choice for a group, then re-bucket that group.
pub fn set_keep(db: &Database, s: &Settings, group_hash: &str, keep_path: &str) -> Result<()> {
    let members: Vec<String> = {
        let mut stmt = db.conn().prepare("SELECT path FROM dup_plan WHERE group_hash = ?1 AND status != 'MOVED'")?;
        let it = stmt.query_map(params![group_hash], |r| r.get(0))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !members.iter().any(|m| m == keep_path) {
        anyhow::bail!("That file is not part of this duplicate group");
    }
    db.conn().execute(
        "INSERT INTO dup_keep_override (group_hash, keep_path) VALUES (?1, ?2)
         ON CONFLICT(group_hash) DO UPDATE SET keep_path = excluded.keep_path",
        params![group_hash, keep_path],
    )?;
    for m in &members {
        let bucket = if m == keep_path {
            "keep"
        } else if matches_any(&s.dedupe.protected_patterns, m) {
            "protected"
        } else {
            "remove"
        };
        db.conn().execute(
            "UPDATE dup_plan SET bucket = ?1,
                    status = CASE WHEN keep_path = ?2 THEN status ELSE 'UNVERIFIED' END,
                    keep_path = ?2
             WHERE path = ?3",
            params![bucket, keep_path, m],
        )?;
    }
    Ok(())
}

pub fn summary(db: &Database) -> Result<serde_json::Value> {
    let mut rows_out = Vec::new();
    let mut stmt = db.conn().prepare(
        "SELECT bucket, status, COUNT(*), COALESCE(SUM(size),0) FROM dup_plan GROUP BY bucket, status ORDER BY bucket, status",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        rows_out.push(serde_json::json!({
            "bucket": r.get::<_, String>(0)?,
            "status": r.get::<_, String>(1)?,
            "count": r.get::<_, i64>(2)?,
            "bytes": r.get::<_, i64>(3)?,
        }));
    }
    let groups: i64 = db.conn().query_row("SELECT COUNT(DISTINCT group_hash) FROM dup_plan", [], |r| r.get(0))?;
    Ok(serde_json::json!({ "groups": groups, "rows": rows_out }))
}

#[derive(Debug, Serialize)]
pub struct DupRow {
    pub path: String,
    pub group_hash: String,
    pub keep_path: String,
    pub bucket: String,
    pub size: i64,
    pub extension: String,
    pub status: String,
    pub bytes_checked: i64,
    pub moved_to: Option<String>,
    pub note: Option<String>,
}

fn row_to_dup(r: &rusqlite::Row<'_>) -> rusqlite::Result<DupRow> {
    Ok(DupRow {
        path: r.get(0)?,
        group_hash: r.get(1)?,
        keep_path: r.get(2)?,
        bucket: r.get(3)?,
        size: r.get(4)?,
        extension: r.get(5)?,
        status: r.get(6)?,
        bytes_checked: r.get(7)?,
        moved_to: r.get(8)?,
        note: r.get(9)?,
    })
}

const DUP_COLS: &str = "path, group_hash, keep_path, bucket, size, extension, status, bytes_checked, moved_to, note";

/// Paginate by GROUP so a page always shows whole groups (keeper + duplicates).
pub fn page(db: &Database, bucket: Option<&str>, status: Option<&str>, q: Option<&str>, limit: usize, offset: usize) -> Result<serde_json::Value> {
    let mut where_parts = vec!["1=1".to_string()];
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(b) = bucket.filter(|s| !s.is_empty()) {
        where_parts.push("bucket = ?".into());
        binds.push(b.to_string().into());
    }
    if let Some(st) = status.filter(|s| !s.is_empty()) {
        where_parts.push("status = ?".into());
        binds.push(st.to_string().into());
    }
    if let Some(q) = q.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("path LIKE ?".into());
        binds.push(format!("%{}%", q).into());
    }
    let w = where_parts.join(" AND ");
    let total_groups: i64 = db.conn().query_row(
        &format!("SELECT COUNT(DISTINCT group_hash) FROM dup_plan WHERE {}", w),
        rusqlite::params_from_iter(binds.iter()),
        |r| r.get(0),
    )?;
    let mut b2 = binds.clone();
    b2.push((limit as i64).into());
    b2.push((offset as i64).into());
    let gids: Vec<String> = {
        let mut stmt = db.conn().prepare(&format!(
            "SELECT group_hash FROM dup_plan WHERE {} GROUP BY group_hash ORDER BY MAX(size) DESC, group_hash LIMIT ? OFFSET ?",
            w
        ))?;
        let it = stmt.query_map(rusqlite::params_from_iter(b2.iter()), |r| r.get(0))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut groups = Vec::new();
    let mut stmt = db.conn().prepare(&format!(
        "SELECT {} FROM dup_plan WHERE group_hash = ?1
         ORDER BY CASE bucket WHEN 'keep' THEN 0 WHEN 'remove' THEN 1 WHEN 'choose' THEN 2 ELSE 3 END, path",
        DUP_COLS
    ))?;
    for g in gids {
        let files = stmt.query_map(params![g], row_to_dup)?.collect::<rusqlite::Result<Vec<_>>>()?;
        groups.push(serde_json::json!({ "group_hash": g, "files": files }));
    }
    Ok(serde_json::json!({ "total_groups": total_groups, "groups": groups }))
}

/// Every row (all buckets, all statuses) so the CSV can be filtered for cleaning.
pub fn export_csv(db: &Database) -> Result<String> {
    use crate::export::csv_escape;
    let mut out = String::from(
        "group_id,bucket,status,file_size,size_mb,extension,top_folder,path,keep_path,bytes_checked,moved_to,note\n",
    );
    let mut stmt = db.conn().prepare(&format!("SELECT {} FROM dup_plan ORDER BY group_hash, bucket, path", DUP_COLS))?;
    let rows = stmt.query_map([], row_to_dup)?;
    for r in rows {
        let d = r?;
        let top = Path::new(&d.path)
            .components()
            .nth(3)
            .map(|c| c.as_os_str().to_string_lossy().to_string())
            .unwrap_or_default();
        out.push_str(&format!(
            "{},{},{},{},{:.2},{},{},{},{},{},{},{}\n",
            csv_escape(&d.group_hash),
            d.bucket,
            d.status,
            d.size,
            d.size as f64 / 1_048_576.0,
            csv_escape(&d.extension),
            csv_escape(&top),
            csv_escape(&d.path),
            csv_escape(&d.keep_path),
            d.bytes_checked,
            csv_escape(d.moved_to.as_deref().unwrap_or("")),
            csv_escape(d.note.as_deref().unwrap_or("")),
        ));
    }
    Ok(out)
}

/// Paths of every file in a duplicate group (for thumbnail pre-generation).
pub fn all_paths(db: &Database) -> Result<Vec<String>> {
    let mut stmt = db.conn().prepare("SELECT path FROM dup_plan WHERE status != 'MOVED' ORDER BY group_hash")?;
    let it = stmt.query_map([], |r| r.get(0))?;
    Ok(it.collect::<rusqlite::Result<Vec<_>>>()?)
}

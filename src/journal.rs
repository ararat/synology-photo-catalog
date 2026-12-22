//! Journaled, undoable file moves.
//!
//! Safety rules enforced here for every move made by the app:
//! * a move is written to the `moves` table (state `pending`) BEFORE it happens;
//! * source and destination must both be inside a configured photo share;
//! * symlinks and non-regular files are never moved;
//! * an existing file is never overwritten (atomic `renameat2(RENAME_NOREPLACE)`);
//!   name clashes get a `_1`, `_2`, ... suffix;
//! * no file is ever deleted. The only exception is a move between two Btrfs volumes or
//!   shares where `rename` is impossible: the file is copied, verified byte-for-byte
//!   and only then is the source removed (a "move" by copy).

use anyhow::{Context, Result};
use rusqlite::params;
use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::database::Database;
use crate::jobs::{now_secs, JobCtx};
use crate::paths::{compare_files, containing_root, is_within_any, rename_noreplace, with_suffix, CompareResult};

/// What to do with the catalog row after a successful move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogUpdate {
    /// Update the path (file stays part of the library).
    Relocate,
    /// Drop the row (file went to the duplicates folder, which is never scanned).
    Forget,
}

pub fn create_run(db: &Database, kind: &str) -> Result<i64> {
    db.conn().execute(
        "INSERT INTO runs (kind, started_at, status) VALUES (?1, ?2, 'running')",
        params![kind, now_secs()],
    )?;
    Ok(db.conn().last_insert_rowid())
}

pub fn finish_run(db: &Database, run_id: i64, status: &str, summary: &serde_json::Value) -> Result<()> {
    let moved: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM moves WHERE run_id = ?1 AND state = 'done'",
        params![run_id],
        |r| r.get(0),
    )?;
    db.conn().execute(
        "UPDATE runs SET finished_at = ?1, status = ?2, moved = ?3, summary = ?4 WHERE id = ?5",
        params![now_secs(), status, moved, summary.to_string(), run_id],
    )?;
    Ok(())
}

/// Create missing directories one level at a time, copying owner, group and mode
/// from the nearest existing parent so SMB users keep access (the app runs as root).
pub fn create_dirs_like_parent(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cur = dir.to_path_buf();
    while !cur.exists() {
        missing.push(cur.clone());
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => break,
        }
    }
    let template = std::fs::metadata(&cur).ok();
    for d in missing.iter().rev() {
        match std::fs::create_dir(d) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("create folder {}", d.display())),
        }
        #[cfg(unix)]
        if let Some(ref m) = template {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let _ = std::os::unix::fs::chown(d, Some(m.uid()), Some(m.gid()));
            let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(m.mode() & 0o7777));
        }
    }
    Ok(())
}

/// Moves files for one journal run.
pub struct Mover<'a> {
    pub db: &'a Database,
    pub run_id: i64,
    /// Photo shares (scan roots). Every source and destination must be inside one.
    pub roots: &'a [PathBuf],
}

impl<'a> Mover<'a> {
    /// Move `src` to `desired` (or `desired_N` if taken). Returns the final path.
    pub fn move_file(&self, src: &Path, desired: &Path, reason: &str, catalog: CatalogUpdate) -> Result<PathBuf> {
        let meta = std::fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
        if meta.file_type().is_symlink() {
            anyhow::bail!("refusing to move a symlink: {}", src.display());
        }
        if !meta.is_file() {
            anyhow::bail!("refusing to move a non-regular file: {}", src.display());
        }
        if !is_within_any(src, self.roots) {
            anyhow::bail!("source is outside the photo shares: {}", src.display());
        }
        if !is_within_any(desired, self.roots) {
            anyhow::bail!("destination is outside the photo shares: {}", desired.display());
        }
        if let Some(parent) = desired.parent() {
            create_dirs_like_parent(parent)?;
        }
        let src_s = src.to_string_lossy().to_string();
        let mut candidate = desired.to_path_buf();
        let mut n = 0u32;
        while std::fs::symlink_metadata(&candidate).is_ok() {
            n += 1;
            if n > 9999 {
                anyhow::bail!("no free file name for {}", desired.display());
            }
            candidate = with_suffix(desired, n);
        }
        self.db.conn().execute(
            "INSERT INTO moves (run_id, src, dst, size, reason, state, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
            params![self.run_id, src_s, candidate.to_string_lossy().as_ref(), meta.len() as i64, reason, now_secs()],
        )?;
        let move_id = self.db.conn().last_insert_rowid();

        let result = loop {
            match rename_noreplace(src, &candidate) {
                Ok(()) => break Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Someone created the name in the meantime: pick the next suffix.
                    n += 1;
                    if n > 9999 {
                        break Err(anyhow::anyhow!("no free file name for {}", desired.display()));
                    }
                    candidate = with_suffix(desired, n);
                    self.db.conn().execute(
                        "UPDATE moves SET dst = ?1 WHERE id = ?2",
                        params![candidate.to_string_lossy().as_ref(), move_id],
                    )?;
                }
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                    break copy_verify_move(src, &candidate);
                }
                Err(e) => break Err(anyhow::Error::new(e).context(format!("move {}", src.display()))),
            }
        };

        match result {
            Ok(()) => {
                self.db.conn().execute("UPDATE moves SET state = 'done' WHERE id = ?1", params![move_id])?;
                let dst_s = candidate.to_string_lossy().to_string();
                match catalog {
                    CatalogUpdate::Relocate => {
                        let root = containing_root(&candidate, self.roots).map(|r| r.to_string_lossy().to_string());
                        self.db.relocate_path(&src_s, &dst_s, root.as_deref())?;
                    }
                    CatalogUpdate::Forget => self.db.forget_path(&src_s)?,
                }
                Ok(candidate)
            }
            Err(e) => {
                self.db.conn().execute(
                    "UPDATE moves SET state = 'failed', note = ?1 WHERE id = ?2",
                    params![format!("{:#}", e), move_id],
                )?;
                Err(e)
            }
        }
    }
}

fn partial_name(dst: &Path) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    dst.with_file_name(format!(".{}.pcpart", name))
}

/// Cross-volume move: copy, verify 100% of the bytes, keep times/owner, then remove the source.
fn copy_verify_move(src: &Path, dst: &Path) -> Result<()> {
    let tmp = partial_name(dst);
    if std::fs::symlink_metadata(&tmp).is_ok() {
        anyhow::bail!("temporary file already exists: {}", tmp.display());
    }
    let meta = std::fs::metadata(src)?;
    std::fs::copy(src, &tmp).with_context(|| format!("copy to {}", tmp.display()))?;
    let cleanup = |e: anyhow::Error| -> anyhow::Error {
        let _ = std::fs::remove_file(&tmp); // our own temporary copy; the source is untouched
        e
    };
    match compare_files(src, &tmp) {
        Ok(CompareResult::Identical { .. }) => {}
        Ok(CompareResult::Differ { offset }) => {
            return Err(cleanup(anyhow::anyhow!("copy verification failed at byte {}", offset)))
        }
        Err(e) => return Err(cleanup(e)),
    }
    if let Ok(f) = std::fs::File::options().write(true).open(&tmp) {
        if let Ok(mtime) = meta.modified() {
            let _ = f.set_modified(mtime);
        }
        let _ = f.sync_all();
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()));
    }
    if let Err(e) = rename_noreplace(&tmp, dst) {
        return Err(cleanup(anyhow::Error::new(e).context("finalise copied file")));
    }
    std::fs::remove_file(src).with_context(|| format!("remove source after verified copy {}", src.display()))?;
    Ok(())
}

/// After a crash: settle any `pending` journal rows by looking at the disk.
pub fn recover_pending(db: &Database, roots: &[PathBuf]) -> Result<usize> {
    let rows: Vec<(i64, String, String, String)> = {
        let mut stmt = db
            .conn()
            .prepare("SELECT id, src, dst, reason FROM moves WHERE state = 'pending'")?;
        let it = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let n = rows.len();
    for (id, src, dst, reason) in rows {
        let src_exists = Path::new(&src).exists();
        let dst_exists = Path::new(&dst).exists();
        if dst_exists && !src_exists {
            db.conn().execute("UPDATE moves SET state = 'done', note = 'recovered after restart' WHERE id = ?1", params![id])?;
            if reason.starts_with("duplicate") {
                let _ = db.forget_path(&src);
            } else {
                let root = containing_root(Path::new(&dst), roots).map(|r| r.to_string_lossy().to_string());
                let _ = db.relocate_path(&src, &dst, root.as_deref());
            }
        } else {
            let tmp = partial_name(Path::new(&dst));
            if src_exists && tmp.exists() {
                let _ = std::fs::remove_file(&tmp); // incomplete copy made by this app
            }
            db.conn().execute(
                "UPDATE moves SET state = 'failed', note = 'interrupted; file left at its original place' WHERE id = ?1",
                params![id],
            )?;
        }
    }
    db.conn().execute(
        "UPDATE runs SET status = 'interrupted', finished_at = COALESCE(finished_at, ?1) WHERE status = 'running'",
        params![now_secs()],
    )?;
    Ok(n)
}

/// Move every file of a run back to where it came from (newest move first).
pub fn undo_run(db: &mut Database, run_id: i64, roots: &[PathBuf], ctx: &JobCtx) -> Result<serde_json::Value> {
    let rows: Vec<(i64, String, String, String)> = {
        let mut stmt = db.conn().prepare(
            "SELECT id, src, dst, reason FROM moves
             WHERE run_id = ?1 AND state = 'done' AND undone_at IS NULL ORDER BY id DESC",
        )?;
        let it = stmt.query_map(params![run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        it.collect::<rusqlite::Result<Vec<_>>>()?
    };
    ctx.set_phase("undoing");
    ctx.set_total(rows.len() as u64);
    let (mut restored, mut failed) = (0u64, 0u64);
    let mut reindex: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (id, src, dst, reason) in rows {
        if ctx.cancelled() {
            break;
        }
        ctx.set_current(&dst);
        let (sp, dp) = (Path::new(&src), Path::new(&dst));
        let outcome: Result<()> = (|| {
            let m = std::fs::symlink_metadata(dp).map_err(|_| anyhow::anyhow!("file no longer at {}", dst))?;
            if !m.is_file() {
                anyhow::bail!("{} is not a regular file", dst);
            }
            if std::fs::symlink_metadata(sp).is_ok() {
                anyhow::bail!("original location is occupied: {}", src);
            }
            if !is_within_any(sp, roots) || !is_within_any(dp, roots) {
                anyhow::bail!("path outside the photo shares");
            }
            if let Some(parent) = sp.parent() {
                create_dirs_like_parent(parent)?;
            }
            match rename_noreplace(dp, sp) {
                Ok(()) => Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::EXDEV) => copy_verify_move(dp, sp),
                Err(e) => Err(e.into()),
            }
        })();
        match outcome {
            Ok(()) => {
                restored += 1;
                db.conn().execute(
                    "UPDATE moves SET state = 'undone', undone_at = ?1 WHERE id = ?2",
                    params![now_secs(), id],
                )?;
                if reason.starts_with("duplicate") {
                    if let Some(root) = containing_root(sp, roots) {
                        reindex.push((sp.to_path_buf(), root));
                    }
                } else {
                    let root = containing_root(sp, roots).map(|r| r.to_string_lossy().to_string());
                    db.relocate_path(&dst, &src, root.as_deref())?;
                }
                db.conn().execute(
                    "UPDATE sort_plan SET status = 'planned', final_path = NULL WHERE final_path = ?1",
                    params![dst],
                )?;
                db.conn().execute(
                    "UPDATE dup_plan SET status = 'UNVERIFIED', moved_to = NULL, bytes_checked = 0 WHERE moved_to = ?1",
                    params![dst],
                )?;
            }
            Err(e) => {
                failed += 1;
                ctx.inc_error();
                db.conn().execute(
                    "UPDATE moves SET note = ?1 WHERE id = ?2",
                    params![format!("undo failed: {:#}", e), id],
                )?;
            }
        }
        ctx.inc_done();
    }
    if !reindex.is_empty() {
        ctx.set_phase("re-indexing restored duplicates");
        db.index_files_now(&reindex)?;
    }
    let status = if failed == 0 { "undone" } else { "partially_undone" };
    db.conn().execute(
        "UPDATE runs SET undone_at = ?1, status = ?2 WHERE id = ?3",
        params![now_secs(), status, run_id],
    )?;
    Ok(serde_json::json!({ "run_id": run_id, "restored": restored, "failed": failed }))
}

#[derive(Debug, Serialize)]
pub struct RunRow {
    pub id: i64,
    pub kind: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub status: String,
    pub moved: i64,
    pub failed: i64,
    pub undone: i64,
    pub summary: Option<serde_json::Value>,
    pub undone_at: Option<i64>,
}

pub fn list_runs(db: &Database, limit: usize) -> Result<Vec<RunRow>> {
    let mut stmt = db.conn().prepare(
        "SELECT r.id, r.kind, r.started_at, r.finished_at, r.status, r.summary, r.undone_at,
                (SELECT COUNT(*) FROM moves m WHERE m.run_id = r.id AND m.state = 'done'),
                (SELECT COUNT(*) FROM moves m WHERE m.run_id = r.id AND m.state = 'failed'),
                (SELECT COUNT(*) FROM moves m WHERE m.run_id = r.id AND m.state = 'undone')
         FROM runs r ORDER BY r.id DESC LIMIT ?1",
    )?;
    let it = stmt.query_map(params![limit as i64], |r| {
        let summary: Option<String> = r.get(5)?;
        Ok(RunRow {
            id: r.get(0)?,
            kind: r.get(1)?,
            started_at: r.get(2)?,
            finished_at: r.get(3)?,
            status: r.get(4)?,
            summary: summary.and_then(|s| serde_json::from_str(&s).ok()),
            undone_at: r.get(6)?,
            moved: r.get(7)?,
            failed: r.get(8)?,
            undone: r.get(9)?,
        })
    })?;
    Ok(it.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn journal_csv(db: &Database, run_id: i64) -> Result<String> {
    use crate::export::csv_escape;
    let mut out = String::from("move_id,run_id,state,reason,size,source,destination,created_at,undone_at,note\n");
    let mut stmt = db.conn().prepare(
        "SELECT id, run_id, state, reason, size, src, dst, created_at, undone_at, note
         FROM moves WHERE run_id = ?1 ORDER BY id",
    )?;
    let mut rows = stmt.query(params![run_id])?;
    while let Some(r) = rows.next()? {
        let undone: Option<i64> = r.get(8)?;
        let note: Option<String> = r.get(9)?;
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{}\n",
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            csv_escape(&r.get::<_, String>(3)?),
            r.get::<_, i64>(4)?,
            csv_escape(&r.get::<_, String>(5)?),
            csv_escape(&r.get::<_, String>(6)?),
            r.get::<_, i64>(7)?,
            undone.map(|v| v.to_string()).unwrap_or_default(),
            csv_escape(note.as_deref().unwrap_or("")),
        ));
    }
    Ok(out)
}

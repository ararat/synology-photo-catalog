//! Read-only, Synology-safe streaming directory scanner.
//!
//! Skips Synology system/metadata directories (`@eaDir`, `#recycle`, `#snapshot`,
//! `@SynoResource`, `.SynologyWorkingDirectory`) and canonicalizes only the
//! root directories once to avoid millions of redundant `realpath` syscalls.

use anyhow::Result;
use crossbeam_channel::Sender;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;
use walkdir::WalkDir;
use xxhash_rust::xxh3::xxh3_128;

use crate::formats::{classify_path, normalized_stem, FormatCategory};

/// Directory and file names created by Synology DSM / macOS that must always be skipped.
const IGNORED_NAMES: &[&str] = &[
    "@eaDir",
    "#recycle",
    "#snapshot",
    "@SynoResource",
    "@tmp",
    ".SynologyWorkingDirectory",
    ".DS_Store",
];

/// Metadata discovered during directory traversal before opening the file.
#[derive(Debug, Clone)]
pub struct ScanEntry {
    pub path: PathBuf,
    pub root_path: PathBuf,
    pub dir_path: String,
    pub file_name: String,
    pub stem: String,
    pub extension: String,
    pub format_category: FormatCategory,
    pub size: u64,
    pub modified_time: i64,
}

/// Summary counters produced by the directory walker.
#[derive(Debug, Default, Clone)]
pub struct WalkStats {
    pub files_discovered: u64,
    pub empty_files_skipped: u64,
    pub ignored_dirs_skipped: u64,
    pub cancelled: bool,
}

/// Check if a directory or file name is a Synology/OS system entry that should be skipped.
pub fn is_ignored_name(name: &OsStr) -> bool {
    name.to_str()
        .map(|s| IGNORED_NAMES.iter().any(|ignored| s.eq_ignore_ascii_case(ignored)))
        .unwrap_or(false)
}

/// Canonicalize root directories once, deduplicating identical roots.
pub fn canonicalize_roots(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::with_capacity(roots.len());
    let mut seen = HashSet::new();
    for root in roots {
        match fs::metadata(root) {
            Ok(meta) => {
                if !meta.is_dir() {
                    anyhow::bail!("Scan root is not a directory: {}", root.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                anyhow::bail!(
                    "Permission denied accessing {}. Ensure the PhotoCatalog package can read this shared folder.",
                    root.display()
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                anyhow::bail!("Scan root does not exist: {}", root.display());
            }
            Err(e) => {
                anyhow::bail!("Cannot access scan root {}: {}", root.display(), e);
            }
        }
        if let Err(e) = fs::read_dir(root) {
            if e.kind() == std::io::ErrorKind::PermissionDenied {
                anyhow::bail!(
                    "Permission denied reading directory {}. Ensure the PhotoCatalog package can read this shared folder.",
                    root.display()
                );
            }
            anyhow::bail!("Cannot read scan root {}: {}", root.display(), e);
        }
        let canon = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if seen.insert(canon.clone()) {
            out.push(canon);
        }
    }
    // Sort shortest paths first and drop any root nested inside another root
    // so the scanner never visits the same subtree twice without needing a huge HashSet.
    out.sort_by_key(|p| p.components().count());
    let mut non_overlapping: Vec<PathBuf> = Vec::with_capacity(out.len());
    for candidate in out {
        if !non_overlapping.iter().any(|parent| candidate.starts_with(parent)) {
            non_overlapping.push(candidate);
        }
    }
    Ok(non_overlapping)
}

/// Stream discovered image/RAW/PSD files from `roots` into `tx`.
///
/// Strictly read-only: never modifies any directory or file.
pub fn stream_scan_directories(
    roots: &[PathBuf],
    follow_symlinks: bool,
    skip_empty: bool,
    cancel: &AtomicBool,
    tx: &Sender<ScanEntry>,
) -> Result<WalkStats> {
    stream_scan_directories_excluding(roots, &[], follow_symlinks, skip_empty, cancel, tx)
}

/// Like [`stream_scan_directories`] but never descends into `exclude` folders
/// (the duplicates folder and the incoming drop folder).
pub fn stream_scan_directories_excluding(
    roots: &[PathBuf],
    exclude: &[PathBuf],
    follow_symlinks: bool,
    skip_empty: bool,
    cancel: &AtomicBool,
    tx: &Sender<ScanEntry>,
) -> Result<WalkStats> {
    let canon_roots = canonicalize_roots(roots)?;
    let excluded: Vec<PathBuf> = exclude
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let mut stats = WalkStats::default();
    // Only track seen path hashes when following symlinks (otherwise non-overlapping roots guarantee uniqueness).
    let mut seen_hashes: Option<HashSet<u128>> = if follow_symlinks {
        Some(HashSet::new())
    } else {
        None
    };

    for root in &canon_roots {
        if cancel.load(Ordering::Relaxed) {
            stats.cancelled = true;
            break;
        }

        let walker = WalkDir::new(root)
            .follow_links(follow_symlinks)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() > 0 && is_ignored_name(entry.file_name()) {
                    return false;
                }
                if entry.depth() > 0
                    && entry.file_type().is_dir()
                    && excluded.iter().any(|x| entry.path() == x.as_path())
                {
                    return false;
                }
                true
            });

        for entry_res in walker {
            if cancel.load(Ordering::Relaxed) {
                stats.cancelled = true;
                break;
            }

            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => continue,
            };

            if !entry.file_type().is_file() {
                continue;
            }

            let path = entry.path();
            let (extension, format_category) = match classify_path(path) {
                Some(pair) => pair,
                None => continue,
            };

            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };

            let size = metadata.len();
            if skip_empty && size == 0 {
                stats.empty_files_skipped += 1;
                continue;
            }

            let path_buf = path.to_path_buf();
            if let Some(ref mut seen) = seen_hashes {
                let h = xxh3_128(path_buf.to_string_lossy().as_bytes());
                if !seen.insert(h) {
                    continue;
                }
            }

            let dir_path = path_buf
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let file_name = path_buf
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let stem = normalized_stem(&path_buf);
            let modified_time = extract_modified_time_nanos(&metadata);

            stats.files_discovered += 1;

            let scan_entry = ScanEntry {
                path: path_buf,
                root_path: root.clone(),
                dir_path,
                file_name,
                stem,
                extension,
                format_category,
                size,
                modified_time,
            };

            if tx.send(scan_entry).is_err() {
                // Receiver dropped (scan cancelled)
                stats.cancelled = true;
                break;
            }
        }
    }

    Ok(stats)
}

/// Extract modification time in nanoseconds since Unix epoch.
pub fn extract_modified_time_nanos(metadata: &Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_synology_ignored_names() {
        assert!(is_ignored_name(OsStr::new("@eaDir")));
        assert!(is_ignored_name(OsStr::new("#recycle")));
        assert!(is_ignored_name(OsStr::new("#snapshot")));
        assert!(is_ignored_name(OsStr::new(".DS_Store")));
        assert!(!is_ignored_name(OsStr::new("2025_Vacation")));
    }
}

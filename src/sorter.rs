//! Photo sorter: resolves each photo's date (EXIF -> file name -> modification time),
//! evaluates user rules (extension, camera, AI label, orientation, ...), renders
//! folder/file templates and moves files through the undoable journal.
//!
//! The initial sort is two steps: `build_plan` (no file is touched; the plan can be
//! reviewed in the UI) and `execute_plan` (moves, with Synology indexing paused).

use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use xxhash_rust::xxh3::xxh3_128;

use crate::database::Database;
use crate::jobs::JobCtx;
use crate::journal::{self, CatalogUpdate, Mover};
use crate::paths::{compare_files, containing_root, glob_match, matches_any, path_matches_pattern, sanitize_component, CompareResult};
use crate::settings::{RuleCondition, Settings, SortRule};

/// Everything the sorter knows about one photo.
#[derive(Debug, Clone, Default)]
pub struct FileFacts {
    pub path: String,
    pub file_name: String,
    pub extension: String,
    pub category: String,
    pub size: u64,
    pub mtime_ns: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub date_taken: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens: Option<String>,
    pub has_gps: bool,
    pub file_hash: Option<Vec<u8>>,
    pub ai_label: Option<String>,
    /// Sort source folder the photo was found under (for `{source_path}`).
    pub source_root: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ResolvedDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub source: &'static str,
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

fn valid_ymd(y: i32, m: u32, d: u32) -> bool {
    (1900..=2100).contains(&y) && (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

/// Parse `YYYY-MM-DD HH:MM:SS` (as stored from EXIF).
pub fn date_from_exif(s: &str) -> Option<ResolvedDate> {
    let b = s.as_bytes();
    if b.len() < 10 {
        return None;
    }
    let num = |a: usize, l: usize| -> Option<u32> { s.get(a..a + l)?.parse().ok() };
    let (y, m, d) = (num(0, 4)? as i32, num(5, 2)?, num(8, 2)?);
    if !valid_ymd(y, m, d) {
        return None;
    }
    let (h, mi, se) = if b.len() >= 19 {
        (num(11, 2).unwrap_or(0), num(14, 2).unwrap_or(0), num(17, 2).unwrap_or(0))
    } else {
        (0, 0, 0)
    };
    Some(ResolvedDate { year: y, month: m, day: d, hour: h.min(23), minute: mi.min(59), second: se.min(59), source: "exif" })
}

/// Find a date in a file name: `20190714_183205`, `IMG-20190714-WA0001`, `2019-07-14 18.32.05`, ...
pub fn date_from_filename(name: &str) -> Option<ResolvedDate> {
    // Split into digit runs and the separators between them.
    let mut runs: Vec<(usize, String)> = Vec::new();
    let mut cur = String::new();
    let mut start = 0;
    for (i, c) in name.char_indices() {
        if c.is_ascii_digit() {
            if cur.is_empty() {
                start = i;
            }
            cur.push(c);
        } else if !cur.is_empty() {
            runs.push((start, std::mem::take(&mut cur)));
        }
    }
    if !cur.is_empty() {
        runs.push((start, cur));
    }
    let sep_ok = |a: &(usize, String), b: &(usize, String)| -> bool {
        let gap = &name[a.0 + a.1.len()..b.0];
        gap.len() == 1 && "-_. T".contains(gap)
    };
    let time_from = |idx: usize| -> (u32, u32, u32) {
        if let Some(r) = runs.get(idx) {
            if r.1.len() == 6 && idx > 0 && sep_ok(&runs[idx - 1], r) {
                let h: u32 = r.1[0..2].parse().unwrap_or(99);
                let mi: u32 = r.1[2..4].parse().unwrap_or(99);
                let s: u32 = r.1[4..6].parse().unwrap_or(99);
                if h < 24 && mi < 60 && s < 60 {
                    return (h, mi, s);
                }
            }
            if r.1.len() == 2 && idx + 2 < runs.len() && idx > 0 && sep_ok(&runs[idx - 1], r) {
                if let (Some(m), Some(s)) = (runs.get(idx + 1), runs.get(idx + 2)) {
                    if m.1.len() == 2 && s.1.len() == 2 && sep_ok(r, m) && sep_ok(m, s) {
                        let h: u32 = r.1.parse().unwrap_or(99);
                        let mi: u32 = m.1.parse().unwrap_or(99);
                        let se: u32 = s.1.parse().unwrap_or(99);
                        if h < 24 && mi < 60 && se < 60 {
                            return (h, mi, se);
                        }
                    }
                }
            }
        }
        (0, 0, 0)
    };
    for (i, r) in runs.iter().enumerate() {
        let digits = &r.1;
        // Compact YYYYMMDD (optionally followed directly by HHMMSS).
        if digits.len() == 8 || digits.len() == 14 {
            let y: i32 = digits[0..4].parse().ok()?;
            let m: u32 = digits[4..6].parse().ok()?;
            let d: u32 = digits[6..8].parse().ok()?;
            if valid_ymd(y, m, d) {
                let (h, mi, s) = if digits.len() == 14 {
                    let h: u32 = digits[8..10].parse().unwrap_or(0);
                    let mi: u32 = digits[10..12].parse().unwrap_or(0);
                    let s: u32 = digits[12..14].parse().unwrap_or(0);
                    if h < 24 && mi < 60 && s < 60 { (h, mi, s) } else { (0, 0, 0) }
                } else {
                    time_from(i + 1)
                };
                return Some(ResolvedDate { year: y, month: m, day: d, hour: h, minute: mi, second: s, source: "filename" });
            }
        }
        // Separated YYYY-MM-DD.
        if digits.len() == 4 && i + 2 < runs.len() {
            let (mr, dr) = (&runs[i + 1], &runs[i + 2]);
            if (1..=2).contains(&mr.1.len()) && (1..=2).contains(&dr.1.len()) && sep_ok(r, mr) && sep_ok(mr, dr) {
                let y: i32 = digits.parse().ok()?;
                let m: u32 = mr.1.parse().ok()?;
                let d: u32 = dr.1.parse().ok()?;
                if valid_ymd(y, m, d) {
                    let (h, mi, s) = time_from(i + 3);
                    return Some(ResolvedDate { year: y, month: m, day: d, hour: h, minute: mi, second: s, source: "filename" });
                }
            }
        }
    }
    None
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn date_from_mtime(mtime_ns: i64, offset_minutes: i32) -> Option<ResolvedDate> {
    if mtime_ns <= 0 {
        return None;
    }
    let secs = mtime_ns / 1_000_000_000 + offset_minutes as i64 * 60;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let y = y as i32;
    if !valid_ymd(y, m, d) {
        return None;
    }
    Some(ResolvedDate {
        year: y,
        month: m,
        day: d,
        hour: (rem / 3600) as u32,
        minute: ((rem % 3600) / 60) as u32,
        second: (rem % 60) as u32,
        source: "mtime",
    })
}

pub fn resolve_date(f: &FileFacts, priority: &[String], offset_minutes: i32) -> Option<ResolvedDate> {
    for src in priority {
        let d = match src.as_str() {
            "exif" => f.date_taken.as_deref().and_then(date_from_exif),
            "filename" => date_from_filename(&f.file_name),
            "mtime" => date_from_mtime(f.mtime_ns, offset_minutes),
            _ => None,
        };
        if d.is_some() {
            return d;
        }
    }
    None
}

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];

fn category_label(cat: &str) -> &'static str {
    match cat {
        "raw" => "RAW",
        "project" => "Projects",
        _ => "Photos",
    }
}

fn orientation_of(f: &FileFacts) -> Option<&'static str> {
    match (f.width, f.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some(if w > h {
            "Landscape"
        } else if h > w {
            "Portrait"
        } else {
            "Square"
        }),
        _ => None,
    }
}

fn camera_of(f: &FileFacts) -> Option<String> {
    let model = f.camera_model.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let make = f.camera_make.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (make, model) {
        (Some(mk), Some(md)) => {
            let first = mk.split_whitespace().next().unwrap_or("").to_lowercase();
            if !first.is_empty() && md.to_lowercase().contains(&first) {
                Some(md.to_string())
            } else {
                Some(format!("{} {}", mk, md))
            }
        }
        (None, Some(md)) => Some(md.to_string()),
        (Some(mk), None) => Some(mk.to_string()),
        _ => None,
    }
}

fn original_stem(f: &FileFacts) -> String {
    Path::new(&f.file_name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| f.file_name.clone())
}

/// Relative folder of the photo below its sort source (may contain `/`).
fn source_path_of(f: &FileFacts) -> Option<String> {
    let root = f.source_root.as_deref()?;
    let dir = Path::new(&f.path).parent()?;
    let rel = dir.strip_prefix(root).ok()?;
    let s: Vec<String> = rel
        .components()
        .map(|c| sanitize_component(&c.as_os_str().to_string_lossy()))
        .collect();
    if s.is_empty() {
        None
    } else {
        Some(s.join("/"))
    }
}

fn token_value(name: &str, f: &FileFacts, d: Option<&ResolvedDate>) -> Option<String> {
    let nz = |s: &Option<String>| s.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(|v| v.to_string());
    match name {
        "year" => d.map(|d| format!("{:04}", d.year)),
        "month" => d.map(|d| format!("{:02}", d.month)),
        "day" => d.map(|d| format!("{:02}", d.day)),
        "hour" => d.map(|d| format!("{:02}", d.hour)),
        "minute" => d.map(|d| format!("{:02}", d.minute)),
        "second" => d.map(|d| format!("{:02}", d.second)),
        "month_name" => d.map(|d| MONTHS[(d.month - 1) as usize].to_string()),
        "month_short" => d.map(|d| MONTHS[(d.month - 1) as usize][..3].to_string()),
        "date" => d.map(|d| format!("{:04}-{:02}-{:02}", d.year, d.month, d.day)),
        "time" => d.map(|d| format!("{:02}{:02}{:02}", d.hour, d.minute, d.second)),
        "quarter" => d.map(|d| format!("Q{}", (d.month - 1) / 3 + 1)),
        "decade" => d.map(|d| format!("{}s", d.year - d.year % 10)),
        "date_source" => Some(d.map(|d| d.source).unwrap_or("none").to_string()),
        "camera" => camera_of(f),
        "camera_make" => nz(&f.camera_make),
        "camera_model" => nz(&f.camera_model),
        "lens" => nz(&f.lens),
        "ext" => Some(f.extension.to_lowercase()),
        "EXT" => Some(f.extension.to_uppercase()),
        "format" => Some(crate::formats::canonical_format_label(&f.extension)),
        "category" => Some(category_label(&f.category).to_string()),
        "ai_label" => nz(&f.ai_label),
        "orientation" => orientation_of(f).map(str::to_string),
        "gps" => if f.has_gps { Some("Geotagged".into()) } else { None },
        "original" => Some(original_stem(f)),
        "source_folder" => Path::new(&f.path)
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string()),
        "source_path" => source_path_of(f),
        "width" => f.width.map(|v| v.to_string()),
        "height" => f.height.map(|v| v.to_string()),
        _ => None,
    }
}

pub const DATE_TOKENS: &[&str] = &[
    "year", "month", "day", "hour", "minute", "second", "month_name", "month_short", "date", "time", "quarter", "decade",
];

pub const ALL_TOKENS: &[&str] = &[
    "year", "month", "day", "hour", "minute", "second", "month_name", "month_short", "date", "time", "quarter",
    "decade", "date_source", "camera", "camera_make", "camera_model", "lens", "ext", "EXT", "format", "category",
    "ai_label", "orientation", "gps", "original", "source_folder", "source_path", "width", "height",
];

fn template_uses_date(t: &str) -> bool {
    DATE_TOKENS.iter().any(|tok| t.contains(&format!("{{{}}}", tok)) || t.contains(&format!("{{{}|", tok)))
}

/// Render a template. Tokens look like `{camera}` or `{camera|No Camera}` (fallback).
/// The result is a `/`-separated relative path whose components are all sanitised.
pub fn render_template(t: &str, f: &FileFacts, d: Option<&ResolvedDate>, unknown: &str) -> String {
    let mut out = String::new();
    let mut rest = t;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let inner = &after[..close];
                let (name, fallback) = match inner.find('|') {
                    Some(p) => (&inner[..p], Some(&inner[p + 1..])),
                    None => (inner, None),
                };
                let name = name.trim();
                let val = token_value(name, f, d);
                let text = match val {
                    Some(v) if name == "source_path" => v,
                    Some(v) => sanitize_component(&v),
                    None => sanitize_component(fallback.unwrap_or(unknown)),
                };
                out.push_str(&text);
                rest = &after[close + 1..];
            }
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.split('/')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(sanitize_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn field_value(field: &str, f: &FileFacts, d: Option<&ResolvedDate>) -> String {
    match field {
        "extension" => f.extension.to_lowercase(),
        "format" => crate::formats::canonical_format_label(&f.extension),
        "category" => f.category.clone(),
        "camera" => camera_of(f).unwrap_or_default(),
        "camera_make" => f.camera_make.clone().unwrap_or_default(),
        "camera_model" => f.camera_model.clone().unwrap_or_default(),
        "lens" => f.lens.clone().unwrap_or_default(),
        "path" => f.path.clone(),
        "file_name" => f.file_name.clone(),
        "ai_label" => f.ai_label.clone().unwrap_or_default(),
        "date_source" => d.map(|d| d.source).unwrap_or("none").to_string(),
        "year" => d.map(|d| d.year.to_string()).unwrap_or_default(),
        "month" => d.map(|d| d.month.to_string()).unwrap_or_default(),
        "orientation" => orientation_of(f).unwrap_or("").to_lowercase(),
        "has_gps" => if f.has_gps { "yes".into() } else { "no".into() },
        "width" => f.width.map(|v| v.to_string()).unwrap_or_default(),
        "height" => f.height.map(|v| v.to_string()).unwrap_or_default(),
        "size_mb" => format!("{:.3}", f.size as f64 / 1_048_576.0),
        _ => String::new(),
    }
}

pub fn condition_matches(c: &RuleCondition, f: &FileFacts, d: Option<&ResolvedDate>) -> bool {
    let v = field_value(&c.field, f, d);
    let vl = v.to_lowercase();
    let want = c.value.trim();
    let wl = want.to_lowercase();
    let list = || wl.split(',').map(|s| s.trim().trim_start_matches('.').to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>();
    match c.op.as_str() {
        "is" => vl == wl,
        "is_not" => vl != wl,
        "contains" => vl.contains(&wl),
        "not_contains" => !vl.contains(&wl),
        "in" => list().iter().any(|x| *x == vl),
        "not_in" => !list().iter().any(|x| *x == vl),
        "glob" => {
            if c.field == "path" {
                path_matches_pattern(want, &v)
            } else {
                glob_match(want, &v)
            }
        }
        "empty" => v.trim().is_empty(),
        "not_empty" => !v.trim().is_empty(),
        "gt" | "lt" => match (v.parse::<f64>(), want.parse::<f64>()) {
            (Ok(a), Ok(b)) => if c.op == "gt" { a > b } else { a < b },
            _ => false,
        },
        _ => false,
    }
}

pub fn rule_matches(r: &SortRule, f: &FileFacts, d: Option<&ResolvedDate>) -> bool {
    r.enabled && r.conditions.iter().all(|c| condition_matches(c, f, d))
}

/// Where one photo should go according to the settings (no disk access).
#[derive(Debug, Clone, Serialize)]
pub struct Placement {
    /// `None` when a rule says "skip".
    pub dest: Option<PathBuf>,
    pub rule: String,
    pub date_source: String,
}

pub fn place(f: &FileFacts, s: &Settings) -> Placement {
    let ss = &s.sort;
    let d = resolve_date(f, &ss.date_priority, ss.mtime_utc_offset_minutes);
    let rule = ss.rules.iter().find(|r| rule_matches(r, f, d.as_ref()));
    let date_source = d.map(|d| d.source).unwrap_or("none").to_string();
    if let Some(r) = rule {
        if r.action == "skip" {
            return Placement { dest: None, rule: r.name.clone(), date_source };
        }
    }
    let folder_t = rule.map(|r| r.folder_template.trim()).filter(|t| !t.is_empty()).unwrap_or(&ss.folder_template);
    let file_t = rule.map(|r| r.file_template.trim()).filter(|t| !t.is_empty()).unwrap_or(&ss.file_template);
    let folder_t = if d.is_none() && template_uses_date(folder_t) { ss.unknown_date_folder.as_str() } else { folder_t };
    let folder = render_template(folder_t, f, d.as_ref(), &ss.unknown_value);
    let mut stem = render_template(file_t, f, d.as_ref(), &ss.unknown_value).replace('/', "_");
    if stem.is_empty() {
        stem = sanitize_component(&original_stem(f));
    }
    let ext = Path::new(&f.file_name)
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| f.extension.clone());
    let file_name = if ext.is_empty() { stem } else { format!("{}.{}", stem, ext) };
    let mut dest = PathBuf::from(ss.destination_root.trim_end_matches('/'));
    for c in folder.split('/').filter(|c| !c.is_empty()) {
        dest.push(c);
    }
    dest.push(file_name);
    Placement {
        dest: Some(dest),
        rule: rule.map(|r| r.name.clone()).unwrap_or_else(|| "default".into()),
        date_source,
    }
}

const FACTS_SQL: &str = "SELECT i.path, i.file_name, i.extension, i.format_category, i.file_size, i.modified_time,
        i.width, i.height, i.date_taken, i.camera_make, i.camera_model, i.lens_model,
        i.gps_lat, i.file_hash, a.label
     FROM images i LEFT JOIN ai_labels a ON a.path = i.path";

fn facts_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileFacts> {
    Ok(FileFacts {
        path: r.get(0)?,
        file_name: r.get(1)?,
        extension: r.get(2)?,
        category: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        mtime_ns: r.get(5)?,
        width: r.get::<_, Option<i64>>(6)?.map(|v| v as u32),
        height: r.get::<_, Option<i64>>(7)?.map(|v| v as u32),
        date_taken: r.get(8)?,
        camera_make: r.get(9)?,
        camera_model: r.get(10)?,
        lens: r.get(11)?,
        has_gps: r.get::<_, Option<f64>>(12)?.is_some(),
        file_hash: r.get(13)?,
        ai_label: r.get(14)?,
        source_root: None,
    })
}

pub fn facts_for_path(db: &Database, path: &str) -> Result<Option<FileFacts>> {
    let sql = format!("{} WHERE i.path = ?1", FACTS_SQL);
    let mut stmt = db.conn().prepare(&sql)?;
    let mut rows = stmt.query_map(params![path], facts_from_row)?;
    Ok(match rows.next() {
        Some(r) => Some(r?),
        None => None,
    })
}

fn under(path: &str, root: &str) -> bool {
    let r = root.trim_end_matches('/');
    !r.is_empty() && (path == r || path.starts_with(&format!("{}/", r)))
}

fn source_root_for<'a>(path: &str, sources: &'a [String]) -> Option<&'a String> {
    sources.iter().filter(|s| under(path, s)).max_by_key(|s| s.len())
}

/// Preview the destination of a sample of photos with (possibly unsaved) settings.
pub fn preview(db: &Database, s: &Settings, limit: usize) -> Result<Vec<serde_json::Value>> {
    let sources: Vec<String> = s.sort.source_roots.iter().map(|r| r.trim_end_matches('/').to_string()).collect();
    let mut stmt = db.conn().prepare(&format!("{} ORDER BY i.id DESC", FACTS_SQL))?;
    let rows = stmt.query_map([], facts_from_row)?;
    let mut out = Vec::new();
    for r in rows {
        let mut f = r?;
        let src = match source_root_for(&f.path, &sources) {
            Some(x) => x.clone(),
            None => continue,
        };
        if under(&f.path, &s.sort.destination_root) && s.sort.skip_already_sorted {
            continue;
        }
        f.source_root = Some(src);
        let p = place(&f, s);
        out.push(serde_json::json!({
            "path": f.path,
            "dest": p.dest.map(|d| d.to_string_lossy().to_string()),
            "rule": p.rule,
            "date_source": p.date_source,
            "ai_label": f.ai_label,
        }));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// Destination inside the duplicates folder for `src`.
pub fn quarantine_path(src: &Path, s: &Settings, roots: &[PathBuf], sub: Option<&str>) -> PathBuf {
    let mut q = PathBuf::from(s.dedupe.quarantine_root.trim_end_matches('/'));
    if let Some(sub) = sub {
        q.push(sub);
    }
    let name = src.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    if s.dedupe.preserve_structure {
        if let Some(root) = containing_root(src, roots) {
            if let Ok(rel) = src.strip_prefix(&root) {
                return q.join(rel);
            }
        }
    }
    q.join(name)
}

/// Build the initial-sort plan for every catalogued photo under the sort sources.
/// Read-only with respect to photos.
pub fn build_plan(db_path: &Path, s: &Settings, ctx: &JobCtx) -> Result<serde_json::Value> {
    if s.sort.destination_root.trim().is_empty() {
        anyhow::bail!("Set a sort destination first");
    }
    let reader = Database::open(db_path)?;
    let mut writer = Database::open(db_path)?;
    let dest_root = s.sort.destination_root.trim_end_matches('/').to_string();
    let sources: Vec<String> = s.sort.source_roots.iter().map(|r| r.trim_end_matches('/').to_string()).filter(|r| !r.is_empty()).collect();
    if sources.is_empty() {
        anyhow::bail!("Add at least one sort source folder");
    }
    let quarantine = s.dedupe.quarantine_root.trim_end_matches('/').to_string();
    let incoming = s.incoming.folder.trim_end_matches('/').to_string();

    ctx.set_phase("planning");
    let total: i64 = reader.conn().query_row("SELECT COUNT(*) FROM images", [], |r| r.get(0))?;
    ctx.set_total(total as u64);

    // Destination name -> (size, hash, path) of the file that occupies / will occupy it.
    let mut taken: HashMap<u128, (u64, Option<Vec<u8>>, String)> = HashMap::new();
    let key = |p: &Path| xxh3_128(p.to_string_lossy().to_lowercase().as_bytes());

    // Pass 1: photos already in the destination keep their names.
    if s.sort.skip_already_sorted {
        let mut stmt = reader.conn().prepare("SELECT path, file_size, file_hash FROM images")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let path: String = r.get(0)?;
            if under(&path, &dest_root) {
                taken.insert(key(Path::new(&path)), (r.get::<_, i64>(1)? as u64, r.get(2)?, path));
            }
        }
    }

    let tx = writer.conn_mut().transaction()?;
    tx.execute("DELETE FROM sort_plan", [])?;
    let mut counts: HashMap<&'static str, u64> = HashMap::new();
    {
        let mut ins = tx.prepare(
            "INSERT INTO sort_plan (path, dest, action, rule, date_source, dup_of, size, status, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'planned', ?8)",
        )?;
        let mut stmt = reader.conn().prepare(&format!("{} ORDER BY i.path", FACTS_SQL))?;
        let rows = stmt.query_map([], facts_from_row)?;
        for r in rows {
            if ctx.cancelled() {
                anyhow::bail!("cancelled");
            }
            ctx.inc_done();
            let mut f = r?;
            let src = match source_root_for(&f.path, &sources) {
                Some(x) => x.clone(),
                None => continue,
            };
            f.source_root = Some(src);
            let (action, dest, rule, dsrc, dup_of, note): (&'static str, Option<String>, String, String, Option<String>, Option<String>);
            if (!quarantine.is_empty() && under(&f.path, &quarantine))
                || (!incoming.is_empty() && under(&f.path, &incoming))
                || matches_any(&s.sort.exclude_patterns, &f.path)
            {
                action = "excluded";
                dest = None;
                rule = "exclude".into();
                dsrc = String::new();
                dup_of = None;
                note = None;
            } else if s.sort.skip_already_sorted && under(&f.path, &dest_root) {
                action = "already_sorted";
                dest = None;
                rule = String::new();
                dsrc = String::new();
                dup_of = None;
                note = None;
            } else {
                let p = place(&f, s);
                rule = p.rule;
                dsrc = p.date_source;
                match p.dest {
                    None => {
                        action = "skip";
                        dest = None;
                        dup_of = None;
                        note = None;
                    }
                    Some(d) if d.to_string_lossy() == f.path => {
                        action = "in_place";
                        dest = None;
                        dup_of = None;
                        note = None;
                        taken.insert(key(&d), (f.size, f.file_hash.clone(), f.path.clone()));
                    }
                    Some(d) => {
                        let mut cand = d.clone();
                        let mut n = 0;
                        let mut dup: Option<String> = None;
                        loop {
                            match taken.get(&key(&cand)) {
                                None => break,
                                Some((size, hash, owner)) => {
                                    if s.sort.identical_collision_to_duplicates
                                        && *size == f.size
                                        && hash.is_some()
                                        && *hash == f.file_hash
                                    {
                                        dup = Some(owner.clone());
                                        break;
                                    }
                                    n += 1;
                                    cand = crate::paths::with_suffix(&d, n);
                                }
                            }
                        }
                        if let Some(owner) = dup {
                            action = "duplicate";
                            dest = None;
                            dup_of = Some(owner);
                            note = Some("identical to the file planned at the same name".into());
                        } else {
                            taken.insert(key(&cand), (f.size, f.file_hash.clone(), f.path.clone()));
                            action = "move";
                            note = if n > 0 { Some(format!("name clash: renamed with suffix _{}", n)) } else { None };
                            dest = Some(cand.to_string_lossy().to_string());
                            dup_of = None;
                        }
                    }
                }
            }
            *counts.entry(action).or_insert(0) += 1;
            ins.execute(params![f.path, dest, action, rule, dsrc, dup_of, f.size as i64, note])?;
        }
    }
    tx.commit()?;
    drop(taken);
    Ok(serde_json::json!({ "planned": counts }))
}

pub fn plan_summary(db: &Database) -> Result<serde_json::Value> {
    let mut by_action = Vec::new();
    {
        let mut stmt = db.conn().prepare(
            "SELECT action, status, COUNT(*), COALESCE(SUM(size),0) FROM sort_plan GROUP BY action, status ORDER BY action, status",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            by_action.push(serde_json::json!({
                "action": r.get::<_, String>(0)?,
                "status": r.get::<_, String>(1)?,
                "count": r.get::<_, i64>(2)?,
                "bytes": r.get::<_, i64>(3)?,
            }));
        }
    }
    let mut by_rule = Vec::new();
    {
        let mut stmt = db.conn().prepare(
            "SELECT COALESCE(rule,''), COUNT(*) FROM sort_plan WHERE action IN ('move','duplicate','skip') GROUP BY rule ORDER BY COUNT(*) DESC LIMIT 30",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            by_rule.push(serde_json::json!({ "rule": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)? }));
        }
    }
    let mut by_date_source = Vec::new();
    {
        let mut stmt = db.conn().prepare(
            "SELECT COALESCE(date_source,''), COUNT(*) FROM sort_plan WHERE action = 'move' GROUP BY date_source ORDER BY COUNT(*) DESC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            by_date_source.push(serde_json::json!({ "source": r.get::<_, String>(0)?, "count": r.get::<_, i64>(1)? }));
        }
    }
    Ok(serde_json::json!({ "by_action": by_action, "by_rule": by_rule, "by_date_source": by_date_source }))
}

#[derive(Debug, Serialize)]
pub struct PlanRow {
    pub path: String,
    pub dest: Option<String>,
    pub action: String,
    pub rule: Option<String>,
    pub date_source: Option<String>,
    pub dup_of: Option<String>,
    pub size: i64,
    pub status: String,
    pub final_path: Option<String>,
    pub note: Option<String>,
}

pub fn plan_page(db: &Database, action: Option<&str>, status: Option<&str>, q: Option<&str>, limit: usize, offset: usize) -> Result<serde_json::Value> {
    let mut where_parts = vec!["1=1".to_string()];
    let mut binds: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(a) = action.filter(|s| !s.is_empty()) {
        where_parts.push("action = ?".into());
        binds.push(a.to_string().into());
    }
    if let Some(st) = status.filter(|s| !s.is_empty()) {
        where_parts.push("status = ?".into());
        binds.push(st.to_string().into());
    }
    if let Some(q) = q.map(str::trim).filter(|s| !s.is_empty()) {
        where_parts.push("(path LIKE ? OR dest LIKE ?)".into());
        let pat = format!("%{}%", q);
        binds.push(pat.clone().into());
        binds.push(pat.into());
    }
    let w = where_parts.join(" AND ");
    let total: i64 = db.conn().query_row(
        &format!("SELECT COUNT(*) FROM sort_plan WHERE {}", w),
        rusqlite::params_from_iter(binds.iter()),
        |r| r.get(0),
    )?;
    let mut b2 = binds.clone();
    b2.push((limit as i64).into());
    b2.push((offset as i64).into());
    let mut stmt = db.conn().prepare(&format!(
        "SELECT path, dest, action, rule, date_source, dup_of, size, status, final_path, note
         FROM sort_plan WHERE {} ORDER BY id LIMIT ? OFFSET ?",
        w
    ))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(b2.iter()), |r| {
            Ok(PlanRow {
                path: r.get(0)?,
                dest: r.get(1)?,
                action: r.get(2)?,
                rule: r.get(3)?,
                date_source: r.get(4)?,
                dup_of: r.get(5)?,
                size: r.get(6)?,
                status: r.get(7)?,
                final_path: r.get(8)?,
                note: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(serde_json::json!({ "total": total, "rows": rows }))
}

const SIDECAR_EXTS: &[&str] = &["xmp", "XMP", "aae", "AAE", "thm", "THM"];

/// Move `.xmp` / `.aae` / `.thm` files that belong to `src` next to `final_path`.
pub fn move_sidecars(mover: &Mover<'_>, src: &Path, final_path: &Path) -> usize {
    let (dir, stem, name) = match (src.parent(), src.file_stem(), src.file_name()) {
        (Some(d), Some(s), Some(n)) => (d, s.to_string_lossy().to_string(), n.to_string_lossy().to_string()),
        _ => return 0,
    };
    let new_stem = final_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let new_name = final_path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let new_dir = match final_path.parent() {
        Some(p) => p,
        None => return 0,
    };
    let mut moved = 0;
    for ext in SIDECAR_EXTS {
        // IMG_1.xmp style and IMG_1.CR2.xmp style
        for (cand, target) in [
            (dir.join(format!("{}.{}", stem, ext)), new_dir.join(format!("{}.{}", new_stem, ext))),
            (dir.join(format!("{}.{}", name, ext)), new_dir.join(format!("{}.{}", new_name, ext))),
        ] {
            if let Ok(m) = std::fs::symlink_metadata(&cand) {
                if m.is_file() && mover.move_file(&cand, &target, "sidecar", CatalogUpdate::Relocate).is_ok() {
                    moved += 1;
                }
            }
        }
    }
    moved
}

/// Move one photo to `dest`, sending it to the duplicates folder instead when the
/// destination already holds a byte-identical copy (if enabled).
/// Returns (status, final_path).
pub fn move_one(mover: &Mover<'_>, s: &Settings, roots: &[PathBuf], src: &Path, dest: &Path, reason: &str) -> Result<(&'static str, PathBuf)> {
    if s.sort.identical_collision_to_duplicates && !s.dedupe.quarantine_root.trim().is_empty() {
        if let Ok(m) = std::fs::symlink_metadata(dest) {
            if m.is_file() {
                if let Ok(CompareResult::Identical { .. }) = compare_files(src, dest) {
                    let q = quarantine_path(src, s, roots, None);
                    let fin = mover.move_file(src, &q, "duplicate:identical_at_destination", CatalogUpdate::Forget)?;
                    return Ok(("duplicate_moved", fin));
                }
            }
        }
    }
    let fin = mover.move_file(src, dest, reason, CatalogUpdate::Relocate)?;
    if s.sort.move_sidecars {
        move_sidecars(mover, src, &fin);
    }
    Ok(("moved", fin))
}

/// Execute the current plan. Indexing is paused for the duration if enabled.
pub fn execute_plan(db_path: &Path, s: &Settings, roots: &[PathBuf], var_dir: &Path, ctx: &JobCtx) -> Result<serde_json::Value> {
    let db = Database::open(db_path)?;
    let todo: i64 = db.conn().query_row(
        "SELECT COUNT(*) FROM sort_plan WHERE status = 'planned' AND action IN ('move','duplicate')",
        [],
        |r| r.get(0),
    )?;
    if todo == 0 {
        anyhow::bail!("Nothing to move: build a plan first");
    }
    if s.dedupe.quarantine_root.trim().is_empty() {
        let dups: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM sort_plan WHERE status = 'planned' AND action = 'duplicate'", [], |r| r.get(0))?;
        if dups > 0 {
            anyhow::bail!("The plan sends duplicates to the duplicates folder: set one in Duplicates > Cleanup");
        }
    }
    ctx.set_phase("pausing Synology indexing");
    let _pause = crate::indexing::PauseGuard::new(s.sort.pause_indexing, &s.indexing, var_dir, "initial sort");
    let run_id = journal::create_run(&db, "sort")?;
    let mover = Mover { db: &db, run_id, roots };
    ctx.set_phase("moving");
    ctx.set_total(todo as u64);
    let (mut moved, mut dups, mut failed, mut missing) = (0u64, 0u64, 0u64, 0u64);

    for pass in ["move", "duplicate"] {
        let mut last_id = 0i64;
        loop {
            let batch: Vec<(i64, String, Option<String>, Option<String>)> = {
                let mut stmt = db.conn().prepare(
                    "SELECT id, path, dest, dup_of FROM sort_plan
                     WHERE status = 'planned' AND action = ?1 AND id > ?2 ORDER BY id LIMIT 500",
                )?;
                let it = stmt.query_map(params![pass, last_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
                it.collect::<rusqlite::Result<Vec<_>>>()?
            };
            if batch.is_empty() {
                break;
            }
            for (id, path, dest, dup_of) in batch {
                last_id = id;
                if ctx.cancelled() {
                    let summary = serde_json::json!({ "moved": moved, "duplicates": dups, "failed": failed, "missing": missing, "cancelled": true });
                    journal::finish_run(&db, run_id, "cancelled", &summary)?;
                    return Ok(summary);
                }
                ctx.set_current(&path);
                let src = PathBuf::from(&path);
                if std::fs::symlink_metadata(&src).is_err() {
                    missing += 1;
                    db.conn().execute("UPDATE sort_plan SET status = 'missing' WHERE id = ?1", params![id])?;
                    ctx.inc_done();
                    continue;
                }
                let outcome: Result<(&'static str, PathBuf, Option<String>)> = if pass == "move" {
                    let dest = PathBuf::from(dest.unwrap_or_default());
                    move_one(&mover, s, roots, &src, &dest, "sort").map(|(st, p)| (st, p, None))
                } else {
                    // Verify the duplicate against its master's current location.
                    let master: Option<String> = dup_of.as_ref().and_then(|m| {
                        db.conn()
                            .query_row(
                                "SELECT COALESCE(final_path, path) FROM sort_plan WHERE path = ?1",
                                params![m],
                                |r| r.get(0),
                            )
                            .ok()
                    });
                    match master.as_deref().map(|m| compare_files(&src, Path::new(m))) {
                        Some(Ok(CompareResult::Identical { .. })) => {
                            let q = quarantine_path(&src, s, roots, None);
                            mover
                                .move_file(&src, &q, "duplicate:identical_in_sort", CatalogUpdate::Forget)
                                .map(|p| ("duplicate_moved", p, None))
                        }
                        _ => {
                            // Not provably identical: sort it normally next to the master.
                            let base = master.map(PathBuf::from).unwrap_or_else(|| src.clone());
                            let dest = base.with_file_name(src.file_name().unwrap_or_default());
                            move_one(&mover, s, roots, &src, &dest, "sort")
                                .map(|(st, p)| (st, p, Some("not identical on verification; sorted normally".to_string())))
                        }
                    }
                };
                match outcome {
                    Ok((status, fin, note)) => {
                        if status == "moved" {
                            moved += 1;
                        } else {
                            dups += 1;
                        }
                        db.conn().execute(
                            "UPDATE sort_plan SET status = ?1, final_path = ?2, note = COALESCE(?3, note) WHERE id = ?4",
                            params![status, fin.to_string_lossy().as_ref(), note, id],
                        )?;
                    }
                    Err(e) => {
                        failed += 1;
                        ctx.inc_error();
                        db.conn().execute(
                            "UPDATE sort_plan SET status = 'error', note = ?1 WHERE id = ?2",
                            params![format!("{:#}", e), id],
                        )?;
                    }
                }
                ctx.inc_done();
            }
        }
    }
    let summary = serde_json::json!({ "run_id": run_id, "moved": moved, "duplicates": dups, "failed": failed, "missing": missing });
    journal::finish_run(&db, run_id, "completed", &summary)?;
    db.checkpoint_wal();
    ctx.set_phase("resuming Synology indexing");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> FileFacts {
        FileFacts {
            path: "/v/Photos/Phone/IMG_20190714_183205.jpg".into(),
            file_name: "IMG_20190714_183205.jpg".into(),
            extension: "jpg".into(),
            category: "raster".into(),
            size: 1000,
            mtime_ns: 1_600_000_000_000_000_000,
            width: Some(4000),
            height: Some(3000),
            camera_make: Some("Canon".into()),
            camera_model: Some("Canon EOS R5".into()),
            source_root: Some("/v/Photos".into()),
            ..Default::default()
        }
    }

    #[test]
    fn filename_dates() {
        let d = date_from_filename("IMG_20190714_183205.jpg").unwrap();
        assert_eq!((d.year, d.month, d.day, d.hour, d.minute, d.second), (2019, 7, 14, 18, 32, 5));
        let d = date_from_filename("2018-02-03 10.11.12.png").unwrap();
        assert_eq!((d.year, d.month, d.day, d.hour), (2018, 2, 3, 10));
        assert!(date_from_filename("IMG_1234.JPG").is_none());
        assert!(date_from_filename("1563100000.jpg").is_none());
        assert!(date_from_filename("20191345.jpg").is_none());
    }

    #[test]
    fn mtime_date() {
        let d = date_from_mtime(1_600_000_000_000_000_000, 0).unwrap();
        assert_eq!((d.year, d.month, d.day, d.hour), (2020, 9, 13, 12));
    }

    #[test]
    fn date_priority_falls_back() {
        let f = facts();
        let d = resolve_date(&f, &["exif".into(), "filename".into(), "mtime".into()], 0).unwrap();
        assert_eq!(d.source, "filename");
        let mut g = f.clone();
        g.date_taken = Some("2001-02-03 04:05:06".into());
        assert_eq!(resolve_date(&g, &["exif".into()], 0).unwrap().year, 2001);
    }

    #[test]
    fn templates_render() {
        let f = facts();
        let d = resolve_date(&f, &["filename".into()], 0);
        assert_eq!(render_template("{year}/{month_name}/{camera}", &f, d.as_ref(), "Unknown"), "2019/July/Canon EOS R5");
        assert_eq!(render_template("{lens|No Lens}/{orientation}", &f, d.as_ref(), "Unknown"), "No Lens/Landscape");
        assert_eq!(render_template("{source_path}/{ai_label}", &f, d.as_ref(), "Unknown"), "Phone/Unknown");
        assert_eq!(render_template("{date}_{time}_{original}", &f, d.as_ref(), "U"), "2019-07-14_183205_IMG_20190714_183205");
    }

    #[test]
    fn rules_and_place() {
        let mut s = Settings::default();
        s.sort.destination_root = "/v/Photos/Sorted".into();
        s.sort.rules.push(SortRule {
            name: "raw".into(),
            conditions: vec![RuleCondition { field: "extension".into(), op: "in".into(), value: "cr2, .nef".into() }],
            folder_template: "RAW/{year}".into(),
            ..Default::default()
        });
        s.sort.rules.push(SortRule {
            name: "skip-phone".into(),
            conditions: vec![RuleCondition { field: "path".into(), op: "glob".into(), value: "Phone".into() }],
            action: "skip".into(),
            ..Default::default()
        });
        let mut f = facts();
        assert!(place(&f, &s).dest.is_none());
        f.path = "/v/Photos/Cam/IMG_20190714_183205.cr2".into();
        f.file_name = "IMG_20190714_183205.cr2".into();
        f.extension = "cr2".into();
        let p = place(&f, &s);
        assert_eq!(p.dest.unwrap(), PathBuf::from("/v/Photos/Sorted/RAW/2019/IMG_20190714_183205.cr2"));
        assert_eq!(p.rule, "raw");
        f.extension = "jpg".into();
        f.file_name = "noday.jpg".into();
        f.mtime_ns = 0;
        s.sort.date_priority = vec!["exif".into(), "filename".into()];
        let p = place(&f, &s);
        assert_eq!(p.dest.unwrap(), PathBuf::from("/v/Photos/Sorted/Unknown Date/noday.jpg"));
    }
}

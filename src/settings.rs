//! Persistent, UI-editable settings for sorting, the incoming folder watcher,
//! duplicate cleanup, AI (vision LLM) labeling, and Synology indexing control.
//!
//! Stored as JSON next to the SQLite database (`settings.json`).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub sort: SortSettings,
    pub incoming: IncomingSettings,
    pub dedupe: DedupeSettings,
    pub ai: AiSettings,
    pub indexing: IndexingSettings,
}

/// One condition inside a sort rule, e.g. `extension in "cr2,nef"`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RuleCondition {
    /// extension, format, category, camera, camera_make, camera_model, lens, path,
    /// file_name, ai_label, date_source, year, orientation, has_gps, width, height, size_mb
    pub field: String,
    /// is, is_not, contains, not_contains, in, glob, gt, lt
    pub op: String,
    pub value: String,
}

/// A sort rule: when ALL conditions match, the rule's action/templates apply.
/// Rules are evaluated top to bottom; the first match wins.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SortRule {
    pub name: String,
    pub enabled: bool,
    pub conditions: Vec<RuleCondition>,
    /// "sort" (move using this rule's templates) or "skip" (leave the file where it is)
    pub action: String,
    /// Empty means "use the default folder template".
    pub folder_template: String,
    /// Empty means "use the default file template".
    pub file_template: String,
}

impl Default for SortRule {
    fn default() -> Self {
        Self {
            name: "New rule".into(),
            enabled: true,
            conditions: Vec::new(),
            action: "sort".into(),
            folder_template: String::new(),
            file_template: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SortSettings {
    /// Folders whose photos are sorted by the initial sort.
    pub source_roots: Vec<String>,
    /// Root folder sorted photos are moved into.
    pub destination_root: String,
    /// Folder template relative to `destination_root`, e.g. `{year}/{year}-{month}`.
    pub folder_template: String,
    /// File name template without extension, e.g. `{original}`.
    pub file_template: String,
    /// Order in which date sources are tried: `exif`, `filename`, `mtime`.
    pub date_priority: Vec<String>,
    /// Used when a token has no value (e.g. no camera model).
    pub unknown_value: String,
    /// Folder (relative to destination) for photos without any usable date.
    pub unknown_date_folder: String,
    /// Minutes east of UTC used when the date comes from the file modification time.
    pub mtime_utc_offset_minutes: i32,
    pub rules: Vec<SortRule>,
    /// Glob / folder patterns never touched by the sorter.
    pub exclude_patterns: Vec<String>,
    /// Move `.xmp` / `.aae` / `.thm` sidecars together with their photo.
    pub move_sidecars: bool,
    /// Leave files already inside `destination_root` where they are.
    pub skip_already_sorted: bool,
    /// When the target name is taken by a byte-identical file, move the newcomer
    /// to the duplicates folder instead of creating `name_1.jpg`.
    pub identical_collision_to_duplicates: bool,
    /// Stop Synology indexing services while the initial sort scans and moves.
    pub pause_indexing: bool,
}

impl Default for SortSettings {
    fn default() -> Self {
        Self {
            source_roots: Vec::new(),
            destination_root: String::new(),
            folder_template: "{year}/{year}-{month}".into(),
            file_template: "{original}".into(),
            date_priority: vec!["exif".into(), "filename".into(), "mtime".into()],
            unknown_value: "Unknown".into(),
            unknown_date_folder: "Unknown Date".into(),
            mtime_utc_offset_minutes: 0,
            rules: Vec::new(),
            exclude_patterns: Vec::new(),
            move_sidecars: true,
            skip_already_sorted: true,
            identical_collision_to_duplicates: true,
            pause_indexing: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IncomingSettings {
    pub enabled: bool,
    /// "To be sorted" drop folder watched for new photos.
    pub folder: String,
    /// Fallback polling interval (inotify wakes the watcher immediately on Linux).
    pub poll_secs: u64,
    /// A file must be unchanged for this long before it is moved (copy finished).
    pub settle_secs: u64,
    /// Label new photos with the AI endpoint before sorting (needs AI enabled).
    pub use_ai: bool,
    /// Send exact duplicates of photos already in the library to the duplicates folder.
    pub dedupe_against_library: bool,
}

impl Default for IncomingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: String::new(),
            poll_secs: 60,
            settle_secs: 20,
            use_ai: false,
            dedupe_against_library: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DedupeSettings {
    /// Folders / patterns holding the ORIGINAL copies. Any exact duplicate outside
    /// these is marked for removal (moved to `quarantine_root`, never deleted).
    pub originals_patterns: Vec<String>,
    /// Patterns that are never moved even when they are duplicates.
    pub protected_patterns: Vec<String>,
    /// Single folder all removed duplicates are moved into.
    pub quarantine_root: String,
    /// Keep the original folder structure inside `quarantine_root`.
    pub preserve_structure: bool,
}

impl Default for DedupeSettings {
    fn default() -> Self {
        Self {
            originals_patterns: Vec::new(),
            protected_patterns: Vec::new(),
            quarantine_root: String::new(),
            preserve_structure: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub enabled: bool,
    /// OpenAI-compatible base URL, e.g. `http://192.168.1.20:11434/v1`.
    pub base_url: String,
    /// Optional bearer token. Never returned by the API once saved.
    pub api_key: String,
    pub model: String,
    /// The model must answer with exactly one of these labels.
    pub categories: Vec<String>,
    /// Extra instructions appended to the built-in prompt.
    pub prompt_extra: String,
    /// Longest side of the preview sent to the model.
    pub image_max_dim: u32,
    pub max_tokens: u32,
    pub timeout_secs: u64,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            api_key: String::new(),
            model: String::new(),
            categories: [
                "People", "Family", "Pets", "Nature", "Travel", "City", "Food", "Events",
                "Documents", "Screenshots", "Art", "Other",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            prompt_extra: String::new(),
            image_max_dim: 512,
            max_tokens: 200,
            timeout_secs: 120,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexingSettings {
    /// DSM packages stopped during the initial sort (only if running) and restarted after.
    pub packages: Vec<String>,
    /// DSM system services stopped during the initial sort (only if active) and restarted after.
    pub services: Vec<String>,
}

impl Default for IndexingSettings {
    fn default() -> Self {
        Self {
            packages: vec!["SynologyPhotos".into(), "MediaServer".into()],
            services: vec!["synoindexd".into()],
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sort: SortSettings::default(),
            incoming: IncomingSettings::default(),
            dedupe: DedupeSettings::default(),
            ai: AiSettings::default(),
            indexing: IndexingSettings::default(),
        }
    }
}

impl Settings {
    /// Defaults derived from the first configured scan root (the photo share).
    pub fn defaults_for_roots(roots: &[PathBuf]) -> Self {
        let mut s = Settings::default();
        if let Some(root) = roots.first() {
            let r = root.to_string_lossy().trim_end_matches('/').to_string();
            s.sort.source_roots = vec![r.clone()];
            s.sort.destination_root = format!("{}/Sorted", r);
            s.dedupe.quarantine_root = format!("{}/_Duplicates", r);
            s.incoming.folder = format!("{}/_Incoming", r);
            s.dedupe.originals_patterns = vec![format!("{}/Sorted", r)];
        }
        s
    }

    pub fn load_or_default(path: &Path, roots: &[PathBuf]) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                eprintln!("settings: cannot parse {} ({}); using defaults", path.display(), e);
                Settings::defaults_for_roots(roots)
            }),
            Err(_) => Settings::defaults_for_roots(roots),
        }
    }

    /// Atomically write settings (temp file + rename) so a crash never corrupts them.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Copy for the API: the AI key is replaced by an empty string.
    pub fn redacted(&self) -> serde_json::Value {
        let mut copy = self.clone();
        let has_key = !copy.ai.api_key.is_empty();
        copy.ai.api_key = String::new();
        let mut v = serde_json::to_value(copy).unwrap_or_default();
        v["ai"]["has_api_key"] = serde_json::Value::Bool(has_key);
        v
    }

    /// Resolve symlinks in every configured folder so prefix checks match the
    /// canonical paths stored in the catalog (e.g. `/var` vs `/private/var`).
    pub fn normalize_paths(&mut self) {
        use crate::paths::resolve_for_guard;
        let norm = |p: &mut String| {
            let t = p.trim().trim_end_matches('/').to_string();
            *p = if t.starts_with('/') {
                resolve_for_guard(Path::new(&t)).to_string_lossy().to_string()
            } else {
                t
            };
        };
        for s in self.sort.source_roots.iter_mut() {
            norm(s);
        }
        self.sort.source_roots.retain(|s| !s.is_empty());
        norm(&mut self.sort.destination_root);
        norm(&mut self.dedupe.quarantine_root);
        norm(&mut self.incoming.folder);
    }

    /// Folders the scanner must skip (the duplicates folder and the incoming drop folder).
    pub fn scan_exclusions(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for p in [&self.dedupe.quarantine_root, &self.incoming.folder] {
            let t = p.trim();
            if !t.is_empty() {
                out.push(PathBuf::from(t));
            }
        }
        out
    }

    /// Every folder the app is allowed to move files into must sit inside a scan root.
    pub fn validate(&self, roots: &[PathBuf]) -> Result<()> {
        use crate::paths::is_within_any;
        let check = |label: &str, value: &str, required: bool| -> Result<()> {
            let v = value.trim();
            if v.is_empty() {
                if required {
                    anyhow::bail!("{} is required", label);
                }
                return Ok(());
            }
            if !v.starts_with('/') {
                anyhow::bail!("{} must be an absolute path: {}", label, v);
            }
            if v.split('/').any(|c| c == "..") {
                anyhow::bail!("{} must not contain '..': {}", label, v);
            }
            if !roots.is_empty() && !is_within_any(Path::new(v), roots) {
                anyhow::bail!(
                    "{} ({}) must be inside a configured photo share: {}",
                    label,
                    v,
                    roots
                        .iter()
                        .map(|r| r.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            Ok(())
        };
        check("Sort destination", &self.sort.destination_root, false)?;
        for s in &self.sort.source_roots {
            check("Sort source", s, false)?;
        }
        check("Duplicates folder", &self.dedupe.quarantine_root, false)?;
        check("Incoming folder", &self.incoming.folder, self.incoming.enabled)?;
        if self.incoming.enabled && self.sort.destination_root.trim().is_empty() {
            anyhow::bail!("The incoming watcher needs a sort destination");
        }
        let q = self.dedupe.quarantine_root.trim();
        let d = self.sort.destination_root.trim();
        if !q.is_empty() && !d.is_empty() {
            let (qp, dp) = (Path::new(q), Path::new(d));
            if qp.starts_with(dp) || dp.starts_with(qp) {
                anyhow::bail!("The duplicates folder and the sort destination must not contain each other");
            }
        }
        let inc = self.incoming.folder.trim();
        if !inc.is_empty() && !d.is_empty() {
            let (ip, dp) = (Path::new(inc), Path::new(d));
            if ip.starts_with(dp) || dp.starts_with(ip) {
                anyhow::bail!("The incoming folder and the sort destination must not contain each other");
            }
        }
        if self.sort.folder_template.contains("..") || self.sort.file_template.contains("..") {
            anyhow::bail!("Templates must not contain '..'");
        }
        for k in &self.sort.date_priority {
            if !["exif", "filename", "mtime"].contains(&k.as_str()) {
                anyhow::bail!("Unknown date source '{}'", k);
            }
        }
        for r in &self.sort.rules {
            if r.action != "sort" && r.action != "skip" {
                anyhow::bail!("Rule '{}' has an unknown action '{}'", r.name, r.action);
            }
        }
        if self.incoming.settle_secs < 5 {
            anyhow::bail!("Incoming settle time must be at least 5 seconds");
        }
        Ok(())
    }
}

//! Supported image, RAW, and project file formats and classification helpers.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// High-level format category used for catalog filtering and cross-format duplicate grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FormatCategory {
    Raster,
    Raw,
    Project,
}

impl FormatCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            FormatCategory::Raster => "raster",
            FormatCategory::Raw => "raw",
            FormatCategory::Project => "project",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "raw" => FormatCategory::Raw,
            "project" => FormatCategory::Project,
            _ => FormatCategory::Raster,
        }
    }
}

pub const RASTER_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "tiff", "tif", "heic", "heif", "avif",
];

pub const RAW_EXTENSIONS: &[&str] = &[
    "raw", "cr2", "cr3", "nef", "arw", "dng", "orf", "rw2", "pef", "sr2", "raf",
];

pub const PROJECT_EXTENSIONS: &[&str] = &["psd", "psb"];

/// Classify a file path by its extension. Returns `(lowercase_ext, FormatCategory)` if supported.
pub fn classify_path(path: &Path) -> Option<(String, FormatCategory)> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    if RASTER_EXTENSIONS.contains(&ext.as_str()) {
        Some((ext, FormatCategory::Raster))
    } else if RAW_EXTENSIONS.contains(&ext.as_str()) {
        Some((ext, FormatCategory::Raw))
    } else if PROJECT_EXTENSIONS.contains(&ext.as_str()) {
        Some((ext, FormatCategory::Project))
    } else {
        None
    }
}

/// Normalize equivalent extensions (e.g. `jpeg` -> `jpg`, `tif` -> `tiff`) for format-pair labels.
pub fn canonical_format_label(ext: &str) -> String {
    match ext.to_lowercase().as_str() {
        "jpeg" | "jpg" => "JPG".to_string(),
        "tif" | "tiff" => "TIFF".to_string(),
        "heic" | "heif" => "HEIC".to_string(),
        other => other.to_uppercase(),
    }
}

/// Extract a normalized lowercase file stem for cross-format matching (e.g. `IMG_1234.CR2` -> `img_1234`).
pub fn normalized_stem(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_formats() {
        assert_eq!(
            classify_path(Path::new("IMG_0001.JPG")),
            Some(("jpg".to_string(), FormatCategory::Raster))
        );
        assert_eq!(
            classify_path(Path::new("IMG_0001.CR2")),
            Some(("cr2".to_string(), FormatCategory::Raw))
        );
        assert_eq!(
            classify_path(Path::new("edit.PSD")),
            Some(("psd".to_string(), FormatCategory::Project))
        );
        assert_eq!(classify_path(Path::new("movie.mp4")), None);
    }

    #[test]
    fn test_normalized_stem_and_label() {
        assert_eq!(normalized_stem(Path::new("/vol/IMG_1234.CR2")), "img_1234");
        assert_eq!(canonical_format_label("jpeg"), "JPG");
        assert_eq!(canonical_format_label("psd"), "PSD");
        assert_eq!(canonical_format_label("cr2"), "CR2");
    }
}

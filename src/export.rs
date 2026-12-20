//! Export formatters (`JSON`, `CSV`, and newline-delimited `TXT` path lists)
//! for extracting cleanup lists and feeding external visual-comparison tools.

use crate::database::{ExactDuplicateGroup, FormatDuplicateGroup};

/// Escape a field for RFC 4180 CSV output.
pub fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Format exact duplicate groups as CSV.
/// If `extras_only` is true, omits the first (kept) file in each group.
pub fn exact_groups_to_csv(groups: &[ExactDuplicateGroup], extras_only: bool) -> String {
    let mut out = String::from(
        "group_index,hash,file_size,role,extension,date_taken,camera_model,file_path\n",
    );
    for (idx, group) in groups.iter().enumerate() {
        for (i, file) in group.files.iter().enumerate() {
            if extras_only && i == 0 {
                continue;
            }
            let role = if i == 0 { "keep_candidate" } else { "duplicate" };
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{}\n",
                idx + 1,
                group.hash,
                file.size,
                role,
                csv_escape(&file.extension),
                csv_escape(file.date_taken.as_deref().unwrap_or("")),
                csv_escape(file.camera_model.as_deref().unwrap_or("")),
                csv_escape(&file.path),
            ));
        }
    }
    out
}

/// Format exact duplicate groups as a plain newline-separated path list.
pub fn exact_groups_to_txt(groups: &[ExactDuplicateGroup], extras_only: bool) -> String {
    let mut out = String::new();
    for group in groups {
        for (i, file) in group.files.iter().enumerate() {
            if extras_only && i == 0 {
                continue;
            }
            out.push_str(&file.path);
            out.push('\n');
        }
    }
    out
}

/// Format cross-format duplicate groups (`JPG + RAW`, `JPG + PSD`, etc.) as CSV.
/// If `only_format` is provided (e.g. `"JPG"`), only files matching that canonical format are emitted.
pub fn format_groups_to_csv(
    groups: &[FormatDuplicateGroup],
    only_format: Option<&str>,
) -> String {
    let mut out = String::from(
        "group_id,format_pair,match_reason,format,category,file_size,date_taken,camera_model,file_path\n",
    );
    let fmt_filter = only_format
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty());

    for group in groups {
        for file in &group.files {
            if let Some(ref target) = fmt_filter {
                if file.format_label.to_uppercase() != *target
                    && file.extension.to_uppercase() != *target
                {
                    continue;
                }
            }
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{}\n",
                csv_escape(&group.group_id),
                csv_escape(&group.format_pair),
                csv_escape(&group.match_reason),
                csv_escape(&file.format_label),
                csv_escape(file.format_category.as_str()),
                file.size,
                csv_escape(file.date_taken.as_deref().unwrap_or("")),
                csv_escape(file.camera_model.as_deref().unwrap_or("")),
                csv_escape(&file.path),
            ));
        }
    }
    out
}

/// Format cross-format duplicate groups as a plain newline-separated path list.
pub fn format_groups_to_txt(
    groups: &[FormatDuplicateGroup],
    only_format: Option<&str>,
) -> String {
    let mut out = String::new();
    let fmt_filter = only_format
        .map(|s| s.trim().to_uppercase())
        .filter(|s| !s.is_empty());

    for group in groups {
        for file in &group.files {
            if let Some(ref target) = fmt_filter {
                if file.format_label.to_uppercase() != *target
                    && file.extension.to_uppercase() != *target
                {
                    continue;
                }
            }
            out.push_str(&file.path);
            out.push('\n');
        }
    }
    out
}

/// Format an arbitrary user-selected path list as CSV or TXT.
pub fn custom_paths_to_csv(paths: &[String]) -> String {
    let mut out = String::from("file_path\n");
    for p in paths {
        out.push_str(&csv_escape(p));
        out.push('\n');
    }
    out
}

pub fn custom_paths_to_txt(paths: &[String]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str(p);
        out.push('\n');
    }
    out
}

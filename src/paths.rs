//! Path helpers shared by the sorter, duplicate cleanup and the incoming watcher:
//! folder/glob pattern matching, path-component sanitising, "inside a share"
//! guards, byte-for-byte comparison and no-overwrite renames.

use anyhow::Result;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// Case-insensitive glob match over a whole string.
/// `**` matches anything (including `/`), `*` anything except `/`, `?` one non-`/` char.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    // dp[j] == pattern[..i] matches text[..j]
    let mut dp = vec![false; t.len() + 1];
    dp[0] = true;
    let mut i = 0;
    while i < p.len() {
        let mut next = vec![false; t.len() + 1];
        if p[i] == '*' {
            let double = i + 1 < p.len() && p[i + 1] == '*';
            for j in 0..=t.len() {
                if dp[j] {
                    next[j] = true;
                    let mut k = j;
                    while k < t.len() && (double || t[k] != '/') {
                        k += 1;
                        next[k] = true;
                    }
                }
            }
            i += if double { 2 } else { 1 };
        } else {
            for j in 0..t.len() {
                if dp[j] && (p[i] == t[j] || (p[i] == '?' && t[j] != '/')) {
                    next[j + 1] = true;
                }
            }
            i += 1;
        }
        dp = next;
    }
    dp[t.len()]
}

/// Match a user pattern against an absolute file path (case-insensitive).
///
/// * `/volume1/Photos/Sorted` (absolute, no wildcard): the folder and everything below it.
/// * `/volume1/Photos/*/Originals/**` (absolute with wildcards): glob over the full path.
/// * `_AllImagesSorted` or `SilverFast/*film*` (relative): any folder sequence in the path.
/// * `*.dng` (relative, matches a file name): any file with that name.
pub fn path_matches_pattern(pattern: &str, path: &str) -> bool {
    let pat = pattern.trim().trim_end_matches('/');
    if pat.is_empty() {
        return false;
    }
    let has_wild = pat.contains('*') || pat.contains('?');
    if pat.starts_with('/') {
        if !has_wild {
            let pl = pat.to_lowercase();
            let tl = path.to_lowercase();
            return tl == pl || tl.starts_with(&(pl + "/"));
        }
        return glob_match(pat, path) || glob_match(&format!("{}/**", pat), path);
    }
    glob_match(&format!("**/{}/**", pat), path) || glob_match(&format!("**/{}", pat), path)
}

pub fn matches_any(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|p| path_matches_pattern(p, path))
}

/// Make one path component safe: no separators, no reserved characters, no `.`/`..`,
/// at most 120 bytes.
pub fn sanitize_component(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    s = s.trim().trim_matches('.').trim().to_string();
    if s.is_empty() {
        s = "_".to_string();
    }
    if s.len() > 120 {
        let mut cut = 120;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s = s.trim_end().to_string();
    }
    s
}

/// Remove `.` components and resolve `..` lexically (never above the root).
pub fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve symlinks in the longest existing ancestor, then append the rest lexically.
pub fn resolve_for_guard(p: &Path) -> PathBuf {
    let norm = lexical_normalize(p);
    let mut existing = norm.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&existing) {
            let mut out = canon;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return out;
        }
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                existing = parent.to_path_buf();
            }
            _ => return norm,
        }
    }
}

/// True if `p` (after symlink resolution) is `root` or inside it.
pub fn is_within(p: &Path, root: &Path) -> bool {
    resolve_for_guard(p).starts_with(resolve_for_guard(root))
}

pub fn is_within_any(p: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| is_within(p, r))
}

/// Deepest root containing `p`, if any.
pub fn containing_root(p: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    let rp = resolve_for_guard(p);
    roots
        .iter()
        .map(|r| (r, resolve_for_guard(r)))
        .filter(|(_, rr)| rp.starts_with(rr))
        .max_by_key(|(_, rr)| rr.components().count())
        .map(|(r, _)| r.clone())
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Outcome of a byte-for-byte comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareResult {
    Identical { bytes: u64 },
    Differ { offset: u64 },
}

/// Compare two files over 100% of their bytes in 1 MiB blocks (read-only).
pub fn compare_files(a: &Path, b: &Path) -> Result<CompareResult> {
    let ma = std::fs::metadata(a)?;
    let mb = std::fs::metadata(b)?;
    if ma.len() != mb.len() {
        return Ok(CompareResult::Differ { offset: 0 });
    }
    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;
    const BLOCK: usize = 1024 * 1024;
    let mut ba = vec![0u8; BLOCK];
    let mut bb = vec![0u8; BLOCK];
    let mut offset = 0u64;
    loop {
        let na = read_full(&mut fa, &mut ba)?;
        let nb = read_full(&mut fb, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(CompareResult::Differ { offset });
        }
        if na == 0 {
            break;
        }
        offset += na as u64;
    }
    if offset != ma.len() {
        // File changed size while being read.
        return Ok(CompareResult::Differ { offset });
    }
    Ok(CompareResult::Identical { bytes: offset })
}

/// Rename that never replaces an existing destination.
/// Returns `ErrorKind::AlreadyExists` if `dst` exists.
pub fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let s = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let d = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        const RENAME_NOREPLACE: libc::c_uint = 1;
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                s.as_ptr(),
                libc::AT_FDCWD,
                d.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            // Kernel or filesystem without renameat2: fall through to the checked rename.
            Some(libc::ENOSYS) | Some(libc::EINVAL) => {}
            _ => return Err(err),
        }
    }
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(src, dst)
}

/// `dir/stem.ext` -> `dir/stem_N.ext`
pub fn with_suffix(p: &Path, n: u32) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let name = match p.extension() {
        Some(ext) => format!("{}_{}.{}", stem, n, ext.to_string_lossy()),
        None => format!("{}_{}", stem, n),
    };
    p.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_basics() {
        assert!(glob_match("*.jpg", "a.JPG"));
        assert!(!glob_match("*.jpg", "x/a.jpg"));
        assert!(glob_match("**/a.jpg", "x/y/a.jpg"));
        assert!(glob_match("/v/**", "/v/a/b"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "a/c"));
    }

    #[test]
    fn pattern_semantics() {
        let p = "/volume1/Photos/_AllImagesSorted/2020/a.jpg";
        assert!(path_matches_pattern("/volume1/Photos/_AllImagesSorted", p));
        assert!(!path_matches_pattern("/volume1/Photos/_AllImages", p));
        assert!(path_matches_pattern("_AllImagesSorted", p));
        assert!(path_matches_pattern("*.JPG", p));
        assert!(path_matches_pattern("/volume1/*/_AllImagesSorted", p));
        assert!(path_matches_pattern(
            "SilverFast/*film*",
            "/volume1/Photos/SilverFast/newfilm/x.tif"
        ));
        assert!(!path_matches_pattern("SilverFast/*film*", "/volume1/Photos/SilverFast/x.tif"));
    }

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_component("Canon EOS 5D/Mk II"), "Canon EOS 5D_Mk II");
        assert_eq!(sanitize_component(".."), "_");
        assert_eq!(sanitize_component("  a:b  "), "a_b");
    }

    #[test]
    fn suffix() {
        assert_eq!(with_suffix(Path::new("/a/b.jpg"), 2), PathBuf::from("/a/b_2.jpg"));
    }
}

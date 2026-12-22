//! Adversarial tests on real camera files (CC0 samples, see
//! `tests/fixtures/fetch-real-samples.sh`): real JPEGs from phones and cameras and
//! real RAW files (CR2, NEF, ARW, DNG).
//!
//! From each real file we build true duplicates and "false duplicates" that try to
//! fool the pipeline: single bit flips at hash-window and read-block boundaries,
//! EXIF-only edits, re-encodes, truncation, appended bytes, a different shot of the
//! same scene, hardlinks, stale catalog hashes, files changed after verification with
//! their modified time put back, and Unicode or case-only name clashes.
//!
//! The rule checked everywhere: a file is moved to the duplicates folder only if it
//! is byte-for-byte identical to the copy that stays, and no file content is ever
//! lost or overwritten.
//!
//! The samples are committed in `tests/fixtures/real/` (sources in `SOURCES.md`). If
//! they are missing, every test here prints a notice and passes; set
//! `REQUIRE_REAL_FIXTURES=1` to make missing samples a failure.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use synology_photo_catalog::database::Database;
use synology_photo_catalog::engine::{run_scan_blocking, ScanConfig, ScanStatusSnapshot};
use synology_photo_catalog::jobs::JobCtx;
use synology_photo_catalog::journal::{self, CatalogUpdate, Mover};
use synology_photo_catalog::metadata::inspect_file_header;
use synology_photo_catalog::paths::{compare_files, CompareResult};
use synology_photo_catalog::settings::Settings;
use synology_photo_catalog::{dedupe, sorter, thumbs};

const MIB: usize = 1024 * 1024;
const HEAD: usize = 64 * 1024; // scanner's partial-hash head window
const TAIL: usize = 16 * 1024; // scanner's partial-hash tail window

const JPEGS: &[&str] = &[
    "fuji_x100s.jpg",
    "samsung_rot6.jpg",
    "canon_5d3.jpg",
    "iphone7_burst_a.jpg",
    "iphone7_burst_b.jpg",
];
const RAWS: &[&str] = &["canon_20d.CR2", "nikon_d70.NEF", "sony_a100.ARW", "leica_m8.DNG"];

static COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------- helpers

fn fixtures() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/real");
    let all = JPEGS.iter().chain(RAWS).all(|n| dir.join(n).is_file());
    if all {
        return Some(dir);
    }
    if std::env::var("REQUIRE_REAL_FIXTURES").as_deref() == Ok("1") {
        panic!("real samples missing: run tests/fixtures/fetch-real-samples.sh");
    }
    eprintln!("NOTE: real-image tests skipped (run tests/fixtures/fetch-real-samples.sh)");
    None
}

macro_rules! need_fixtures {
    () => {
        match fixtures() {
            Some(d) => d,
            None => return,
        }
    };
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("spc_real_{}_{}_{}", std::process::id(), id, name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        TestDir(fs::canonicalize(&p).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn put(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, data).unwrap();
        p
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read(fx: &Path, name: &str) -> Vec<u8> {
    fs::read(fx.join(name)).unwrap()
}

fn flip(mut b: Vec<u8>, offset: usize) -> Vec<u8> {
    b[offset] ^= 0x01;
    b
}

fn scan(db: &Path, root: &Path) {
    let cfg = ScanConfig {
        db_path: db.to_path_buf(),
        roots: vec![root.to_path_buf()],
        io_threads: 2,
        follow_symlinks: false,
        skip_empty: true,
        batch_size: 500,
        exclude_dirs: vec![],
    };
    let status = Arc::new(Mutex::new(ScanStatusSnapshot::default()));
    run_scan_blocking(&cfg, &status, &Arc::new(AtomicBool::new(false))).unwrap();
}

/// Multiset of file contents under `root` (by hash, names ignored).
fn contents(root: &Path) -> BTreeMap<u128, usize> {
    let mut m = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).into_iter().flatten() {
        if e.file_type().is_file() {
            let h = xxhash_rust::xxh3::xxh3_128(&fs::read(e.path()).unwrap());
            *m.entry(h).or_insert(0) += 1;
        }
    }
    m
}

fn settings(root: &Path) -> Settings {
    let mut s = Settings::defaults_for_roots(&[root.to_path_buf()]);
    s.sort.pause_indexing = false;
    s.dedupe.originals_patterns = vec![root.join("Originals").to_string_lossy().to_string()];
    s
}

/// Rewrite a file's bytes but put back its old size-and-mtime fingerprint.
fn tamper_keep_mtime(p: &Path, data: &[u8]) {
    let old: SystemTime = fs::metadata(p).unwrap().modified().unwrap();
    fs::write(p, data).unwrap();
    fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
}

fn status_of(db: &Database, path: &Path) -> String {
    db.conn()
        .query_row("SELECT status FROM dup_plan WHERE path = ?1", [path.to_string_lossy().as_ref()], |r| r.get(0))
        .unwrap_or_else(|_| "NOT_IN_PLAN".into())
}

/// Find `needle` in `hay` (first occurrence).
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------- 1. byte compare

/// One-bit flips at every interesting offset of every real file are caught, and the
/// reported offset is the start of the 1 MiB block that holds the flip.
#[test]
fn compare_catches_single_bit_flips_at_every_boundary() {
    let fx = need_fixtures!();
    let t = TestDir::new("flip");
    for name in JPEGS.iter().chain(RAWS) {
        let orig = read(&fx, name);
        let len = orig.len();
        let a = t.put(&format!("a/{}", name), &orig);
        let same = t.put(&format!("same/{}", name), &orig);
        assert_eq!(compare_files(&a, &same).unwrap(), CompareResult::Identical { bytes: len as u64 }, "{}", name);

        let mut offsets = vec![0, 1, 2, 3, 200, HEAD - 1, HEAD, HEAD + 1, MIB - 1, MIB, MIB + 1, len / 2];
        offsets.extend([len - TAIL - 1, len - TAIL, len - 2, len - 1]);
        for &off in offsets.iter().filter(|&&o| o < len) {
            let b = t.put(&format!("flip/{}", name), &flip(orig.clone(), off));
            let block = (off / MIB * MIB) as u64;
            assert_eq!(
                compare_files(&a, &b).unwrap(),
                CompareResult::Differ { offset: block },
                "{} bit flip at byte {} not caught",
                name,
                off
            );
        }

        let short = t.put(&format!("short/{}", name), &orig[..len - 1]);
        assert!(matches!(compare_files(&a, &short).unwrap(), CompareResult::Differ { .. }), "{} truncated", name);
        let mut longer = orig.clone();
        longer.push(0);
        let long = t.put(&format!("long/{}", name), &longer);
        assert!(matches!(compare_files(&a, &long).unwrap(), CompareResult::Differ { .. }), "{} appended", name);
    }
}

/// Files whose length is an exact multiple of the 1 MiB read block, and a difference in
/// their very last byte.
#[test]
fn compare_exact_block_multiples() {
    let fx = need_fixtures!();
    let t = TestDir::new("blocks");
    let raw = read(&fx, "sony_a100.ARW"); // ~10 MB
    for blocks in [1usize, 2, 9] {
        let body = raw[..blocks * MIB].to_vec();
        let a = t.put(&format!("{}/a.bin", blocks), &body);
        let b = t.put(&format!("{}/b.bin", blocks), &body);
        assert_eq!(compare_files(&a, &b).unwrap(), CompareResult::Identical { bytes: (blocks * MIB) as u64 });
        let c = t.put(&format!("{}/c.bin", blocks), &flip(body.clone(), blocks * MIB - 1));
        assert_eq!(compare_files(&a, &c).unwrap(), CompareResult::Differ { offset: ((blocks - 1) * MIB) as u64 });
    }
    let e1 = t.put("empty/a", b"");
    let e2 = t.put("empty/b", b"");
    assert_eq!(compare_files(&e1, &e2).unwrap(), CompareResult::Identical { bytes: 0 });
}

// ---------------------------------------------------------------- 2. full pipeline

/// Originals + exact backups + a gallery of false duplicates, through scan, classify,
/// verify, move and undo. Only the 9 true backups may move.
#[test]
fn pipeline_moves_only_true_duplicates_of_real_photos() {
    let fx = need_fixtures!();
    let share = TestDir::new("share");
    let var = TestDir::new("var");
    let r = share.path();
    let db = var.path().join("photos.db");

    for name in JPEGS.iter().chain(RAWS) {
        let b = read(&fx, name);
        share.put(&format!("Originals/{}", name), &b);
        share.put(&format!("Backup/2019/{}", name), &b);
    }

    // False duplicates: same size and/or same picture, different bytes.
    let mut decoys: Vec<PathBuf> = Vec::new();
    for name in JPEGS.iter().chain(RAWS) {
        let b = read(&fx, name);
        let len = b.len();
        for (tag, off) in [("head", 5000usize), ("mid", len / 2), ("tail", len - 1), ("block", MIB)] {
            decoys.push(share.put(&format!("Decoys/{}/{}", tag, name), &flip(b.clone(), off)));
        }
        decoys.push(share.put(&format!("Decoys/truncated/{}", name), &b[..len - 1]));
        let mut longer = b.clone();
        longer.push(0);
        decoys.push(share.put(&format!("Decoys/appended/{}", name), &longer));
    }
    // Same pixels, EXIF camera model edited in place (same length, so same size).
    let c5 = read(&fx, "canon_5d3.jpg");
    let at = find(&c5, b"Canon EOS 5D Mark III").expect("EXIF model string in canon_5d3.jpg");
    let mut exif_edit = c5.clone();
    exif_edit[at + 20] = b'V'; // "Mark III" -> "Mark IIV"
    decoys.push(share.put("Decoys/exif_edit/canon_5d3.jpg", &exif_edit));
    // Same picture, re-encoded (what a photo app export does).
    let img = image::load_from_memory(&read(&fx, "fuji_x100s.jpg")).unwrap();
    let mut reenc = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut reenc), image::ImageFormat::Jpeg).unwrap();
    decoys.push(share.put("Decoys/reencoded/fuji_x100s.jpg", &reenc));
    // (iphone7_burst_a / _b, two shots of the same scene 88 s apart, are both in
    // Originals: they must stay two separate photos, never one group.)

    scan(&db, r);
    let s = settings(r);
    let ctx = JobCtx::detached();
    let c = dedupe::classify(&db, &s, &ctx).unwrap();
    assert_eq!(c["buckets"]["keep"], 9, "{}", c);
    assert_eq!(c["buckets"]["remove"], 9, "{}", c);

    let handle = Database::open(&db).unwrap();
    for d in &decoys {
        assert_eq!(status_of(&handle, d), "NOT_IN_PLAN", "false duplicate grouped: {}", d.display());
    }

    let v = dedupe::verify(&db, 2, &["remove", "choose"], &ctx).unwrap();
    assert_eq!(v["checked"]["VERIFIED_100_IDENTICAL"], 9, "{}", v);
    let before = contents(r);
    let q = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q["moved"], 9, "{}", q);
    assert_eq!(contents(r), before, "content lost or created during the move");

    for name in JPEGS.iter().chain(RAWS) {
        let moved = r.join("_Duplicates/Backup/2019").join(name);
        assert_eq!(compare_files(&moved, &r.join("Originals").join(name)).unwrap(), CompareResult::Identical {
            bytes: fs::metadata(&moved).unwrap().len()
        });
        assert!(r.join("Originals").join(name).exists());
    }
    for d in &decoys {
        assert!(d.exists(), "decoy moved: {}", d.display());
    }

    let mut dbm = Database::open(&db).unwrap();
    journal::undo_run(&mut dbm, q["run_id"].as_i64().unwrap(), &[r.to_path_buf()], &ctx).unwrap();
    for name in JPEGS.iter().chain(RAWS) {
        assert!(r.join("Backup/2019").join(name).exists(), "undo did not restore {}", name);
    }
    assert_eq!(contents(r), before);
}

// ---------------------------------------------------------------- 3. lying catalog

/// The catalog says two files are identical (cached hash), but one was changed with its
/// size and modified time put back, so the incremental scan trusts the old hash.
/// Verification must read the bytes and refuse.
#[test]
fn stale_catalog_hash_is_caught_by_verification() {
    let fx = need_fixtures!();
    let share = TestDir::new("stale");
    let var = TestDir::new("stalevar");
    let r = share.path();
    let db = var.path().join("photos.db");
    for name in ["canon_5d3.jpg", "nikon_d70.NEF"] {
        let b = read(&fx, name);
        share.put(&format!("Originals/{}", name), &b);
        share.put(&format!("Copy/{}", name), &b);
    }
    scan(&db, r);
    for name in ["canon_5d3.jpg", "nikon_d70.NEF"] {
        let b = read(&fx, name);
        let len = b.len();
        tamper_keep_mtime(&r.join("Copy").join(name), &flip(b, len / 2));
    }
    scan(&db, r); // cached: hashes not recomputed

    let s = settings(r);
    let ctx = JobCtx::detached();
    let c = dedupe::classify(&db, &s, &ctx).unwrap();
    assert_eq!(c["buckets"]["remove"], 2, "catalog still believes they match: {}", c);
    let v = dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    assert_eq!(v["checked"]["BYTES_DIFFER"], 2, "{}", v);
    assert!(dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).is_err(), "nothing verified, nothing to move");
    assert!(r.join("Copy/canon_5d3.jpg").exists() && r.join("Copy/nikon_d70.NEF").exists());
}

/// Verified, then changed before the move with size and mtime put back. The move step
/// must notice and leave the file where it is.
#[test]
fn change_after_verify_with_mtime_restored_is_not_moved() {
    let fx = need_fixtures!();
    let share = TestDir::new("toctou");
    let var = TestDir::new("toctouvar");
    let r = share.path();
    let db = var.path().join("photos.db");
    let b = read(&fx, "leica_m8.DNG");
    share.put("Originals/leica_m8.DNG", &b);
    let dup = share.put("Copy/leica_m8.DNG", &b);
    scan(&db, r);
    let s = settings(r);
    let ctx = JobCtx::detached();
    dedupe::classify(&db, &s, &ctx).unwrap();
    let v = dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    assert_eq!(v["checked"]["VERIFIED_100_IDENTICAL"], 1, "{}", v);

    let len = b.len();
    tamper_keep_mtime(&dup, &flip(b.clone(), len / 2));
    let q = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q["moved"], 0, "changed file was moved: {}", q);
    assert!(dup.exists());
    assert_eq!(status_of(&Database::open(&db).unwrap(), &dup), "CHANGED_SINCE_VERIFY");
}

/// Same, but it is the keeper that changes after verification.
#[test]
fn keeper_changed_after_verify_blocks_the_move() {
    let fx = need_fixtures!();
    let share = TestDir::new("keepchg");
    let var = TestDir::new("keepchgvar");
    let r = share.path();
    let db = var.path().join("photos.db");
    let b = read(&fx, "canon_20d.CR2");
    let keep = share.put("Originals/canon_20d.CR2", &b);
    let dup = share.put("Copy/canon_20d.CR2", &b);
    scan(&db, r);
    let s = settings(r);
    let ctx = JobCtx::detached();
    dedupe::classify(&db, &s, &ctx).unwrap();
    dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    tamper_keep_mtime(&keep, &flip(b.clone(), 100));
    let q = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q["moved"], 0, "{}", q);
    assert!(dup.exists() && keep.exists());
}

/// The keeper disappears after verification: the duplicate must stay (it may now be
/// the only copy).
#[test]
fn keeper_deleted_after_verify_blocks_the_move() {
    let fx = need_fixtures!();
    let share = TestDir::new("keepdel");
    let var = TestDir::new("keepdelvar");
    let r = share.path();
    let db = var.path().join("photos.db");
    let b = read(&fx, "samsung_rot6.jpg");
    let keep = share.put("Originals/samsung_rot6.jpg", &b);
    let dup = share.put("Copy/samsung_rot6.jpg", &b);
    scan(&db, r);
    let s = settings(r);
    let ctx = JobCtx::detached();
    dedupe::classify(&db, &s, &ctx).unwrap();
    dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    fs::remove_file(&keep).unwrap();
    let q = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q["moved"], 0, "{}", q);
    assert!(dup.exists(), "last remaining copy was moved away");
}

/// A hardlink to the original is not a second copy: moving it frees nothing.
#[cfg(unix)]
#[test]
fn hardlinked_real_photo_is_never_moved() {
    let fx = need_fixtures!();
    let share = TestDir::new("hl");
    let var = TestDir::new("hlvar");
    let r = share.path();
    let db = var.path().join("photos.db");
    let keep = share.put("Originals/sony_a100.ARW", &read(&fx, "sony_a100.ARW"));
    fs::create_dir_all(r.join("Links")).unwrap();
    let link = r.join("Links/sony_a100.ARW");
    fs::hard_link(&keep, &link).unwrap();
    scan(&db, r);
    let s = settings(r);
    let ctx = JobCtx::detached();
    dedupe::classify(&db, &s, &ctx).unwrap();
    let v = dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    assert_eq!(v["checked"]["SAME_INODE_HARDLINK"], 1, "{}", v);
    assert!(dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).is_err());
    assert!(link.exists());
}

// ---------------------------------------------------------------- 4. names

/// Moving into a folder that already holds a file whose name differs only by case or
/// by Unicode normalisation (NFC vs NFD, as macOS and Synology SMB differ) must never
/// overwrite it, on case-insensitive and case-sensitive filesystems alike.
#[test]
fn case_and_unicode_name_clashes_never_overwrite() {
    let fx = need_fixtures!();
    let share = TestDir::new("names");
    let var = TestDir::new("namesvar");
    let r = share.path();
    let db = Database::open(&var.path().join("p.db")).unwrap();
    let a = read(&fx, "fuji_x100s.jpg");
    let b = read(&fx, "canon_5d3.jpg");
    let c = read(&fx, "samsung_rot6.jpg");
    let d = read(&fx, "iphone7_burst_a.jpg");

    share.put("dest/IMG_0001.JPG", &a);
    let src_case = share.put("in/img_0001.jpg", &b);
    share.put("dest/Caf\u{e9}.jpg", &c); // NFC é
    let src_nfd = share.put("in2/Cafe\u{301}.jpg", &d); // NFD e + combining acute

    let run = journal::create_run(&db, "test").unwrap();
    let m = Mover { db: &db, run_id: run, roots: &[r.to_path_buf()] };
    let before = contents(r);
    m.move_file(&src_case, &r.join("dest/img_0001.jpg"), "test", CatalogUpdate::Relocate).unwrap();
    m.move_file(&src_nfd, &r.join("dest/Cafe\u{301}.jpg"), "test", CatalogUpdate::Relocate).unwrap();
    assert_eq!(contents(r), before, "a file was overwritten");
}

// ---------------------------------------------------------------- 5. crash recovery

/// Simulated crash in the middle of a cross-volume copy (pending journal row, partial
/// temp file present, source still there) and after a finished rename (pending row,
/// source gone, destination present).
#[test]
fn crash_recovery_settles_pending_moves_without_losing_photos() {
    let fx = need_fixtures!();
    let share = TestDir::new("crash");
    let var = TestDir::new("crashvar");
    let r = share.path();
    let db = Database::open(&var.path().join("p.db")).unwrap();
    let raw = read(&fx, "nikon_d70.NEF");
    let jpg = read(&fx, "canon_5d3.jpg");

    // Case 1: interrupted copy.
    let src1 = share.put("A/nikon_d70.NEF", &raw);
    let dst1 = r.join("B/nikon_d70.NEF");
    let part = share.put("B/.nikon_d70.NEF.pcpart", &raw[..raw.len() / 3]);
    // Case 2: rename finished, journal not yet updated.
    let src2 = r.join("A/canon_5d3.jpg");
    let dst2 = share.put("B/canon_5d3.jpg", &jpg);

    let run = journal::create_run(&db, "sort").unwrap();
    for (src, dst, size) in [(&src1, &dst1, raw.len()), (&src2, &dst2, jpg.len())] {
        db.conn()
            .execute(
                "INSERT INTO moves (run_id, src, dst, size, reason, state, created_at) VALUES (?1, ?2, ?3, ?4, 'sort', 'pending', 0)",
                rusqlite::params![run, src.to_string_lossy().as_ref(), dst.to_string_lossy().as_ref(), size as i64],
            )
            .unwrap();
    }
    assert_eq!(journal::recover_pending(&db, &[r.to_path_buf()]).unwrap(), 2);
    assert_eq!(fs::read(&src1).unwrap(), raw, "source of interrupted copy must be intact");
    assert!(!part.exists(), "partial copy left behind");
    assert!(!dst1.exists());
    assert_eq!(fs::read(&dst2).unwrap(), jpg);
    let states: Vec<String> = db
        .conn()
        .prepare("SELECT state FROM moves ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(|x| x.unwrap())
        .collect();
    assert_eq!(states, ["failed", "done"]);
}

// ---------------------------------------------------------------- 6. metadata, thumbnails, sorting

/// Real EXIF is read from every sample, and every JPEG and RAW gets a thumbnail.
/// Rotated (orientation 6) photos come out portrait.
#[test]
fn real_exif_and_thumbnails() {
    let fx = need_fixtures!();
    let mut problems = Vec::new();
    for name in JPEGS.iter().chain(RAWS) {
        let p = fx.join(name);
        let len = fs::metadata(&p).unwrap().len();
        let h = inspect_file_header(&p, len).unwrap();
        if h.metadata.camera_model.is_none() {
            problems.push(format!("{}: no camera model read", name));
        }
        if h.metadata.date_taken.is_none() {
            problems.push(format!("{}: no capture date read", name));
        }
        let cat = if RAWS.contains(name) { "raw" } else { "image" };
        match thumbs::render(&p, cat, h.metadata.orientation, 256) {
            Err(e) => problems.push(format!("{}: no thumbnail: {:#}", name, e)),
            Ok(jpg) => {
                let t = image::load_from_memory(&jpg).unwrap();
                if !(t.width().max(t.height()) <= 256 && t.width().min(t.height()) > 16) {
                    problems.push(format!("{}: thumbnail {}x{}", name, t.width(), t.height()));
                }
                if h.metadata.orientation == Some(6) && t.height() <= t.width() {
                    problems.push(format!("{}: orientation 6 not applied", name));
                }
            }
        }
    }
    assert!(problems.is_empty(), "{:#?}", problems);
}

/// Damaged files must fail cleanly (error or placeholder), never panic or hang.
#[test]
fn damaged_files_fail_cleanly() {
    let fx = need_fixtures!();
    let t = TestDir::new("damaged");
    let jpg = read(&fx, "canon_5d3.jpg");
    let raw = read(&fx, "canon_20d.CR2");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("trunc_header.jpg", jpg[..600].to_vec()),
        ("trunc_half.jpg", jpg[..jpg.len() / 2].to_vec()),
        ("zeroed_middle.jpg", {
            let mut b = jpg.clone();
            let n = b.len();
            b[n / 4..n / 2].fill(0);
            b
        }),
        ("raw_trunc.CR2", raw[..40_000].to_vec()),
        ("garbage.jpg", raw[1000..200_000].to_vec()),
        ("empty.jpg", Vec::new()),
    ];
    for (name, data) in cases {
        let p = t.put(name, &data);
        let _ = inspect_file_header(&p, data.len() as u64);
        let cat = if name.ends_with(".CR2") { "raw" } else { "image" };
        let r = std::panic::catch_unwind(|| thumbs::render(&p, cat, None, 256));
        assert!(r.is_ok(), "{} panicked", name);
    }
}

/// Initial sort of real photos: each file lands under the year of its EXIF capture date.
#[test]
fn sort_plan_uses_real_exif_dates() {
    let fx = need_fixtures!();
    let share = TestDir::new("sortreal");
    let var = TestDir::new("sortrealvar");
    let r = share.path();
    let db = var.path().join("photos.db");
    for name in JPEGS.iter().chain(RAWS) {
        share.put(&format!("Inbox/{}", name), &read(&fx, name));
    }
    scan(&db, r);
    let s = settings(r);
    sorter::build_plan(&db, &s, &JobCtx::detached()).unwrap();
    let h = Database::open(&db).unwrap();
    for name in JPEGS.iter().chain(RAWS) {
        let p = r.join("Inbox").join(name);
        let year = inspect_file_header(&p, fs::metadata(&p).unwrap().len()).unwrap().metadata.date_taken.unwrap()[..4]
            .to_string();
        let (dest, src): (String, String) = h
            .conn()
            .query_row(
                "SELECT dest, date_source FROM sort_plan WHERE path = ?1",
                [p.to_string_lossy().as_ref()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(src, "exif", "{}", name);
        assert!(dest.contains(&format!("/{}/", year)), "{} -> {} (EXIF year {})", name, dest, year);
    }
}

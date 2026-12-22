//! End-to-end tests for the sorter, duplicate cleanup, journal/undo, incoming
//! watcher and HTTP access key. Every test checks that no photo content is ever
//! lost: the multiset of file contents under the share is identical before a
//! run, after it, and after undo.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use synology_photo_catalog::database::Database;
use synology_photo_catalog::engine::{run_scan_blocking, ScanConfig, ScanManager, ScanStatusSnapshot};
use synology_photo_catalog::jobs::JobCtx;
use synology_photo_catalog::journal::{self, CatalogUpdate, Mover};
use synology_photo_catalog::server::{handle_request, AppState};
use synology_photo_catalog::settings::Settings;
use synology_photo_catalog::{dedupe, sorter, watcher};
use tiny_http::Server;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("spc_org_{}_{}_{}", std::process::id(), id, name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        // Canonical path, like the scanner stores (macOS: /var -> /private/var).
        TestDir(fs::canonicalize(&p).unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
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

fn scan(db: &Path, roots: Vec<PathBuf>, exclude: Vec<PathBuf>) {
    let cfg = ScanConfig {
        db_path: db.to_path_buf(),
        roots,
        io_threads: 2,
        follow_symlinks: false,
        skip_empty: true,
        batch_size: 500,
        exclude_dirs: exclude,
    };
    let status = Arc::new(Mutex::new(ScanStatusSnapshot::default()));
    run_scan_blocking(&cfg, &status, &Arc::new(AtomicBool::new(false))).unwrap();
}

/// Content -> number of files with that content (ignores names and folders).
fn contents(root: &Path) -> BTreeMap<Vec<u8>, usize> {
    let mut m = BTreeMap::new();
    for e in walkdir::WalkDir::new(root).into_iter().flatten() {
        if e.file_type().is_file() {
            *m.entry(fs::read(e.path()).unwrap()).or_insert(0) += 1;
        }
    }
    m
}

fn settings_for(root: &Path) -> Settings {
    let mut s = Settings::defaults_for_roots(&[root.to_path_buf()]);
    s.sort.pause_indexing = false;
    s
}

#[test]
fn initial_sort_plan_execute_and_undo() {
    let share = TestDir::new("share");
    let var = TestDir::new("var");
    let db = var.path().join("photos.db");
    let r = share.path();
    share.write("Cam/IMG_20190714_183205.jpg", b"CCCC");
    share.write("Copy/IMG_20190714_183205.jpg", b"AAAA");
    share.write("Phone/IMG_20190714_183205.jpg", b"AAAA");
    share.write("Cam/2018-02-03 10.11.12.png", b"PNG1");
    share.write("Cam/2018-02-03 10.11.12.xmp", b"<xmp/>");
    share.write("Sorted/2020/2020-01/existing.jpg", b"EXISTING");
    share.write("Keep/IMG_20170101_000000.jpg", b"KEEPME");
    scan(&db, vec![r.to_path_buf()], vec![]);
    let before = contents(r);

    let mut s = settings_for(r);
    s.sort.exclude_patterns = vec!["Keep".into()];
    let ctx = JobCtx::detached();
    let plan = sorter::build_plan(&db, &s, &ctx).unwrap();
    assert_eq!(plan["planned"]["move"], 3, "{}", plan);
    assert_eq!(plan["planned"]["duplicate"], 1, "{}", plan);
    assert_eq!(plan["planned"]["already_sorted"], 1, "{}", plan);
    assert_eq!(plan["planned"]["excluded"], 1, "{}", plan);
    // Planning never touches files.
    assert_eq!(contents(r), before);
    assert!(r.join("Cam/IMG_20190714_183205.jpg").exists());

    let res = sorter::execute_plan(&db, &s, &[r.to_path_buf()], var.path(), &ctx).unwrap();
    assert_eq!(res["moved"], 3, "{}", res);
    assert_eq!(res["duplicates"], 1, "{}", res);
    let d = r.join("Sorted/2019/2019-07");
    assert_eq!(fs::read(d.join("IMG_20190714_183205.jpg")).unwrap(), b"CCCC");
    assert_eq!(fs::read(d.join("IMG_20190714_183205_1.jpg")).unwrap(), b"AAAA");
    assert_eq!(fs::read(r.join("_Duplicates/Phone/IMG_20190714_183205.jpg")).unwrap(), b"AAAA");
    assert!(r.join("Sorted/2018/2018-02/2018-02-03 10.11.12.png").exists());
    assert!(r.join("Sorted/2018/2018-02/2018-02-03 10.11.12.xmp").exists(), "sidecar follows its photo");
    assert!(r.join("Sorted/2020/2020-01/existing.jpg").exists());
    assert!(r.join("Keep/IMG_20170101_000000.jpg").exists(), "excluded file untouched");
    assert_eq!(contents(r), before, "no content lost or duplicated by the sort");

    // Catalog follows the moves.
    let dbh = Database::open(&db).unwrap();
    assert!(dbh.get_photo_by_path(&d.join("IMG_20190714_183205.jpg").to_string_lossy()).unwrap().is_some());

    // Undo puts everything back.
    let run_id = res["run_id"].as_i64().unwrap();
    let mut dbm = Database::open(&db).unwrap();
    let u = journal::undo_run(&mut dbm, run_id, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(u["failed"], 0, "{}", u);
    for p in ["Cam/IMG_20190714_183205.jpg", "Copy/IMG_20190714_183205.jpg", "Phone/IMG_20190714_183205.jpg", "Cam/2018-02-03 10.11.12.png", "Cam/2018-02-03 10.11.12.xmp"] {
        assert!(r.join(p).exists(), "{} restored", p);
    }
    assert_eq!(contents(r), before, "undo restores every file");
}

#[test]
fn duplicate_cleanup_classify_verify_move_and_undo() {
    let share = TestDir::new("dupshare");
    let var = TestDir::new("dupvar");
    let db = var.path().join("photos.db");
    let r = share.path();
    share.write("Sorted/a.jpg", b"XXXXXXXX");
    share.write("Other/a.jpg", b"XXXXXXXX");
    share.write("Other/b.jpg", b"XXXXXXXX");
    share.write("SilverFast/film1/x.jpg", b"XXXXXXXX");
    share.write("Loose/c.jpg", b"YYYYYYYY");
    share.write("Loose2/c.jpg", b"YYYYYYYY");
    scan(&db, vec![r.to_path_buf()], vec![]);

    let mut s = settings_for(r);
    s.dedupe.originals_patterns = vec![r.join("Sorted").to_string_lossy().to_string()];
    s.dedupe.protected_patterns = vec!["SilverFast/*film*".into()];
    let ctx = JobCtx::detached();
    let c = dedupe::classify(&db, &s, &ctx).unwrap();
    assert_eq!(c["buckets"]["keep"], 1, "{}", c);
    assert_eq!(c["buckets"]["remove"], 2, "{}", c);
    assert_eq!(c["buckets"]["protected"], 1, "{}", c);
    assert_eq!(c["buckets"]["choose"], 2, "{}", c);

    // The file changes after the scan (same size, different bytes): must NOT be moved.
    fs::write(r.join("Other/b.jpg"), b"XXXXZXXX").unwrap();
    let v = dedupe::verify(&db, 2, &["remove", "choose", "protected"], &ctx).unwrap();
    assert_eq!(v["checked"]["BYTES_DIFFER"], 1, "{}", v);
    let before = contents(r);

    let q = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q["moved"], 1, "{}", q);
    assert!(r.join("_Duplicates/Other/a.jpg").exists());
    assert!(r.join("Other/b.jpg").exists(), "byte-different file stays");
    assert!(r.join("SilverFast/film1/x.jpg").exists(), "protected file stays");
    assert!(r.join("Sorted/a.jpg").exists(), "keeper stays");
    assert!(r.join("Loose/c.jpg").exists() && r.join("Loose2/c.jpg").exists(), "'choose' groups wait for a decision");
    assert_eq!(contents(r), before);

    // Manual decision for the "choose" group, then verify + move.
    let dbh = Database::open(&db).unwrap();
    let gid: String = dbh
        .conn()
        .query_row("SELECT group_hash FROM dup_plan WHERE path LIKE '%Loose2/c.jpg'", [], |row| row.get(0))
        .unwrap();
    dedupe::set_keep(&dbh, &s, &gid, &r.join("Loose2/c.jpg").to_string_lossy()).unwrap();
    dedupe::verify(&db, 2, &["remove"], &ctx).unwrap();
    let q2 = dedupe::quarantine(&db, &s, &[r.to_path_buf()], &ctx).unwrap();
    assert_eq!(q2["moved"], 1, "{}", q2);
    assert!(r.join("_Duplicates/Loose/c.jpg").exists());
    assert!(r.join("Loose2/c.jpg").exists());

    // CSV export carries every row with its bucket.
    let csv = dedupe::export_csv(&dbh).unwrap();
    assert!(csv.lines().next().unwrap().contains("bucket,status"));
    assert_eq!(csv.lines().count(), 1 + 6);

    // Undo the first move.
    let mut dbm = Database::open(&db).unwrap();
    journal::undo_run(&mut dbm, q["run_id"].as_i64().unwrap(), &[r.to_path_buf()], &ctx).unwrap();
    assert!(r.join("Other/a.jpg").exists());
    assert!(!r.join("_Duplicates/Other/a.jpg").exists());
    // The restored file is back in the catalog.
    assert!(dbm.get_photo_by_path(&r.join("Other/a.jpg").to_string_lossy()).unwrap().is_some());
}

#[test]
fn mover_never_overwrites_and_stays_inside_shares() {
    let share = TestDir::new("guard");
    let outside = TestDir::new("outside");
    let var = TestDir::new("guardvar");
    let db = Database::open(&var.path().join("p.db")).unwrap();
    let r = share.path();
    let a = share.write("a.jpg", b"NEW");
    share.write("dest/a.jpg", b"OLD");
    let run = journal::create_run(&db, "test").unwrap();
    let m = Mover { db: &db, run_id: run, roots: &[r.to_path_buf()] };

    let fin = m.move_file(&a, &r.join("dest/a.jpg"), "test", CatalogUpdate::Relocate).unwrap();
    assert_eq!(fin, r.join("dest/a_1.jpg"));
    assert_eq!(fs::read(r.join("dest/a.jpg")).unwrap(), b"OLD", "existing file never overwritten");
    assert_eq!(fs::read(&fin).unwrap(), b"NEW");

    let b = share.write("b.jpg", b"B");
    assert!(m.move_file(&b, &outside.path().join("b.jpg"), "test", CatalogUpdate::Relocate).is_err());
    assert!(m.move_file(&b, &r.join("../escape.jpg"), "test", CatalogUpdate::Relocate).is_err());
    let o = outside.write("o.jpg", b"O");
    assert!(m.move_file(&o, &r.join("o.jpg"), "test", CatalogUpdate::Relocate).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&b, r.join("link.jpg")).unwrap();
        assert!(m.move_file(&r.join("link.jpg"), &r.join("l2.jpg"), "test", CatalogUpdate::Relocate).is_err());
    }
    assert!(b.exists() && o.exists());
}

#[test]
fn incoming_folder_sorts_new_and_parks_duplicates() {
    let share = TestDir::new("inshare");
    let var = TestDir::new("invar");
    let db = var.path().join("photos.db");
    let r = share.path();
    share.write("Sorted/2015/old.jpg", b"LIBRARY-PHOTO");
    let s = {
        let mut s = settings_for(r);
        s.incoming.enabled = true;
        s
    };
    scan(&db, vec![r.to_path_buf()], s.scan_exclusions());
    let n = share.write("_Incoming/card/IMG_20200101_101010.jpg", b"BRAND-NEW");
    let d = share.write("_Incoming/dup.jpg", b"LIBRARY-PHOTO");
    let t = share.write("_Incoming/notes.txt", b"text");
    let status = Mutex::new(watcher::WatcherStatus::default());
    watcher::process_batch(&db, &s, &[r.to_path_buf()], &[n.clone(), d.clone()], &status).unwrap();
    assert_eq!(fs::read(r.join("Sorted/2020/2020-01/IMG_20200101_101010.jpg")).unwrap(), b"BRAND-NEW");
    assert_eq!(fs::read(r.join("_Duplicates/_Incoming/dup.jpg")).unwrap(), b"LIBRARY-PHOTO");
    assert!(!n.exists() && !d.exists());
    assert!(t.exists(), "non-photo files are left alone");
    let st = status.lock().unwrap();
    assert_eq!((st.sorted_total, st.duplicates_total), (1, 1));
}

#[test]
fn http_requires_access_key_and_serves_thumbnails() {
    let share = TestDir::new("httpshare");
    let var = TestDir::new("httpvar");
    let db = var.path().join("photos.db");
    // A real JPEG so the thumbnail path decodes it.
    let img = image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8 * 4, y as u8 * 5, 90]));
    let jpg = share.path().join("pic.jpg");
    img.save(&jpg).unwrap();
    scan(&db, vec![share.path().to_path_buf()], vec![]);

    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let state = Arc::new(
        AppState::new(db.clone(), ScanManager::new(db, vec![share.path().to_path_buf()], 2, false, true))
            .with_access_key(Some("secret-key-1".into())),
    );
    let st = Arc::clone(&state);
    let h = std::thread::spawn(move || {
        for _ in 0..6 {
            if let Ok(req) = server.recv() {
                handle_request(req, &st);
            }
        }
    });
    let get = |path: &str, key: Option<&str>| -> Vec<u8> {
        let mut s = TcpStream::connect(addr).unwrap();
        let hdr = key.map(|k| format!("X-Access-Key: {}\r\n", k)).unwrap_or_default();
        write!(s, "GET {} HTTP/1.1\r\nHost: x\r\n{}Connection: close\r\n\r\n", path, hdr).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        out
    };
    let text = |b: Vec<u8>| String::from_utf8_lossy(&b).to_string();
    assert!(text(get("/api/health", None)).contains("\"auth_required\":true"));
    assert!(text(get("/api/stats", None)).contains("401"));
    assert!(text(get("/api/stats", Some("wrong-key"))).contains("401"));
    assert!(text(get("/api/stats", Some("secret-key-1"))).contains("200 OK"));
    let enc = jpg.to_string_lossy().replace('/', "%2F");
    let thumb = get(&format!("/api/thumb?size=128&path={}&key=secret-key-1", enc), None);
    let t = text(thumb.clone());
    assert!(t.contains("200 OK") && t.contains("image/jpeg"), "{}", &t[..t.len().min(300)]);
    let outside = get("/api/thumb?path=%2Fetc%2Fpasswd&key=secret-key-1", None);
    assert!(text(outside).contains("404"), "only catalogued photos can be read");
    h.join().unwrap();
}

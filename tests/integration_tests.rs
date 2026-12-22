use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use synology_photo_catalog::database::{CatalogFilter, Database, ExactDupFilter, FormatDupFilter};
use synology_photo_catalog::engine::{
    run_scan_blocking, ScanConfig, ScanManager, ScanStatusSnapshot,
};
use synology_photo_catalog::export::{
    exact_groups_to_txt, format_groups_to_csv, format_groups_to_txt,
};
use synology_photo_catalog::server::{handle_request, AppState};
use tiny_http::Server;

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spc_int_test_{}_{}_{}",
            std::process::id(),
            id,
            prefix
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&full, data).expect("write test file");
        full
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_sync_scan(db_path: &Path, roots: Vec<PathBuf>) -> ScanStatusSnapshot {
    let config = ScanConfig {
        db_path: db_path.to_path_buf(),
        roots,
        io_threads: 2,
        follow_symlinks: false,
        skip_empty: true,
        batch_size: 500,
        exclude_dirs: Vec::new(),
    };
    let status = Arc::new(Mutex::new(ScanStatusSnapshot::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    run_scan_blocking(&config, &status, &cancel).expect("scan succeeds")
}

#[test]
fn test_synology_system_dirs_are_ignored() {
    let dir = TestDir::new("syno_ignore");
    dir.write("album/photo.jpg", b"real-photo-bytes");
    dir.write("album/@eaDir/photo.jpg/SYNOPHOTO_THUMB_M.jpg", b"real-photo-bytes");
    dir.write("#recycle/photo.jpg", b"real-photo-bytes");
    dir.write("#snapshot/GMT+00/photo.jpg", b"real-photo-bytes");

    let db_path = dir.path().join("catalog.db");
    let snap = run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);

    assert_eq!(snap.files_discovered, 1);
    let db = Database::open(&db_path).unwrap();
    let stats = db.get_stats().unwrap();
    assert_eq!(stats.total_files, 1);
    assert_eq!(stats.exact_duplicate_groups, 0);
}

#[test]
fn test_exact_duplicates_large_and_small_and_incremental_pruning() {
    let dir = TestDir::new("exact_and_prune");
    // Small exact duplicate pair (<= 64 KB)
    dir.write("a/small1.jpg", b"small-identical-payload");
    let small2 = dir.write("b/small2.jpg", b"small-identical-payload");

    // Large exact duplicate pair (> 64 KB, tests two-stage partial + full hash)
    let large_data = vec![0x5Au8; 96 * 1024];
    dir.write("a/large1.cr2", &large_data);
    dir.write("b/large2.cr2", &large_data);

    // Same size as large_data, different middle byte -> must NOT be exact duplicate
    let mut large_diff = large_data.clone();
    large_diff[48 * 1024] = 0xFF;
    dir.write("c/large_diff.cr2", &large_diff);

    let db_path = dir.path().join("catalog.db");

    // 1st scan
    let snap1 = run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);
    assert_eq!(snap1.files_discovered, 5);
    assert_eq!(snap1.files_indexed, 5);
    assert_eq!(snap1.files_cached, 0);
    // All 3 large files collide on partial hash, so all 3 are full-hashed
    assert_eq!(snap1.files_full_hashed, 3);

    let db = Database::open(&db_path).unwrap();
    let exact = db.query_exact_duplicates(&ExactDupFilter::default()).unwrap();
    assert_eq!(exact.total_groups, 2);
    assert_eq!(exact.total_duplicate_files, 4);

    // Export extras-only txt should have exactly 2 paths (1 extra per group)
    let txt = exact_groups_to_txt(&exact.groups, true);
    assert_eq!(txt.lines().count(), 2);

    // 2nd scan without changes -> 100% cache hit
    let snap2 = run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);
    assert_eq!(snap2.files_cached, 5);
    assert_eq!(snap2.files_indexed, 0);
    assert_eq!(snap2.files_full_hashed, 0);

    // Delete small2 and re-scan -> watermark prunes it immediately
    fs::remove_file(&small2).unwrap();
    let snap3 = run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);
    assert_eq!(snap3.stale_pruned, 1);

    let exact_after = db.query_exact_duplicates(&ExactDupFilter::default()).unwrap();
    assert_eq!(exact_after.total_groups, 1);
}

#[test]
fn test_format_duplicates_jpg_raw_and_jpg_psd() {
    let dir = TestDir::new("format_dups");

    // Pair 1: JPG + CR2 (RAW) in same folder
    dir.write("shoot1/IMG_1001.JPG", b"jpg-render-1001");
    dir.write("shoot1/IMG_1001.CR2", b"raw-sensor-data-1001-much-larger");

    // Pair 2: JPG + PSD (Photoshop project) in same folder
    dir.write("edits/portrait.jpg", b"exported-portrait-jpg");
    dir.write("edits/portrait.psd", b"photoshop-layered-document-bytes");

    // Same format in same folder (two different JPGs with different stems) -> NOT a format dup
    dir.write("edits/other.jpg", b"standalone-jpg");

    let db_path = dir.path().join("catalog.db");
    run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);

    let db = Database::open(&db_path).unwrap();

    // Exact duplicates must be 0 (all files have different bytes)
    let exact = db.query_exact_duplicates(&ExactDupFilter::default()).unwrap();
    assert_eq!(exact.total_groups, 0);

    // Format duplicates must find BOTH groups (CR2+JPG and JPG+PSD)
    let all_fmt = db
        .query_format_duplicates(&FormatDupFilter::default())
        .unwrap();
    assert_eq!(all_fmt.total_groups, 2);
    assert_eq!(all_fmt.total_files, 4);

    // Filter specifically for JPG+PSD
    let psd_only = db
        .query_format_duplicates(&FormatDupFilter {
            format_filter: Some("JPG+PSD".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(psd_only.total_groups, 1);
    assert_eq!(psd_only.groups[0].format_pair, "JPG + PSD");
    assert_eq!(psd_only.groups[0].match_reason, "same_folder_stem");

    // Filter specifically for JPG+RAW
    let raw_only = db
        .query_format_duplicates(&FormatDupFilter {
            format_filter: Some("JPG+RAW".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(raw_only.total_groups, 1);
    assert_eq!(raw_only.groups[0].format_pair, "CR2 + JPG");

    // Exporting only JPGs from format duplicates yields 2 JPG paths
    let jpg_txt = format_groups_to_txt(&all_fmt.groups, Some("JPG"));
    assert_eq!(jpg_txt.lines().count(), 2);
    assert!(jpg_txt.lines().all(|l| l.to_lowercase().ends_with(".jpg")));

    let csv = format_groups_to_csv(&all_fmt.groups, None);
    assert!(csv.contains("JPG + PSD"));
    assert!(csv.contains("CR2 + JPG"));

    // Catalog search by category = project finds only the PSD
    let cat_proj = db
        .query_photos(&CatalogFilter {
            category: Some("project".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(cat_proj.total_matches, 1);
    assert_eq!(cat_proj.photos[0].extension, "psd");
}

#[test]
fn test_http_api_read_only_and_exports() {
    let dir = TestDir::new("http_api");
    dir.write("dup/a.jpg", b"exact-http-bytes");
    dir.write("dup/b.jpg", b"exact-http-bytes");
    dir.write("edit/hero.jpg", b"hero-jpg");
    dir.write("edit/hero.psd", b"hero-psd-layers");

    let db_path = dir.path().join("api.db");
    run_sync_scan(&db_path, vec![dir.path().to_path_buf()]);

    let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
    let addr = server.server_addr().to_ip().expect("ip addr");

    let state = Arc::new(AppState::new(
        db_path.clone(),
        ScanManager::new(db_path, vec![dir.path().to_path_buf()], 2, false, true),
    ));

    // Serve 7 test requests on a background thread
    let st_clone = Arc::clone(&state);
    let handle = std::thread::spawn(move || {
        for _ in 0..7 {
            if let Ok(req) = server.recv() {
                handle_request(req, &st_clone);
            }
        }
    });

    let http_get = |path: &str| -> String {
        let mut stream = TcpStream::connect(addr).expect("connect");
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            path
        )
        .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    };

    // 1. Embedded Web UI at /
    let ui_resp = http_get("/");
    assert!(ui_resp.contains("200 OK"));
    assert!(ui_resp.contains("Never deletes"));

    // 2. Health endpoint
    let health_resp = http_get("/api/health");
    assert!(health_resp.contains("\"status\":\"ok\""));

    // 3. Exact duplicates API
    let exact_resp = http_get("/api/duplicates/exact");
    assert!(exact_resp.contains("\"total_groups\":1"));

    // 4. Format duplicates API filtered by JPG+PSD
    let fmt_resp = http_get("/api/duplicates/format?format_filter=JPG%2BPSD");
    assert!(fmt_resp.contains("\"format_pair\":\"JPG + PSD\""));

    // 5. Export extras-only txt
    let exp_resp = http_get("/api/export/exact?format=txt&extras_only=true");
    assert!(exp_resp.contains("attachment; filename=\"exact-duplicates.txt\""));

    // 6. Read-only folder browser API
    let browse_url = format!("/api/browse?path={}", dir.path().to_str().unwrap());
    let browse_resp = http_get(&browse_url);
    assert!(browse_resp.contains("\"name\":\"dup\""));
    assert!(browse_resp.contains("\"readable\":true"));

    // 7. System CPU/Memory/DB telemetry API
    let sys_resp = http_get("/api/system");
    assert!(sys_resp.contains("200 OK"));
    assert!(sys_resp.contains("\"journal_mode\":\"WAL\""));
    assert!(sys_resp.contains("\"db_size_bytes\""));

    handle.join().unwrap();
}

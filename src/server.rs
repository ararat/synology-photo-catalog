//! Lightweight, read-only embedded HTTP server serving the Web UI and REST API.
//!
//! Designed for low memory usage on a Synology DS418play (2 GB RAM) using
//! `tiny_http` with a small worker pool. Strictly read-only on all photo files:
//! exposes zero file-deletion or file-modification endpoints.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::database::{CatalogFilter, Database, ExactDupFilter, FormatDupFilter};
use crate::engine::ScanManager;
use crate::export::{
    custom_paths_to_csv, custom_paths_to_txt, exact_groups_to_csv, exact_groups_to_txt,
    format_groups_to_csv, format_groups_to_txt,
};
use crate::metrics::SystemMetricsSampler;

/// Embedded single-page Web UI served at `/`.
const INDEX_HTML: &str = include_str!("../web/index.html");

/// Shared server state passed to HTTP handler threads.
pub struct AppState {
    pub db_path: PathBuf,
    pub scan_manager: ScanManager,
    pub metrics: SystemMetricsSampler,
}

impl AppState {
    pub fn new(db_path: PathBuf, scan_manager: ScanManager) -> Self {
        Self {
            db_path,
            scan_manager,
            metrics: SystemMetricsSampler::new(),
        }
    }
}

#[derive(Deserialize)]
struct StartScanRequest {
    roots: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct CustomExportRequest {
    format: Option<String>,
    paths: Vec<String>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    read_only: bool,
    version: &'static str,
    default_roots: Vec<String>,
}

#[derive(Serialize)]
struct BrowseEntry {
    name: String,
    path: String,
    readable: bool,
}

#[derive(Serialize)]
struct BrowseResponse {
    current_path: String,
    parent_path: Option<String>,
    entries: Vec<BrowseEntry>,
    error: Option<String>,
}

/// Start the HTTP server on `bind_addr` (e.g. `"0.0.0.0:8080"`) with a fixed
/// 4-thread worker pool so concurrent requests never pile up unbounded SQLite caches.
pub fn run_server(bind_addr: &str, state: Arc<AppState>) -> Result<()> {
    let server = Arc::new(
        Server::http(bind_addr)
            .map_err(|e| anyhow::anyhow!("Failed to bind HTTP server on {}: {}", bind_addr, e))?,
    );

    eprintln!(
        "synology-photo-catalog listening on http://{} (STRICT READ-ONLY MODE, 4 HTTP workers)",
        bind_addr
    );

    let worker_count = 4;
    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let srv = Arc::clone(&server);
        let st = Arc::clone(&state);
        handles.push(std::thread::spawn(move || {
            for request in srv.incoming_requests() {
                handle_request(request, &st);
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }

    Ok(())
}

/// Handle a single HTTP request. Exposed publicly for integration tests.
pub fn handle_request(mut request: Request, state: &AppState) {
    let method = request.method().clone();
    let raw_url = request.url().to_string();
    let (path, query) = split_url(&raw_url);

    // Handle CORS preflight
    if method == Method::Options {
        let mut resp = Response::from_string("").with_status_code(StatusCode(204));
        add_cors_headers(&mut resp);
        let _ = request.respond(resp);
        return;
    }

    let result = match (&method, path) {
        (Method::Get, "/") | (Method::Get, "/index.html") => {
            Ok(html_response(INDEX_HTML))
        }
        (Method::Get, "/api/health") => {
            let body = HealthResponse {
                status: "ok",
                read_only: true,
                version: env!("CARGO_PKG_VERSION"),
                default_roots: state
                    .scan_manager
                    .default_roots()
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect(),
            };
            json_response(200, &body)
        }
        (Method::Get, "/api/system") => {
            let m = state.metrics.sample(&state.db_path);
            json_response(200, &m)
        }
        (Method::Get, "/api/browse") => {
            let req_path = query.get("path").map(|s| s.trim()).unwrap_or("");
            let body = browse_directories(req_path);
            json_response(200, &body)
        }
        (Method::Get, "/api/stats") => {
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.get_stats())
                .and_then(|stats| json_response(200, &stats))
        }
        (Method::Get, "/api/scans/current") => {
            let snap = state.scan_manager.status();
            json_response(200, &snap)
        }
        (Method::Get, "/api/scans/history") => {
            let limit = parse_usize(&query, "limit").unwrap_or(20);
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.get_scan_history(limit))
                .and_then(|rows| json_response(200, &rows))
        }
        (Method::Post, "/api/scans") => {
            let mut body_str = String::new();
            let _ = request.as_reader().read_to_string(&mut body_str);
            let roots_override = if body_str.trim().is_empty() {
                None
            } else {
                serde_json::from_str::<StartScanRequest>(&body_str)
                    .ok()
                    .and_then(|r| r.roots)
                    .map(|list| list.into_iter().map(PathBuf::from).collect::<Vec<_>>())
            };
            match state.scan_manager.start_scan(roots_override) {
                Ok(true) => json_response(
                    202,
                    &serde_json::json!({ "started": true, "status": state.scan_manager.status() }),
                ),
                Ok(false) => json_response(
                    409,
                    &serde_json::json!({ "started": false, "error": "A scan is already running" }),
                ),
                Err(e) => json_response(
                    400,
                    &serde_json::json!({ "started": false, "error": e.to_string() }),
                ),
            }
        }
        (Method::Post, "/api/scans/cancel") => {
            let cancelled = state.scan_manager.cancel();
            json_response(200, &serde_json::json!({ "cancelling": cancelled }))
        }
        (Method::Get, "/api/duplicates/exact") => {
            let filter = ExactDupFilter {
                path_contains: query.get("path_contains").cloned(),
                min_size: parse_u64(&query, "min_size"),
                limit: parse_usize(&query, "limit"),
                offset: parse_usize(&query, "offset"),
            };
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.query_exact_duplicates(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/duplicates/format") => {
            let filter = FormatDupFilter {
                path_contains: query.get("path_contains").cloned(),
                format_filter: query.get("format_filter").cloned(),
                match_reason: query.get("match_reason").cloned(),
                limit: parse_usize(&query, "limit"),
                offset: parse_usize(&query, "offset"),
            };
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.query_format_duplicates(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/photos") => {
            let filter = CatalogFilter {
                q: query.get("q").cloned(),
                category: query.get("category").cloned(),
                extension: query.get("extension").cloned(),
                camera: query.get("camera").cloned(),
                year: parse_i32(&query, "year"),
                min_size: parse_u64(&query, "min_size"),
                sort: query.get("sort").cloned(),
                limit: parse_usize(&query, "limit"),
                offset: parse_usize(&query, "offset"),
            };
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.query_photos(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/export/exact") => {
            let fmt = query
                .get("format")
                .map(|s| s.to_lowercase())
                .unwrap_or_else(|| "csv".to_string());
            let extras_only = query
                .get("extras_only")
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false);
            let filter = ExactDupFilter {
                path_contains: query.get("path_contains").cloned(),
                min_size: parse_u64(&query, "min_size"),
                limit: Some(usize::MAX),
                offset: Some(0),
            };
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.query_exact_duplicates(&filter))
                .and_then(|page| match fmt.as_str() {
                    "json" => download_response(
                        "exact-duplicates.json",
                        "application/json; charset=utf-8",
                        serde_json::to_string_pretty(&page.groups)?,
                    ),
                    "txt" => download_response(
                        "exact-duplicates.txt",
                        "text/plain; charset=utf-8",
                        exact_groups_to_txt(&page.groups, extras_only),
                    ),
                    _ => download_response(
                        "exact-duplicates.csv",
                        "text/csv; charset=utf-8",
                        exact_groups_to_csv(&page.groups, extras_only),
                    ),
                })
        }
        (Method::Get, "/api/export/format") => {
            let fmt = query
                .get("format")
                .map(|s| s.to_lowercase())
                .unwrap_or_else(|| "csv".to_string());
            let only_format = query.get("only_format").cloned();
            let filter = FormatDupFilter {
                path_contains: query.get("path_contains").cloned(),
                format_filter: query.get("format_filter").cloned(),
                match_reason: query.get("match_reason").cloned(),
                limit: Some(usize::MAX),
                offset: Some(0),
            };
            Database::open_readonly(&state.db_path)
                .and_then(|db| db.query_format_duplicates(&filter))
                .and_then(|page| match fmt.as_str() {
                    "json" => download_response(
                        "format-duplicates.json",
                        "application/json; charset=utf-8",
                        serde_json::to_string_pretty(&page.groups)?,
                    ),
                    "txt" => download_response(
                        "format-duplicates.txt",
                        "text/plain; charset=utf-8",
                        format_groups_to_txt(&page.groups, only_format.as_deref()),
                    ),
                    _ => download_response(
                        "format-duplicates.csv",
                        "text/csv; charset=utf-8",
                        format_groups_to_csv(&page.groups, only_format.as_deref()),
                    ),
                })
        }
        (Method::Post, "/api/export/custom") => {
            let mut body_str = String::new();
            let _ = request.as_reader().read_to_string(&mut body_str);
            match serde_json::from_str::<CustomExportRequest>(&body_str) {
                Ok(req) => {
                    let fmt = req
                        .format
                        .unwrap_or_else(|| "txt".to_string())
                        .to_lowercase();
                    match fmt.as_str() {
                        "json" => download_response(
                            "cleanup-list.json",
                            "application/json; charset=utf-8",
                            serde_json::to_string_pretty(&req.paths).unwrap_or_default(),
                        ),
                        "csv" => download_response(
                            "cleanup-list.csv",
                            "text/csv; charset=utf-8",
                            custom_paths_to_csv(&req.paths),
                        ),
                        _ => download_response(
                            "cleanup-list.txt",
                            "text/plain; charset=utf-8",
                            custom_paths_to_txt(&req.paths),
                        ),
                    }
                }
                Err(e) => json_response(400, &serde_json::json!({ "error": e.to_string() })),
            }
        }
        _ => json_response(404, &serde_json::json!({ "error": "Not found" })),
    };

    let mut response = match result {
        Ok(r) => r,
        Err(e) => Response::from_string(
            serde_json::json!({ "error": e.to_string() }).to_string(),
        )
        .with_status_code(StatusCode(500))
        .with_header(
            Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap(),
        ),
    };

    add_cors_headers(&mut response);
    let _ = request.respond(response);
}

fn add_cors_headers(resp: &mut Response<std::io::Cursor<Vec<u8>>>) {
    resp.add_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap());
    resp.add_header(
        Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, OPTIONS").unwrap(),
    );
    resp.add_header(
        Header::from_bytes("Access-Control-Allow-Headers", "Content-Type").unwrap(),
    );
}

fn html_response(body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_status_code(StatusCode(200))
        .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap())
}

fn json_response<T: Serialize>(
    code: u16,
    value: &T,
) -> Result<Response<std::io::Cursor<Vec<u8>>>> {
    let body = serde_json::to_string(value)?;
    Ok(Response::from_string(body)
        .with_status_code(StatusCode(code))
        .with_header(
            Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap(),
        ))
}

fn download_response(
    filename: &str,
    content_type: &str,
    body: String,
) -> Result<Response<std::io::Cursor<Vec<u8>>>> {
    Ok(Response::from_string(body)
        .with_status_code(StatusCode(200))
        .with_header(Header::from_bytes("Content-Type", content_type).unwrap())
        .with_header(
            Header::from_bytes(
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", filename),
            )
            .unwrap(),
        ))
}

fn split_url(url: &str) -> (&str, HashMap<String, String>) {
    let mut parts = url.splitn(2, '?');
    let path = parts.next().unwrap_or("/");
    let mut map = HashMap::new();
    if let Some(qs) = parts.next() {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let mut kv = pair.splitn(2, '=');
            if let Some(k) = kv.next() {
                let v = kv.next().unwrap_or("");
                map.insert(percent_decode(k), percent_decode(v));
            }
        }
    }
    (path, map)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_usize(q: &HashMap<String, String>, key: &str) -> Option<usize> {
    q.get(key).and_then(|v| v.parse().ok())
}

fn parse_u64(q: &HashMap<String, String>, key: &str) -> Option<u64> {
    q.get(key).and_then(|v| v.parse().ok())
}

fn parse_i32(q: &HashMap<String, String>, key: &str) -> Option<i32> {
    q.get(key).and_then(|v| v.parse().ok())
}

/// Read-only directory browser for the Web UI so users can pick real NAS folders
/// and immediately see which ones the `PhotoCatalog` service account can read.
fn browse_directories(requested: &str) -> BrowseResponse {
    use crate::scanner::is_ignored_name;
    use std::fs;
    use std::path::Path;

    // When empty or "/", list Synology /volume* mounts if present; otherwise list "/"
    if requested.is_empty() || requested == "/" {
        let mut volumes: Vec<BrowseEntry> = Vec::new();
        if let Ok(rd) = fs::read_dir("/") {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("volume") && entry.path().is_dir() {
                    let p = entry.path();
                    let readable = fs::read_dir(&p).is_ok();
                    volumes.push(BrowseEntry {
                        name,
                        path: p.to_string_lossy().to_string(),
                        readable,
                    });
                }
            }
        }
        volumes.sort_by(|a, b| a.name.cmp(&b.name));
        if !volumes.is_empty() {
            return BrowseResponse {
                current_path: "/".to_string(),
                parent_path: None,
                entries: volumes,
                error: None,
            };
        }
    }

    let target = if requested.is_empty() { "/" } else { requested };
    let path = Path::new(target);
    let parent_path = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .filter(|p| !p.is_empty() && p != target);

    match fs::read_dir(path) {
        Ok(rd) => {
            let mut entries = Vec::new();
            for item in rd.flatten() {
                let p = item.path();
                if !p.is_dir() {
                    continue;
                }
                if is_ignored_name(&item.file_name()) {
                    continue;
                }
                let name = item.file_name().to_string_lossy().to_string();
                if name.starts_with('@') || name.starts_with('.') {
                    continue;
                }
                let readable = fs::read_dir(&p).is_ok();
                entries.push(BrowseEntry {
                    name,
                    path: p.to_string_lossy().to_string(),
                    readable,
                });
            }
            entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            BrowseResponse {
                current_path: target.to_string(),
                parent_path,
                entries,
                error: None,
            }
        }
        Err(e) => BrowseResponse {
            current_path: target.to_string(),
            parent_path,
            entries: Vec::new(),
            error: Some(format!("Cannot read {}: {}", target, e)),
        },
    }
}

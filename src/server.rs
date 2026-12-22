//! Lightweight embedded HTTP server serving the Web UI and REST API.
//!
//! Designed for low memory usage on a Synology DS418play (2 GB RAM) using
//! `tiny_http` with a small worker pool. Every `/api/*` route except
//! `/api/health` requires the access key (`X-Access-Key` header or `key` query
//! parameter) when one is configured, because the package runs as root and can
//! move files. All moves go through the undoable journal; nothing is deleted.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

use crate::database::{CatalogFilter, Database, ExactDupFilter, FormatDupFilter};
use crate::engine::{run_scan_blocking, ScanConfig, ScanManager, ScanStatusSnapshot};
use crate::export::{
    csv_escape, custom_paths_to_csv, custom_paths_to_txt, exact_groups_to_csv, exact_groups_to_txt,
    format_groups_to_csv, format_groups_to_txt,
};
use crate::jobs::{JobCtx, JobManager};
use crate::metrics::SystemMetricsSampler;
use crate::settings::Settings;
use crate::watcher::WatcherStatus;

/// Embedded single-page Web UI served at `/`.
const INDEX_HTML: &str = include_str!("../web/index.html");

type HttpResponse = Response<std::io::Cursor<Vec<u8>>>;

/// Shared server state passed to HTTP handler threads.
pub struct AppState {
    pub db_path: PathBuf,
    pub scan_manager: ScanManager,
    pub metrics: SystemMetricsSampler,
    pub settings: Arc<RwLock<Settings>>,
    pub settings_path: PathBuf,
    pub var_dir: PathBuf,
    pub thumb_dir: PathBuf,
    pub jobs: JobManager,
    pub watcher: Arc<Mutex<WatcherStatus>>,
    pub access_key: Option<String>,
    /// Photo shares: every move must stay inside these.
    pub roots: Vec<PathBuf>,
}

impl AppState {
    pub fn new(db_path: PathBuf, scan_manager: ScanManager) -> Self {
        let var_dir = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let roots: Vec<PathBuf> = scan_manager
            .default_roots()
            .iter()
            .map(|r| crate::paths::resolve_for_guard(r))
            .collect();
        let settings_path = var_dir.join("settings.json");
        let mut settings = Settings::load_or_default(&settings_path, &roots);
        settings.normalize_paths();
        scan_manager.set_exclude_dirs(settings.scan_exclusions());
        Self {
            db_path,
            scan_manager,
            metrics: SystemMetricsSampler::new(),
            settings: Arc::new(RwLock::new(settings)),
            settings_path,
            thumb_dir: var_dir.join("thumbs"),
            var_dir,
            jobs: JobManager::new(),
            watcher: Arc::new(Mutex::new(WatcherStatus::default())),
            access_key: None,
            roots,
        }
    }

    pub fn with_access_key(mut self, key: Option<String>) -> Self {
        self.access_key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
        self
    }

    /// Crash recovery + the incoming folder watcher. Call once at startup.
    pub fn start_background(&self) {
        if let Ok(db) = Database::open(&self.db_path) {
            match crate::journal::recover_pending(&db, &self.roots) {
                Ok(n) if n > 0 => eprintln!("journal: settled {} interrupted move(s)", n),
                Ok(_) => {}
                Err(e) => eprintln!("journal: recovery failed: {:#}", e),
            }
        }
        crate::indexing::recover_on_startup(&self.var_dir);
        crate::watcher::spawn(
            self.db_path.clone(),
            Arc::clone(&self.settings),
            self.roots.clone(),
            Arc::clone(&self.watcher),
        );
    }

    fn settings_snapshot(&self) -> Settings {
        self.settings.read().unwrap().clone()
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

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlanRequest {
    scan: bool,
    ai: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClassifyRequest {
    verify: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct VerifyRequest {
    buckets: Vec<String>,
}

#[derive(Deserialize)]
struct KeepRequest {
    group_hash: String,
    keep_path: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AiLabelRequest {
    relabel: bool,
    limit: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AiTestRequest {
    path: Option<String>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    read_only: bool,
    auth_required: bool,
    is_root: bool,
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
        "synology-photo-catalog listening on http://{} (4 HTTP workers, access key {})",
        bind_addr,
        if state.access_key.is_some() { "required" } else { "NOT set" }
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

fn is_root_user() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authorized(request: &Request, query: &HashMap<String, String>, state: &AppState) -> bool {
    let key = match &state.access_key {
        Some(k) => k,
        None => return true,
    };
    let header = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-Access-Key"))
        .map(|h| h.value.as_str().to_string());
    let given = header.or_else(|| query.get("key").cloned()).unwrap_or_default();
    constant_time_eq(given.as_bytes(), key.as_bytes())
}

fn read_body(request: &mut Request) -> String {
    let mut body = String::new();
    let _ = request.as_reader().take(4 * 1024 * 1024).read_to_string(&mut body);
    body
}

fn parse_body<T: for<'de> Deserialize<'de> + Default>(body: &str) -> std::result::Result<T, String> {
    if body.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(body).map_err(|e| format!("Invalid JSON body: {}", e))
}

fn job_started(result: std::result::Result<(), String>) -> Result<HttpResponse> {
    match result {
        Ok(()) => json_response(202, &serde_json::json!({ "started": true })),
        Err(e) => json_response(409, &serde_json::json!({ "started": false, "error": e })),
    }
}

/// Run a catalog scan inside a job, mirroring scan progress into the job status.
fn scan_in_job(cfg: ScanConfig, ctx: &JobCtx) -> Result<ScanStatusSnapshot> {
    let status = Arc::new(Mutex::new(ScanStatusSnapshot::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    let finished = AtomicBool::new(false);
    std::thread::scope(|sc| {
        sc.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                {
                    let s = status.lock().unwrap();
                    ctx.set_phase(&format!("scanning ({})", s.phase));
                    ctx.total.store(s.files_full_hash_total.max(s.files_discovered), Ordering::Relaxed);
                    ctx.done.store(
                        if s.phase == "full_hashing" { s.files_full_hashed } else { s.files_discovered },
                        Ordering::Relaxed,
                    );
                }
                if ctx.cancelled() {
                    cancel.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(std::time::Duration::from_millis(700));
            }
        });
        let r = run_scan_blocking(&cfg, &status, &cancel);
        finished.store(true, Ordering::Relaxed);
        r
    })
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

    // Running as root without a key would let anyone on the LAN move files: refuse.
    if path.starts_with("/api/") && path != "/api/health" && state.access_key.is_none() && is_root_user() {
        let mut resp = json_response(
            403,
            &serde_json::json!({ "error": "No access key configured. Set one in the Package Center wizard (upgrade/repair) before using the app." }),
        )
        .unwrap();
        add_cors_headers(&mut resp);
        let _ = request.respond(resp);
        return;
    }

    if path.starts_with("/api/") && path != "/api/health" && !authorized(&request, &query, state) {
        let mut resp = json_response(401, &serde_json::json!({ "error": "Access key required" })).unwrap();
        add_cors_headers(&mut resp);
        let _ = request.respond(resp);
        return;
    }

    let result = route(&mut request, &method, path, &query, state);

    let mut response = match result {
        Ok(r) => r,
        Err(e) => Response::from_string(
            serde_json::json!({ "error": format!("{:#}", e) }).to_string(),
        )
        .with_status_code(StatusCode(500))
        .with_header(
            Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap(),
        ),
    };

    add_cors_headers(&mut response);
    let _ = request.respond(response);
}

fn route(
    request: &mut Request,
    method: &Method,
    path: &str,
    query: &HashMap<String, String>,
    state: &AppState,
) -> Result<HttpResponse> {
    let db_path = state.db_path.clone();
    match (method, path) {
        (Method::Get, "/") | (Method::Get, "/index.html") => Ok(html_response(INDEX_HTML)),
        (Method::Get, "/api/health") => {
            let body = HealthResponse {
                status: "ok",
                read_only: false,
                auth_required: state.access_key.is_some(),
                is_root: is_root_user(),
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
            json_response(200, &browse_directories(req_path))
        }
        (Method::Get, "/api/stats") => Database::open_readonly(&db_path)
            .and_then(|db| db.get_stats())
            .and_then(|stats| json_response(200, &stats)),
        (Method::Get, "/api/scans/current") => json_response(200, &state.scan_manager.status()),
        (Method::Get, "/api/scans/history") => {
            let limit = parse_usize(query, "limit").unwrap_or(20);
            Database::open_readonly(&db_path)
                .and_then(|db| db.get_scan_history(limit))
                .and_then(|rows| json_response(200, &rows))
        }
        (Method::Post, "/api/scans") => {
            let body_str = read_body(request);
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
                Err(e) => json_response(400, &serde_json::json!({ "started": false, "error": e.to_string() })),
            }
        }
        (Method::Post, "/api/scans/cancel") => {
            let cancelled = state.scan_manager.cancel();
            json_response(200, &serde_json::json!({ "cancelling": cancelled }))
        }
        (Method::Get, "/api/duplicates/exact") => {
            let filter = ExactDupFilter {
                path_contains: query.get("path_contains").cloned(),
                min_size: parse_u64(query, "min_size"),
                limit: parse_usize(query, "limit"),
                offset: parse_usize(query, "offset"),
            };
            Database::open_readonly(&db_path)
                .and_then(|db| db.query_exact_duplicates(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/duplicates/format") => {
            let filter = FormatDupFilter {
                path_contains: query.get("path_contains").cloned(),
                format_filter: query.get("format_filter").cloned(),
                match_reason: query.get("match_reason").cloned(),
                limit: parse_usize(query, "limit"),
                offset: parse_usize(query, "offset"),
            };
            Database::open_readonly(&db_path)
                .and_then(|db| db.query_format_duplicates(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/photos") => {
            let filter = CatalogFilter {
                q: query.get("q").cloned(),
                category: query.get("category").cloned(),
                extension: query.get("extension").cloned(),
                camera: query.get("camera").cloned(),
                year: parse_i32(query, "year"),
                min_size: parse_u64(query, "min_size"),
                sort: query.get("sort").cloned(),
                limit: parse_usize(query, "limit"),
                offset: parse_usize(query, "offset"),
            };
            Database::open_readonly(&db_path)
                .and_then(|db| db.query_photos(&filter))
                .and_then(|page| json_response(200, &page))
        }
        (Method::Get, "/api/export/exact") => {
            let fmt = query.get("format").map(|s| s.to_lowercase()).unwrap_or_else(|| "csv".to_string());
            let extras_only = query.get("extras_only").map(|v| v == "true" || v == "1").unwrap_or(false);
            let filter = ExactDupFilter {
                path_contains: query.get("path_contains").cloned(),
                min_size: parse_u64(query, "min_size"),
                limit: Some(usize::MAX),
                offset: Some(0),
            };
            Database::open_readonly(&db_path)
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
            let fmt = query.get("format").map(|s| s.to_lowercase()).unwrap_or_else(|| "csv".to_string());
            let only_format = query.get("only_format").cloned();
            let filter = FormatDupFilter {
                path_contains: query.get("path_contains").cloned(),
                format_filter: query.get("format_filter").cloned(),
                match_reason: query.get("match_reason").cloned(),
                limit: Some(usize::MAX),
                offset: Some(0),
            };
            Database::open_readonly(&db_path)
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
            let body_str = read_body(request);
            match serde_json::from_str::<CustomExportRequest>(&body_str) {
                Ok(req) => {
                    let fmt = req.format.unwrap_or_else(|| "txt".to_string()).to_lowercase();
                    match fmt.as_str() {
                        "json" => download_response(
                            "cleanup-list.json",
                            "application/json; charset=utf-8",
                            serde_json::to_string_pretty(&req.paths).unwrap_or_default(),
                        ),
                        "csv" => download_response("cleanup-list.csv", "text/csv; charset=utf-8", custom_paths_to_csv(&req.paths)),
                        _ => download_response("cleanup-list.txt", "text/plain; charset=utf-8", custom_paths_to_txt(&req.paths)),
                    }
                }
                Err(e) => json_response(400, &serde_json::json!({ "error": e.to_string() })),
            }
        }

        // ---------------- Settings ----------------
        (Method::Get, "/api/settings") => {
            let mut v = state.settings_snapshot().redacted();
            v["tokens"] = serde_json::json!(crate::sorter::ALL_TOKENS);
            v["roots"] = serde_json::json!(state.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>());
            json_response(200, &v)
        }
        (Method::Put, "/api/settings") | (Method::Post, "/api/settings") => {
            let body = read_body(request);
            let mut incoming: Settings = match serde_json::from_str(&body) {
                Ok(s) => s,
                Err(e) => return json_response(400, &serde_json::json!({ "error": format!("Invalid settings: {}", e) })),
            };
            let current = state.settings_snapshot();
            if incoming.ai.api_key.is_empty() {
                incoming.ai.api_key = current.ai.api_key.clone();
            }
            if incoming.ai.api_key == "-" {
                incoming.ai.api_key.clear(); // explicit "remove key"
            }
            incoming.normalize_paths();
            if let Err(e) = incoming.validate(&state.roots) {
                return json_response(400, &serde_json::json!({ "error": e.to_string() }));
            }
            incoming.save(&state.settings_path)?;
            state.scan_manager.set_exclude_dirs(incoming.scan_exclusions());
            let redacted = incoming.redacted();
            *state.settings.write().unwrap() = incoming;
            json_response(200, &redacted)
        }

        // ---------------- Jobs & journal ----------------
        (Method::Get, "/api/jobs/current") => json_response(200, &state.jobs.snapshot()),
        (Method::Post, "/api/jobs/cancel") => {
            let c = state.jobs.cancel();
            json_response(200, &serde_json::json!({ "cancelling": c }))
        }
        (Method::Get, "/api/runs") => Database::open_readonly(&db_path)
            .and_then(|db| crate::journal::list_runs(&db, parse_usize(query, "limit").unwrap_or(50)))
            .and_then(|rows| json_response(200, &rows)),
        (Method::Post, p) if p.starts_with("/api/runs/") && p.ends_with("/undo") => {
            let id: i64 = match p.trim_start_matches("/api/runs/").trim_end_matches("/undo").parse() {
                Ok(v) => v,
                Err(_) => return json_response(400, &serde_json::json!({ "error": "bad run id" })),
            };
            let roots = state.roots.clone();
            job_started(state.jobs.start("undo", move |ctx| {
                let mut db = Database::open(&db_path)?;
                crate::journal::undo_run(&mut db, id, &roots, ctx)
            }))
        }
        (Method::Get, p) if p.starts_with("/api/runs/") && p.ends_with("/journal.csv") => {
            let id: i64 = p.trim_start_matches("/api/runs/").trim_end_matches("/journal.csv").parse().unwrap_or(-1);
            let db = Database::open_readonly(&db_path)?;
            download_response(&format!("journal-run-{}.csv", id), "text/csv; charset=utf-8", crate::journal::journal_csv(&db, id)?)
        }

        // ---------------- Sorter ----------------
        (Method::Post, "/api/sort/preview") => {
            let body = read_body(request);
            let s: Settings = if body.trim().is_empty() {
                state.settings_snapshot()
            } else {
                match serde_json::from_str(&body) {
                    Ok(s) => s,
                    Err(e) => return json_response(400, &serde_json::json!({ "error": format!("Invalid settings: {}", e) })),
                }
            };
            let db = Database::open_readonly(&db_path)?;
            let rows = crate::sorter::preview(&db, &s, parse_usize(query, "limit").unwrap_or(30).min(200))?;
            json_response(200, &serde_json::json!({ "rows": rows }))
        }
        (Method::Post, "/api/sort/plan") => {
            let req: PlanRequest = match parse_body(&read_body(request)) {
                Ok(r) => r,
                Err(e) => return json_response(400, &serde_json::json!({ "error": e })),
            };
            let s = state.settings_snapshot();
            let var_dir = state.var_dir.clone();
            let sources: Vec<PathBuf> = s.sort.source_roots.iter().map(PathBuf::from).collect();
            let scan_cfg = state.scan_manager.config_for(sources);
            job_started(state.jobs.start("sort-plan", move |ctx| {
                let mut result = serde_json::json!({});
                if req.scan {
                    let _pause = crate::indexing::PauseGuard::new(s.sort.pause_indexing, &s.indexing, &var_dir, "initial sort scan");
                    let snap = scan_in_job(scan_cfg, ctx)?;
                    if snap.phase == "cancelled" {
                        anyhow::bail!("cancelled");
                    }
                    result["scan"] = serde_json::json!({ "files": snap.files_discovered, "new_or_changed": snap.files_indexed });
                }
                if req.ai && s.ai.enabled {
                    let r = crate::vision::label_job(&db_path, &s.ai, &s.sort.source_roots, false, None, ctx)?;
                    result["ai"] = r;
                }
                result["plan"] = crate::sorter::build_plan(&db_path, &s, ctx)?;
                Ok(result)
            }))
        }
        (Method::Get, "/api/sort/summary") => Database::open_readonly(&db_path)
            .and_then(|db| crate::sorter::plan_summary(&db))
            .and_then(|v| json_response(200, &v)),
        (Method::Get, "/api/sort/plan") => {
            let db = Database::open_readonly(&db_path)?;
            let v = crate::sorter::plan_page(
                &db,
                query.get("action").map(String::as_str),
                query.get("status").map(String::as_str),
                query.get("q").map(String::as_str),
                parse_usize(query, "limit").unwrap_or(100).min(1000),
                parse_usize(query, "offset").unwrap_or(0),
            )?;
            json_response(200, &v)
        }
        (Method::Get, "/api/export/sort-plan.csv") => {
            let db = Database::open_readonly(&db_path)?;
            let v = crate::sorter::plan_page(&db, None, None, None, usize::MAX, 0)?;
            let mut out = String::from("action,status,rule,date_source,size,path,destination,final_path,duplicate_of,note\n");
            for r in v["rows"].as_array().cloned().unwrap_or_default() {
                let g = |k: &str| r[k].as_str().unwrap_or("").to_string();
                out.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{}\n",
                    g("action"), g("status"), csv_escape(&g("rule")), g("date_source"), r["size"],
                    csv_escape(&g("path")), csv_escape(&g("dest")), csv_escape(&g("final_path")),
                    csv_escape(&g("dup_of")), csv_escape(&g("note"))
                ));
            }
            download_response("sort-plan.csv", "text/csv; charset=utf-8", out)
        }
        (Method::Post, "/api/sort/execute") => {
            let s = state.settings_snapshot();
            let roots = state.roots.clone();
            let var_dir = state.var_dir.clone();
            job_started(state.jobs.start("sort-execute", move |ctx| {
                crate::sorter::execute_plan(&db_path, &s, &roots, &var_dir, ctx)
            }))
        }

        // ---------------- Duplicate cleanup ----------------
        (Method::Post, "/api/dedupe/classify") => {
            let req: ClassifyRequest = parse_body(&read_body(request)).unwrap_or_default();
            let s = state.settings_snapshot();
            let threads = state.scan_manager.io_threads();
            job_started(state.jobs.start("dedupe-classify", move |ctx| {
                let mut out = serde_json::json!({ "classify": crate::dedupe::classify(&db_path, &s, ctx)? });
                if req.verify {
                    out["verify"] = crate::dedupe::verify(&db_path, threads, &["remove", "choose", "protected"], ctx)?;
                }
                Ok(out)
            }))
        }
        (Method::Post, "/api/dedupe/verify") => {
            let req: VerifyRequest = parse_body(&read_body(request)).unwrap_or_default();
            let threads = state.scan_manager.io_threads();
            let buckets: Vec<String> = if req.buckets.is_empty() {
                vec!["remove".into(), "choose".into(), "protected".into()]
            } else {
                req.buckets
            };
            job_started(state.jobs.start("dedupe-verify", move |ctx| {
                let b: Vec<&str> = buckets.iter().map(String::as_str).collect();
                crate::dedupe::verify(&db_path, threads, &b, ctx)
            }))
        }
        (Method::Post, "/api/dedupe/quarantine") => {
            let s = state.settings_snapshot();
            let roots = state.roots.clone();
            job_started(state.jobs.start("dedupe-move", move |ctx| crate::dedupe::quarantine(&db_path, &s, &roots, ctx)))
        }
        (Method::Get, "/api/dedupe/summary") => Database::open_readonly(&db_path)
            .and_then(|db| crate::dedupe::summary(&db))
            .and_then(|v| json_response(200, &v)),
        (Method::Get, "/api/dedupe/groups") => {
            let db = Database::open_readonly(&db_path)?;
            let v = crate::dedupe::page(
                &db,
                query.get("bucket").map(String::as_str),
                query.get("status").map(String::as_str),
                query.get("q").map(String::as_str),
                parse_usize(query, "limit").unwrap_or(25).min(200),
                parse_usize(query, "offset").unwrap_or(0),
            )?;
            json_response(200, &v)
        }
        (Method::Post, "/api/dedupe/keep") => {
            let body = read_body(request);
            let req: KeepRequest = match serde_json::from_str(&body) {
                Ok(r) => r,
                Err(e) => return json_response(400, &serde_json::json!({ "error": e.to_string() })),
            };
            let db = Database::open(&db_path)?;
            match crate::dedupe::set_keep(&db, &state.settings_snapshot(), &req.group_hash, &req.keep_path) {
                Ok(()) => json_response(200, &serde_json::json!({ "ok": true })),
                Err(e) => json_response(400, &serde_json::json!({ "error": e.to_string() })),
            }
        }
        (Method::Get, "/api/export/dedupe.csv") => {
            let db = Database::open_readonly(&db_path)?;
            download_response("duplicates-cleanup.csv", "text/csv; charset=utf-8", crate::dedupe::export_csv(&db)?)
        }

        // ---------------- Thumbnails ----------------
        (Method::Get, "/api/thumb") => {
            let p = query.get("path").cloned().unwrap_or_default();
            let size = parse_u64(query, "size").unwrap_or(320).clamp(64, 1280) as u32;
            let db = Database::open_readonly(&db_path)?;
            // Only catalogued photos can be previewed: no arbitrary file reads.
            let rec = match db.get_photo_by_path(&p)? {
                Some(r) => r,
                None => return json_response(404, &serde_json::json!({ "error": "not a catalogued photo" })),
            };
            let orientation = db.get_orientation(&p);
            match crate::thumbs::get_or_create(&state.thumb_dir, &p, rec.size, rec.modified_time, rec.format_category.as_str(), orientation, size) {
                Ok(bytes) => Ok(Response::from_data(bytes)
                    .with_status_code(StatusCode(200))
                    .with_header(Header::from_bytes("Content-Type", "image/jpeg").unwrap())
                    .with_header(Header::from_bytes("Cache-Control", "private, max-age=86400").unwrap())),
                Err(_) => Ok(Response::from_string(crate::thumbs::placeholder_svg(&rec.extension))
                    .with_status_code(StatusCode(200))
                    .with_header(Header::from_bytes("Content-Type", "image/svg+xml").unwrap())),
            }
        }
        (Method::Post, "/api/thumbs/generate") => {
            let thumb_dir = state.thumb_dir.clone();
            job_started(state.jobs.start("thumbnails", move |ctx| {
                let db = Database::open(&db_path)?;
                let mut paths = crate::dedupe::all_paths(&db)?;
                if paths.is_empty() {
                    let page = db.query_exact_duplicates(&ExactDupFilter { limit: Some(usize::MAX), offset: Some(0), ..Default::default() })?;
                    paths = page.groups.into_iter().flat_map(|g| g.files.into_iter().map(|f| f.path)).collect();
                }
                ctx.set_phase("generating thumbnails");
                ctx.set_total(paths.len() as u64);
                let (mut made, mut failed) = (0u64, 0u64);
                for p in paths {
                    if ctx.cancelled() {
                        break;
                    }
                    ctx.set_current(&p);
                    if let Some(rec) = db.get_photo_by_path(&p)? {
                        let o = db.get_orientation(&p);
                        match crate::thumbs::get_or_create(&thumb_dir, &p, rec.size, rec.modified_time, rec.format_category.as_str(), o, 320) {
                            Ok(_) => made += 1,
                            Err(_) => {
                                failed += 1;
                                ctx.inc_error();
                            }
                        }
                    }
                    ctx.inc_done();
                }
                Ok(serde_json::json!({ "thumbnails": made, "no_preview": failed }))
            }))
        }

        // ---------------- AI labeling ----------------
        (Method::Post, "/api/ai/test") => {
            let req: AiTestRequest = parse_body(&read_body(request)).unwrap_or_default();
            let s = state.settings_snapshot();
            let db = Database::open_readonly(&db_path)?;
            let p = match req.path.filter(|p| !p.is_empty()) {
                Some(p) => p,
                None => match db.conn().query_row(
                    "SELECT path FROM images WHERE format_category = 'raster' ORDER BY RANDOM() LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                ) {
                    Ok(p) => p,
                    Err(_) => return json_response(400, &serde_json::json!({ "error": "Scan some photos first" })),
                },
            };
            let rec = match db.get_photo_by_path(&p)? {
                Some(r) => r,
                None => return json_response(404, &serde_json::json!({ "error": "not a catalogued photo" })),
            };
            let started = std::time::Instant::now();
            let outcome = crate::thumbs::render(Path::new(&p), rec.format_category.as_str(), db.get_orientation(&p), s.ai.image_max_dim)
                .and_then(|jpeg| crate::vision::classify_jpeg(&s.ai, &jpeg));
            match outcome {
                Ok(label) => json_response(200, &serde_json::json!({ "ok": true, "path": p, "label": label, "elapsed_ms": started.elapsed().as_millis() as u64 })),
                Err(e) => json_response(502, &serde_json::json!({ "ok": false, "path": p, "error": format!("{:#}", e) })),
            }
        }
        (Method::Post, "/api/ai/label") => {
            let req: AiLabelRequest = parse_body(&read_body(request)).unwrap_or_default();
            let s = state.settings_snapshot();
            job_started(state.jobs.start("ai-label", move |ctx| {
                crate::vision::label_job(&db_path, &s.ai, &s.sort.source_roots, req.relabel, req.limit, ctx)
            }))
        }
        (Method::Get, "/api/ai/labels") => Database::open_readonly(&db_path)
            .and_then(|db| crate::vision::label_counts(&db))
            .and_then(|v| json_response(200, &v)),

        // ---------------- Synology indexing & incoming folder ----------------
        (Method::Get, "/api/indexing") => {
            json_response(200, &crate::indexing::status(&state.settings_snapshot().indexing, &state.var_dir))
        }
        (Method::Post, "/api/indexing/pause") => {
            match crate::indexing::pause(&state.settings_snapshot().indexing, &state.var_dir, "manual") {
                Ok(s) => json_response(200, &s),
                Err(e) => json_response(500, &serde_json::json!({ "error": e.to_string() })),
            }
        }
        (Method::Post, "/api/indexing/resume") => match crate::indexing::resume(&state.var_dir) {
            Ok(v) => json_response(200, &v),
            Err(e) => json_response(500, &serde_json::json!({ "error": e.to_string() })),
        },
        (Method::Get, "/api/incoming") => {
            let st = state.watcher.lock().unwrap().clone();
            json_response(200, &st)
        }

        _ => json_response(404, &serde_json::json!({ "error": "Not found" })),
    }
}

fn add_cors_headers(resp: &mut HttpResponse) {
    resp.add_header(Header::from_bytes("Access-Control-Allow-Origin", "*").unwrap());
    resp.add_header(Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, PUT, OPTIONS").unwrap());
    resp.add_header(Header::from_bytes("Access-Control-Allow-Headers", "Content-Type, X-Access-Key").unwrap());
}

fn html_response(body: &str) -> HttpResponse {
    Response::from_string(body)
        .with_status_code(StatusCode(200))
        .with_header(Header::from_bytes("Content-Type", "text/html; charset=utf-8").unwrap())
}

fn json_response<T: Serialize>(code: u16, value: &T) -> Result<HttpResponse> {
    let body = serde_json::to_string(value)?;
    Ok(Response::from_string(body)
        .with_status_code(StatusCode(code))
        .with_header(Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap()))
}

fn download_response(filename: &str, content_type: &str, body: String) -> Result<HttpResponse> {
    Ok(Response::from_string(body)
        .with_status_code(StatusCode(200))
        .with_header(Header::from_bytes("Content-Type", content_type).unwrap())
        .with_header(
            Header::from_bytes("Content-Disposition", format!("attachment; filename=\"{}\"", filename)).unwrap(),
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

/// Directory browser for the Web UI so users can pick real NAS folders
/// and immediately see which ones are readable.
fn browse_directories(requested: &str) -> BrowseResponse {
    use crate::scanner::is_ignored_name;
    use std::fs;

    // When empty or "/", list Synology /volume* mounts if present; otherwise list "/"
    if requested.is_empty() || requested == "/" {
        let mut volumes: Vec<BrowseEntry> = Vec::new();
        if let Ok(rd) = fs::read_dir("/") {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("volume") && entry.path().is_dir() {
                    let p = entry.path();
                    let readable = fs::read_dir(&p).is_ok();
                    volumes.push(BrowseEntry { name, path: p.to_string_lossy().to_string(), readable });
                }
            }
        }
        volumes.sort_by(|a, b| a.name.cmp(&b.name));
        if !volumes.is_empty() {
            return BrowseResponse { current_path: "/".to_string(), parent_path: None, entries: volumes, error: None };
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
                if !p.is_dir() || is_ignored_name(&item.file_name()) {
                    continue;
                }
                let name = item.file_name().to_string_lossy().to_string();
                if name.starts_with('@') || name.starts_with('.') {
                    continue;
                }
                let readable = fs::read_dir(&p).is_ok();
                entries.push(BrowseEntry { name, path: p.to_string_lossy().to_string(), readable });
            }
            entries.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
            BrowseResponse { current_path: target.to_string(), parent_path, entries, error: None }
        }
        Err(e) => BrowseResponse {
            current_path: target.to_string(),
            parent_path,
            entries: Vec::new(),
            error: Some(format!("Cannot read {}: {}", target, e)),
        },
    }
}

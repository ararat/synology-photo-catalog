use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use synology_photo_catalog::database::{Database, ExactDupFilter, FormatDupFilter};
use synology_photo_catalog::engine::{run_scan_blocking, ScanConfig, ScanManager, ScanStatusSnapshot};
use synology_photo_catalog::export::{
    exact_groups_to_csv, exact_groups_to_txt, format_groups_to_csv, format_groups_to_txt,
};
use synology_photo_catalog::server::{run_server, AppState};

#[derive(Parser)]
#[command(
    name = "synology-photo-catalog",
    version,
    about = "Read-only Synology NAS photo catalog, exact duplicate & cross-format duplicate analyzer"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the embedded Web UI & read-only REST API server
    Serve {
        /// Address and port to bind (e.g. 0.0.0.0:8080)
        #[arg(short, long, default_value = "0.0.0.0:8080")]
        bind: String,

        /// Path to the local SQLite catalog database
        #[arg(short, long, default_value = "photos.db")]
        database: PathBuf,

        /// Default photo root directories to scan (read-only)
        #[arg(short, long)]
        roots: Vec<PathBuf>,

        /// Number of I/O worker threads (2-4 recommended for DS418play RAID)
        #[arg(short = 't', long, default_value = "2")]
        io_threads: usize,

        /// Follow symbolic links during scans
        #[arg(long, default_value = "false")]
        follow_symlinks: bool,

        /// Include 0-byte image files
        #[arg(long, default_value = "false")]
        include_empty: bool,
    },

    /// Run a one-shot read-only incremental scan from the CLI
    Scan {
        /// Directories to scan (read-only)
        #[arg(required = true)]
        roots: Vec<PathBuf>,

        /// Path to the local SQLite catalog database
        #[arg(short, long, default_value = "photos.db")]
        database: PathBuf,

        /// Number of I/O worker threads
        #[arg(short = 't', long, default_value = "2")]
        io_threads: usize,

        /// Follow symbolic links
        #[arg(long, default_value = "false")]
        follow_symlinks: bool,

        /// Include 0-byte image files
        #[arg(long, default_value = "false")]
        include_empty: bool,
    },

    /// Export exact or format duplicates from the database
    Export {
        /// Path to the SQLite catalog database
        #[arg(short, long, default_value = "photos.db")]
        database: PathBuf,

        /// What to export: exact or format
        #[arg(short, long, default_value = "exact")]
        kind: String,

        /// Output format: json, csv, or txt
        #[arg(short, long, default_value = "csv")]
        format: String,

        /// For exact duplicates: export only extra copies (omit first file per group)
        #[arg(long, default_value = "false")]
        extras_only: bool,

        /// For format duplicates: filter pair (e.g. JPG+RAW, JPG+PSD, RAW, PSD)
        #[arg(long)]
        format_filter: Option<String>,

        /// For format duplicates: export only a single format (e.g. JPG)
        #[arg(long)]
        only_format: Option<String>,
    },

    /// Show catalog statistics from the database
    Stats {
        /// Path to the SQLite catalog database
        #[arg(short, long, default_value = "photos.db")]
        database: PathBuf,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Serve {
            bind,
            database,
            roots,
            io_threads,
            follow_symlinks,
            include_empty,
        } => {
            // Ensure DB is initialized on startup
            let _ = Database::open(&database)?;

            let scan_manager = ScanManager::new(
                database.clone(),
                roots,
                io_threads,
                follow_symlinks,
                !include_empty,
            );
            let state = Arc::new(AppState {
                db_path: database,
                scan_manager,
            });
            run_server(&bind, state)?;
        }

        Commands::Scan {
            roots,
            database,
            io_threads,
            follow_symlinks,
            include_empty,
        } => {
            let config = ScanConfig {
                db_path: database,
                roots,
                io_threads,
                follow_symlinks,
                skip_empty: !include_empty,
                batch_size: 2000,
            };
            let status = Arc::new(Mutex::new(ScanStatusSnapshot::default()));
            let cancel = Arc::new(AtomicBool::new(false));
            let snap = run_scan_blocking(&config, &status, &cancel)?;
            println!("{}", serde_json::to_string_pretty(&snap)?);
        }

        Commands::Export {
            database,
            kind,
            format,
            extras_only,
            format_filter,
            only_format,
        } => {
            let db = Database::open(&database)?;
            match kind.as_str() {
                "format" => {
                    let page = db.query_format_duplicates(&FormatDupFilter {
                        format_filter,
                        limit: Some(usize::MAX),
                        offset: Some(0),
                        ..Default::default()
                    })?;
                    match format.as_str() {
                        "json" => println!("{}", serde_json::to_string_pretty(&page.groups)?),
                        "txt" => print!("{}", format_groups_to_txt(&page.groups, only_format.as_deref())),
                        _ => print!("{}", format_groups_to_csv(&page.groups, only_format.as_deref())),
                    }
                }
                _ => {
                    let page = db.query_exact_duplicates(&ExactDupFilter {
                        limit: Some(usize::MAX),
                        offset: Some(0),
                        ..Default::default()
                    })?;
                    match format.as_str() {
                        "json" => println!("{}", serde_json::to_string_pretty(&page.groups)?),
                        "txt" => print!("{}", exact_groups_to_txt(&page.groups, extras_only)),
                        _ => print!("{}", exact_groups_to_csv(&page.groups, extras_only)),
                    }
                }
            }
        }

        Commands::Stats { database } => {
            let db = Database::open(&database)?;
            let stats = db.get_stats()?;
            println!("{}", serde_json::to_string_pretty(&stats)?);
        }
    }

    Ok(())
}

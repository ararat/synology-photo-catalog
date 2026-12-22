//! Synology NAS photo organiser: catalog, exact & cross-format duplicate finder,
//! byte-for-byte duplicate verification and cleanup, rule/template/AI based photo
//! sorting (initial sort + incoming folder watcher) with an embedded Web UI and
//! REST API.
//!
//! **Never deletes photos.** Every move made by the app is journaled before it
//! happens and can be undone; duplicates are moved into a single duplicates
//! folder instead of being deleted; existing files are never overwritten.

pub mod database;
pub mod dedupe;
pub mod engine;
pub mod export;
pub mod formats;
pub mod hasher;
pub mod indexing;
pub mod jobs;
pub mod journal;
pub mod metadata;
pub mod metrics;
pub mod paths;
pub mod scanner;
pub mod server;
pub mod settings;
pub mod sorter;
pub mod thumbs;
pub mod vision;
pub mod watcher;

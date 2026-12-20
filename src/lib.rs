//! Read-only Synology NAS photo catalog, exact duplicate finder, and
//! cross-format duplicate finder (`JPG + RAW`, `JPG + PSD`, etc.) with an
//! embedded Web UI and REST API.
//!
//! **Strictly read-only:** no module in this crate ever writes, renames, or
//! deletes any user photo file. The only writes occur inside the local SQLite
//! index database.

pub mod database;
pub mod engine;
pub mod export;
pub mod formats;
pub mod hasher;
pub mod metadata;
pub mod metrics;
pub mod scanner;
pub mod server;

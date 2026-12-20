<p align="center">
  <img src="assets/logo.png" alt="Synology Photo Catalog Logo" width="180"/>
</p>

<h1 align="center">Synology Photo Catalog</h1>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-1.75%2B-orange?logo=rust" alt="Rust"/>
  <img src="https://img.shields.io/badge/Synology-DSM%207%20SPK-0f172a?logo=synology" alt="Synology DSM 7"/>
  <img src="https://img.shields.io/badge/NAS%20Access-Strictly%20Read--Only-22c55e" alt="Strictly Read-Only"/>
  <img src="https://img.shields.io/badge/Target-DS418play%20(apollolake%20%2F%20x86__64)-38bdf8" alt="DS418play"/>
</p>

A lightweight, **strictly read-only** photo catalog, exact duplicate finder, and **Format Duplicate** (`JPG + RAW`, `JPG + PSD`, etc.) analyzer built in Rust for **Synology DSM 7 NAS** devices (tested on **DS418play / `apollolake` / `x86_64`**).

It runs **directly on the NAS** as a native Synology `.spk` package with an embedded **Web UI** and **REST API**—eliminating SMB/NFS network bottlenecks while **never writing, renaming, or deleting any photo file**.

---

## Key Features

- **Strictly Read-Only by Design & OS Permissions**
  - Zero filesystem write, rename, or delete calls anywhere in the scanner or API.
  - Under DSM 7, the package runs as an isolated non-root system user (`PhotoCatalog`), and its `conf/resource` `data-share` worker automatically grants **Read-Only (`ro`)** access to your chosen shared folder during installation.
- **Built for Low-RAM NAS Hardware (DS418play · 2 Cores · 2 GB RAM)**
  - No pixel decoding or thumbnail generation on the NAS—header-only EXIF & dimension extraction (first 64 KB) + streaming `xxHash3-128` hashing.
  - Bounded-channel streaming pipeline (`scanner → I/O workers → batched SQLite writer`) with incremental caching and `scan_id` watermark pruning.
  - Automatically skips Synology system folders (`@eaDir`, `#recycle`, `#snapshot`, `@SynoResource`, `@tmp`, `.SynologyWorkingDirectory`).
- **Two Distinct Duplicate Categories**
  1. **Exact Duplicates** — Byte-for-byte identical files confirmed via `(file_size, xxHash3-128)` with two-stage partial + full hashing.
  2. **Format Duplicates** — Same image stored in different formats (`JPG + CR2/NEF/ARW/DNG/RAF`, `JPG + PSD/PSB`, `JPG + TIFF`, etc.), matched by **same folder + filename stem** and/or **EXIF `DateTimeOriginal` + `camera_model`**, tagged with match confidence.
- **Embedded Web UI & Script-Friendly Exports**
  - Built-in **Read-Only NAS Folder Browser** showing live folder readability.
  - Filterable Dashboard, Exact Duplicates, Format Duplicates, and Photo Catalog tabs.
  - One-click **Export All**, **Extras Only**, or **Selected** lists in `.json`, `.csv`, or `.txt` for external review/cleanup tools.

---

## Supported Formats

| Category | Extensions |
| --- | --- |
| **Raster** | `jpg`, `jpeg`, `png`, `gif`, `bmp`, `webp`, `tiff`, `tif`, `heic`, `heif`, `avif` |
| **RAW** | `raw`, `cr2`, `cr3`, `nef`, `arw`, `dng`, `orf`, `rw2`, `pef`, `sr2`, `raf` |
| **Project** | `psd`, `psb` |

---

## How It Works

```text
Synology Local RAID (/volume1/Photos · Read-Only)
        │
        ▼
[1. Synology-Safe Scanner]   Skips @eaDir, #recycle, #snapshot; streams into bounded channel
        │
        ▼
[2. Single-Open Workers]     Checks RAM cache map; for new/changed files reads first 64 KB:
                             • EXIF metadata (date, camera, lens, ISO, aperture, shutter, GPS)
                             • Image dimensions (width × height, header-only)
                             • Partial hash (16 KB head + 16 KB tail) & full hash if <= 64 KB
        │
        ▼
[3. Batched SQLite Writer]   Commits batches to local photos.db (WAL mode) + scan_id pruning
        │
        ▼
[4. Full-Hash Pass]          Streams full xxHash3-128 ONLY on (file_size, partial_hash) collisions
        │
        ▼
[5. Embedded Web UI & API]   http://<nas-ip>:8088 (Exact Duplicates, Format Duplicates, Catalog, Exports)
```

---

## Building & Installing the Synology DSM 7 `.spk`

### 1. Build the `.spk`

```bash
# Run unit + integration tests (including live HTTP API tests)
cargo test

# Cross-compile static Linux x86_64 binary and package auto-versioned .spk
# Automatically supports: native Linux x86_64, x86_64-linux-musl-gcc, cargo-zigbuild, cross, or Docker
./synology/build-spk.sh
```

Each build automatically increments the `0.1.xx` version in `synology/VERSION` and outputs:

```text
dist/PhotoCatalog-0.1.x-apollolake.spk
```

### 2. Install on Your Synology NAS (DSM 7.x)

1. Open **Package Center → Manual Install** and upload `PhotoCatalog-0.1.x-apollolake.spk`.
2. In the **Setup Wizard**, enter your **Shared Folder Name** (e.g., `Photos`), **Volume Path** (`/volume1`), **HTTP Port** (`8088`), and **I/O Threads** (`2`).
3. DSM 7's `data-share` resource worker automatically grants the `PhotoCatalog` service account **Read-Only** permission to that shared folder.
4. Open **`http://<your-nas-ip>:8088`** in your browser and click **Scan Photos Now** (or **Browse NAS Folders…**).

---

## Local Development & CLI Usage

```bash
# Run locally against any photo folder
cargo run -- serve --bind 127.0.0.1:8088 --database ./photos.db --roots ~/Pictures

# One-shot incremental scan
cargo run -- scan ~/Pictures --database ./photos.db --io-threads 2

# Export exact or format duplicates from CLI
cargo run -- export --database ./photos.db --kind exact --format txt --extras-only
cargo run -- export --database ./photos.db --kind format --format csv --format-filter "JPG+PSD"

# Show JSON catalog statistics
cargo run -- stats --database ./photos.db
```

---

## REST API Reference

All endpoints include `Access-Control-Allow-Origin: *` and are **strictly read-only** with respect to photo files:

| Method & Endpoint | Description |
| --- | --- |
| `GET /` | Embedded Web UI |
| `GET /api/health` | Health check (`read_only: true`, version, default roots) |
| `GET /api/browse?path=/volume1` | Read-only NAS folder browser with readability check |
| `GET /api/stats` | Library totals, recoverable space, breakdowns by category, extension, year, camera |
| `GET /api/scans/current` | Live scan progress snapshot |
| `GET /api/scans/history` | Recent scan history |
| `POST /api/scans` | Start background scan (optional JSON `{"roots": ["/volume1/Photos"]}`) |
| `POST /api/scans/cancel` | Stop active scan |
| `GET /api/duplicates/exact` | Paginated exact duplicate groups (`?path_contains=&min_size=&limit=&offset=`) |
| `GET /api/duplicates/format` | Paginated format duplicate groups (`?format_filter=JPG+RAW\|JPG+PSD\|RAW\|PSD&match_reason=&limit=&offset=`) |
| `GET /api/photos` | Search/sort catalog (`?q=&category=&extension=&camera=&year=&min_size=&sort=&limit=&offset=`) |
| `GET /api/export/exact` | Export exact duplicates (`?format=json\|csv\|txt&extras_only=true\|false`) |
| `GET /api/export/format` | Export format duplicates (`?format=json\|csv\|txt&format_filter=&only_format=JPG`) |
| `POST /api/export/custom` | Export a custom selected cleanup list (`{"format":"txt"\|"csv"\|"json","paths":[...]}`) |

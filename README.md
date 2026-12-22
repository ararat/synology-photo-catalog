<p align="center">
  <img src="assets/logo.svg" alt="Photo Catalog &amp; Sorter logo" width="180"/>
</p>

<h1 align="center">Synology Photo Catalog &amp; Sorter</h1>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-1.75%2B-orange?logo=rust" alt="Rust"/>
  <img src="https://img.shields.io/badge/Synology-DSM%207%20SPK-0f172a?logo=synology" alt="Synology DSM 7"/>
  <img src="https://img.shields.io/badge/Photos-Never%20Deleted%20%C2%B7%20Undoable%20Moves-22c55e" alt="Never deletes"/>
  <img src="https://img.shields.io/badge/Target-DS418play%20(apollolake%20%2F%20x86__64)-38bdf8" alt="DS418play"/>
</p>

A photo catalog and organiser for **Synology DSM 7 NAS** devices (tested on **DS418play / `apollolake` / `x86_64`**), built in Rust. It runs as a native `.spk` package with an embedded **Web UI** and **REST API**. It has two separate parts:

1. **Sorter**: organises photos by date, EXIF data, rules and AI content labels.
   * **Initial Sort**: sorts a whole shared folder in two steps. *Plan* touches nothing and lets you review every move. *Execute* moves the files while Synology indexing is paused.
   * **Incoming Folder**: a "to be sorted" drop folder. Each copied photo is sorted as soon as its copy finishes.
2. **Duplicates**: finds exact and cross-format (`JPG + RAW`, `JPG + PSD`) duplicates. You mark which folders or patterns hold the **originals**. Every other copy is **verified byte-for-byte** and then **moved to a single duplicates folder**. Thumbnails support visual comparison.

**About the logo:** the photo's landscape is drawn as *sorted bars*, so the hillside is also an ascending sort. The dashed copy lifted off behind it is a duplicate that gets set aside, not deleted. The green badge, a check inside a circular arrow, means *verified byte-for-byte, and every move can be undone*.

## Safety model

* **Photos are never deleted and never overwritten.** "Removing" a duplicate means moving it to the duplicates folder. Name clashes get `_1`, `_2`, … (atomic `renameat2(RENAME_NOREPLACE)`).
* **Every move is journaled before it happens** and can be undone per run from **Activity & Undo**. Interrupted moves are settled automatically at the next start.
* **Duplicates are verified over 100 % of their bytes** against the copy that stays, and re-checked (size and mtime) just before they move. Files that changed, hardlinks, symlinks and protected patterns are never moved.
* **Moves stay inside the configured photo share(s)**. Symlinks and non-regular files are refused.
* **The package runs as root**, so it can move files in any folder of the share and stop or start Synology indexing. For that reason the Web UI and API require the **access key** set in the install wizard. Without a key, a root instance refuses all API calls.
* A move between two different volumes or Btrfs shares (where `rename` is impossible) copies the file, verifies it byte-for-byte, and only then removes the source.

## Key Features

- **Initial sort**
  - Date resolution in your chosen order: EXIF `DateTimeOriginal` → file name (`IMG_20190714_183205`, `2019-07-14 18.32.05`, …) → file modified time.
  - Folder and file name templates with tokens and fallbacks, for example `{year}/{year}-{month}`, `{camera|No Camera}/{date}_{time}_{original}`. Tokens: `year month day hour minute second month_name month_short date time quarter decade date_source camera camera_make camera_model lens ext EXT format category ai_label orientation gps original source_folder source_path width height`.
  - Ordered rules with AND-conditions on extension, format, category, camera, lens, path/glob, AI label, date source, year, orientation, GPS, size and dimensions. A rule can either *sort into its own template* or *leave the file where it is*.
  - Live preview, a reviewable and downloadable plan, `.xmp`/`.aae`/`.thm` sidecars moved along, and byte-identical name collisions sent to the duplicates folder.
  - **Synology indexing paused** during the scan and the move: Synology Photos, Media Server, `synoindexd` (configurable). Only services that were running are stopped, and exactly those are restarted, even after a crash. The process also runs at low CPU and low I/O priority (`nice` + `ionice`).
- **Incoming folder**: inotify wake-up with a polling fallback, and a settle time so slow SMB copies finish first. Exact duplicates of library photos are verified and moved to the duplicates folder. New photos go through the same templates and rules. Non-photo files are left alone.
- **AI content labels** from any OpenAI-compatible `/v1/chat/completions` vision endpoint (Ollama, LM Studio, vLLM, LocalAI, …). Only a small preview (512 px by default) is sent. Labels feed `{ai_label}` and rules.
- **Duplicate cleanup**: buckets `keep` / `remove` / `choose` / `protected` for every file of every group, a "Keep this one" decision for `choose` groups, byte-for-byte verification (the logic of `validate_duplicates.py`), a move to the duplicates folder, and a CSV of every row.
- **Thumbnails**: Synology's own `@eaDir` thumbnails first, then a capped one-at-a-time decode (JPEG, PNG, GIF, WebP, TIFF, BMP), then the EXIF-embedded preview (RAW). Thumbnails are cached in the package folder. Only catalogued photos can be previewed.
- **Built for low-RAM NAS hardware**: a streaming scan pipeline, incremental re-scans, header-only EXIF, SQLite WAL with capped caches, and one heavy disk task at a time.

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
Synology Local RAID (/volume1/Photos)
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
[5. Embedded Web UI & API]   http://<nas-ip>:8088 (Sorter, Duplicates, Catalog, Activity & Undo)
        │
        ▼
[6. Journaled moves]         Sort / duplicate / incoming moves -> moves table -> undo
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
2. In the **Setup Wizard**, enter your **Shared Folder Name** (e.g., `Photos`), **Volume Path** (`/volume1`), **HTTP Port** (`8088`), **I/O Threads** (`2`) and an **Access key** (8+ characters).
3. The package runs as **root** (see *Safety model*). DSM may show a warning for this when installing a third-party package.
4. Open **`http://<your-nas-ip>:8088`**, enter the access key and click **Scan Photos Now**.
5. **Sorter → Initial Sort**: set the destination and templates, build the plan, review it, then execute. Afterwards, run *Re-index* in Synology Photos → Settings so it picks up the new locations.
6. **Duplicates → Cleanup**: list your originals folders, run *Classify + verify*, review (thumbnails), then *Move verified duplicates*. Empty the duplicates folder yourself once you are satisfied.

---

## Testing

```bash
cargo test                                  # everything, including the real-image tests
tests/fixtures/fetch-real-samples.sh        # optional: re-verify (or re-download) the samples by checksum
```

| Suite | What it covers |
|---|---|
| unit tests (`src/*`) | globs and patterns, name sanitising, date parsing and fallbacks, templates, rules, AI reply parsing, `/proc` parsing |
| `tests/integration_tests.rs` | scanner, exact and cross-format duplicates, incremental re-scan, exports |
| `tests/organizer_tests.rs` | sort → execute → undo, duplicate classify → verify → move → undo, incoming folder, access key, never overwriting, share boundary and symlink refusal |
| `tests/real_image_tests.rs` | **adversarial tests on real JPEG and RAW files** (see below) |

`real_image_tests` uses 5 real JPEGs (Fujifilm, Canon, Samsung with orientation 6, two iPhone shots of the same scene) and 4 RAWs (Canon CR2, Nikon NEF, Sony ARW, Leica DNG). The JPEGs are CC0 from Wikimedia Commons and the RAWs are CC0 from raw.pixls.us. From these files it builds true duplicates and false duplicates, then checks that only the true ones move:

- **Bit flips:** one bit flipped at byte 0, inside the EXIF header, at the 64 KB / 16 KB hash windows, at 1 MiB read-block boundaries, in the middle and in the last byte. Truncated by one byte and appended by one byte. Files that are exact multiples of 1 MiB, and empty files.
- **Same picture, different bytes:** an EXIF-only edit of the same length (so the size is the same), a re-encoded copy, and a different shot of the same scene.
- **A lying catalog:** a copy is changed with its size and modified time put back, so the incremental scan keeps the old hash. Verification must catch it.
- **Changes after verification:** the duplicate or the keeper is changed after verification (modified time put back), or the keeper is deleted. Nothing may move.
- **Hardlinks** of a real RAW, and **name clashes** by case or Unicode normalisation (NFC vs NFD) when moving. Nothing may be overwritten.
- **Crash recovery:** an interrupted cross-volume copy (partial file is cleaned up, source kept) and a finished-but-unjournaled rename.
- **Real metadata:** EXIF dates and camera read from every sample, a thumbnail for every JPEG and RAW, orientation applied, damaged files (truncated, zeroed, garbage, empty) fail without a panic, and the sort plan files each photo under its EXIF year.

The samples (about 45 MB) are committed under `tests/fixtures/real/` and listed with their sources in `SOURCES.md`. If they are missing, the tests print a notice and pass; set `REQUIRE_REAL_FIXTURES=1` to make that a failure.

---

## Local Development & CLI Usage

```bash
# Run locally against any photo folder (settings.json, thumbnails and the journal live next to the DB)
PHOTO_CATALOG_ACCESS_KEY=dev-key-123 cargo run -- serve --bind 127.0.0.1:8088 --database ./var/photos.db --roots ~/Pictures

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

Every `/api/*` route except `/api/health` needs the access key (`X-Access-Key` header or `key=` query parameter). Only the job endpoints for sort execute, duplicate move and undo move files, and only through the journal.

| Method & Endpoint | Description |
| --- | --- |
| `GET /` | Embedded Web UI |
| `GET /api/health` | Health check (version, default roots, `auth_required`, `is_root`) |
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
| `GET / PUT /api/settings` | Sort, incoming, duplicates, AI and indexing settings (API key never returned) |
| `POST /api/sort/preview` | Destinations for a sample of photos with (unsaved) settings |
| `POST /api/sort/plan` | Job: optional rescan + AI labeling, then build the plan (`{"scan":true,"ai":false}`) |
| `GET /api/sort/summary`, `GET /api/sort/plan` | Plan totals and paginated rows (`?action=&status=&q=`) |
| `POST /api/sort/execute` | Job: move planned files (indexing paused) |
| `POST /api/dedupe/classify` | Job: bucket every duplicate against the originals (`{"verify":true}` also verifies) |
| `POST /api/dedupe/verify`, `POST /api/dedupe/quarantine` | Jobs: byte-for-byte verification; move verified duplicates |
| `GET /api/dedupe/summary`, `GET /api/dedupe/groups`, `POST /api/dedupe/keep` | Cleanup review and manual keeper choice |
| `GET /api/thumb?path=&size=` · `POST /api/thumbs/generate` | Thumbnail (catalogued photos only) · pre-generate job |
| `POST /api/ai/test` · `POST /api/ai/label` · `GET /api/ai/labels` | AI endpoint test · labeling job · label counts |
| `GET /api/indexing` · `POST /api/indexing/pause` · `POST /api/indexing/resume` | Synology indexing control |
| `GET /api/incoming` | Incoming watcher status and recent events |
| `GET /api/jobs/current` · `POST /api/jobs/cancel` | Background job progress / stop |
| `GET /api/runs` · `POST /api/runs/{id}/undo` · `GET /api/runs/{id}/journal.csv` | Move journal and undo |
| `GET /api/export/dedupe.csv` · `GET /api/export/sort-plan.csv` | Full cleanup rows / full sort plan |

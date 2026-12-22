//! Thumbnails for visual comparison in the duplicate screens (and AI previews).
//!
//! Cheapest source first, so the 2-core NAS is not loaded:
//! 1. Synology's own thumbnails in `@eaDir/<file>/SYNOPHOTO_THUMB_*.jpg` (already
//!    rotated; present for anything Synology Photos indexed);
//! 2. a full decode for JPEG/PNG/GIF/WebP/TIFF/BMP (one at a time, memory-capped);
//! 3. the EXIF-embedded preview (RAW files and anything that cannot be decoded).
//!
//! Results are cached as small JPEGs in the package var folder. Reading only:
//! photo files are opened read-only and never written.

use anyhow::{Context, Result};
use image::{DynamicImage, ImageReader};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use xxhash_rust::xxh3::xxh3_128;

static DECODE_GATE: Mutex<()> = Mutex::new(());

const EADIR_SIZES: &[(&str, u32)] = &[
    ("SYNOPHOTO_THUMB_SM.jpg", 240),
    ("SYNOPHOTO_THUMB_M.jpg", 320),
    ("SYNOPHOTO_THUMB_B.jpg", 640),
    ("SYNOPHOTO_THUMB_L.jpg", 800),
    ("SYNOPHOTO_THUMB_XL.jpg", 1280),
];

pub fn cache_path(cache_dir: &Path, path: &str, size: u64, mtime: i64, max_dim: u32) -> PathBuf {
    let key = xxh3_128(format!("{}|{}|{}|{}", path, size, mtime, max_dim).as_bytes());
    let hex = format!("{:032x}", key);
    cache_dir.join(&hex[..2]).join(format!("{}.jpg", hex))
}

fn eadir_thumb(path: &Path, max_dim: u32) -> Option<PathBuf> {
    let dir = path.parent()?;
    let name = path.file_name()?;
    let base = dir.join("@eaDir").join(name);
    let mut best: Option<PathBuf> = None;
    for (file, dim) in EADIR_SIZES {
        let p = base.join(file);
        if p.is_file() {
            best = Some(p);
            if *dim >= max_dim {
                break;
            }
        }
    }
    best
}

fn exif_preview(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let exif = exif::Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut reader)
        .or_else(|e| e.distill_partial_result(|_| {}))
        .ok()?;
    let off = exif.get_field(exif::Tag::JPEGInterchangeFormat, exif::In::THUMBNAIL)?.value.get_uint(0)? as usize;
    let len = exif.get_field(exif::Tag::JPEGInterchangeFormatLength, exif::In::THUMBNAIL)?.value.get_uint(0)? as usize;
    let buf = exif.buf();
    if len == 0 || off.checked_add(len)? > buf.len() {
        return None;
    }
    Some(buf[off..off + len].to_vec())
}

/// Fallback for RAWs whose preview sits in a sub-IFD (Nikon NEF, many DNGs): find the
/// JPEG streams embedded in the file and decode the smallest one that is at least
/// `max_dim` on its long side (or the largest one if none is that big).
fn embedded_jpeg_preview(path: &Path, max_dim: u32) -> Option<DynamicImage> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > 200 * 1024 * 1024 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let mut found: Vec<(u32, usize)> = Vec::new(); // (long side, offset)
    let mut i = 0usize;
    while i + 4 < bytes.len() && found.len() < 64 {
        if bytes[i] == 0xFF && bytes[i + 1] == 0xD8 && bytes[i + 2] == 0xFF {
            if let Ok(d) = imagesize::blob_size(&bytes[i..]) {
                let long = d.width.max(d.height) as u32;
                if (64..=12_000).contains(&long) && d.width.min(d.height) >= 16 {
                    found.push((long, i));
                }
            }
        }
        i += 1;
    }
    found.sort();
    let pick: Vec<usize> = {
        let big: Vec<usize> = found.iter().filter(|(l, _)| *l >= max_dim).map(|&(_, o)| o).collect();
        if big.is_empty() { found.iter().rev().map(|&(_, o)| o).collect() } else { big }
    };
    for off in pick.into_iter().take(4) {
        let mut reader = ImageReader::new(Cursor::new(&bytes[off..]));
        reader.set_format(image::ImageFormat::Jpeg);
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(320 * 1024 * 1024);
        reader.limits(limits);
        if let Ok(img) = reader.decode() {
            return Some(img);
        }
    }
    None
}

fn decode_tiff_first_ifd(path: &Path) -> Result<DynamicImage> {
    let mut head = [0u8; 4];
    std::io::Read::read_exact(&mut std::fs::File::open(path)?, &mut head)?;
    if head != *b"II*\0" && head != *b"MM\0*" {
        anyhow::bail!("not TIFF-based");
    }
    let mut reader = ImageReader::open(path)?;
    reader.set_format(image::ImageFormat::Tiff);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(320 * 1024 * 1024);
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    reader.limits(limits);
    Ok(reader.decode()?)
}

fn decode_limited(path: &Path) -> Result<DynamicImage> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(320 * 1024 * 1024);
    limits.max_image_width = Some(20_000);
    limits.max_image_height = Some(20_000);
    reader.limits(limits);
    Ok(reader.decode()?)
}

fn decode_bytes(bytes: &[u8]) -> Result<DynamicImage> {
    Ok(ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.decode()?)
}

fn orient(img: DynamicImage, orientation: Option<u32>) -> DynamicImage {
    match orientation.and_then(|o| image::metadata::Orientation::from_exif(o as u8)) {
        Some(o) => {
            let mut img = img;
            img.apply_orientation(o);
            img
        }
        None => img,
    }
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode_image(&rgb)?;
    Ok(out)
}

/// Produce a JPEG thumbnail (longest side `max_dim`) without any caching.
pub fn render(path: &Path, category: &str, orientation: Option<u32>, max_dim: u32) -> Result<Vec<u8>> {
    let max_dim = max_dim.clamp(64, 1600);
    if let Some(t) = eadir_thumb(path, max_dim) {
        if let Ok(img) = decode_limited(&t) {
            return encode_jpeg(&img.thumbnail(max_dim, max_dim), 82);
        }
    }
    let _gate = DECODE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if category != "raw" && category != "project" {
        if let Ok(img) = decode_limited(path) {
            return encode_jpeg(&orient(img.thumbnail(max_dim, max_dim), orientation), 82);
        }
    }
    if let Some(bytes) = exif_preview(path) {
        if let Ok(img) = decode_bytes(&bytes) {
            return encode_jpeg(&orient(img.thumbnail(max_dim, max_dim), orientation), 82);
        }
    }
    if category == "raw" || category == "project" {
        if let Some(img) = embedded_jpeg_preview(path, max_dim) {
            return encode_jpeg(&orient(img.thumbnail(max_dim, max_dim), orientation), 82);
        }
        // TIFF-based RAW whose first directory is an uncompressed RGB preview (e.g. Leica DNG).
        if let Ok(img) = decode_tiff_first_ifd(path) {
            return encode_jpeg(&orient(img.thumbnail(max_dim, max_dim), orientation), 82);
        }
    }
    anyhow::bail!("no preview available for {}", path.display())
}

/// Cached thumbnail. The caller must have checked that `path` is a catalogued photo.
pub fn get_or_create(
    cache_dir: &Path,
    path: &str,
    size: u64,
    mtime: i64,
    category: &str,
    orientation: Option<u32>,
    max_dim: u32,
) -> Result<Vec<u8>> {
    let cp = cache_path(cache_dir, path, size, mtime, max_dim);
    if let Ok(bytes) = std::fs::read(&cp) {
        return Ok(bytes);
    }
    let bytes = render(Path::new(path), category, orientation, max_dim)?;
    if let Some(parent) = cp.parent() {
        std::fs::create_dir_all(parent).context("create thumbnail cache folder")?;
    }
    let tmp = cp.with_extension("tmp");
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &cp);
    }
    Ok(bytes)
}

/// Neutral SVG shown when no preview can be produced.
pub fn placeholder_svg(label: &str) -> String {
    let safe: String = label.chars().filter(|c| c.is_ascii_alphanumeric()).take(6).collect();
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='160' height='120' viewBox='0 0 160 120'>\
         <rect width='160' height='120' fill='#1b2742'/>\
         <text x='80' y='58' fill='#8b9bb4' font-family='sans-serif' font-size='14' text-anchor='middle'>No preview</text>\
         <text x='80' y='80' fill='#cbd5e1' font-family='sans-serif' font-size='16' font-weight='bold' text-anchor='middle'>{}</text></svg>",
        safe.to_uppercase()
    )
}

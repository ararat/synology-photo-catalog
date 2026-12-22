//! Single-open, header-only EXIF & image dimension extraction combined with
//! partial (and for small files, full) `xxHash3-128` hashing.
//!
//! Strictly read-only: opens files with `File::open` and never decodes full
//! pixel buffers, keeping CPU and RAM low on a 2-core Synology DS418play.

use anyhow::Result;
use exif::{In, Tag, Value};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use xxhash_rust::xxh3::Xxh3;

/// Number of header bytes read in the single initial read (64 KB covers EXIF & image headers).
pub const HEADER_READ_SIZE: usize = 64 * 1024;

/// Bytes sampled from the head and tail for partial hashing (16 KB each).
pub const PARTIAL_CHUNK_SIZE: usize = 16 * 1024;

/// Extracted image dimensions and EXIF catalog fields.
#[derive(Debug, Default, Clone)]
pub struct PhotoMetadata {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<u32>,
    pub date_taken: Option<String>,
    pub year_taken: Option<i32>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub lens_model: Option<String>,
    pub iso: Option<u32>,
    pub aperture: Option<f64>,
    pub shutter_speed: Option<String>,
    pub focal_length_mm: Option<f64>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
}

/// Output of the single-open header inspection pass.
#[derive(Debug, Clone)]
pub struct HeaderInspection {
    pub metadata: PhotoMetadata,
    pub partial_hash: u128,
    /// Present when the entire file fit inside `HEADER_READ_SIZE` (<= 64 KB),
    /// avoiding a second read for small files.
    pub full_hash: Option<u128>,
}

/// Open `path` read-only once, read up to 64 KB from the start (and 16 KB from
/// the tail if larger), extract dimensions + EXIF, and compute the partial hash.
pub fn inspect_file_header(path: &Path, file_size: u64) -> Result<HeaderInspection> {
    let mut file = File::open(path)?;

    let to_read = (file_size as usize).min(HEADER_READ_SIZE);
    let mut head_buf = vec![0u8; to_read];
    let head_len = read_up_to(&mut file, &mut head_buf)?;
    head_buf.truncate(head_len);

    // 1. Dimensions (header-only, supports JPEG, PNG, PSD, TIFF, HEIC, WEBP, BMP, GIF, etc.)
    let mut metadata = PhotoMetadata::default();
    if let Ok(dims) = imagesize::blob_size(&head_buf) {
        metadata.width = Some(dims.width as u32);
        metadata.height = Some(dims.height as u32);
    }

    // 2. EXIF metadata (header-only from the same in-memory buffer)
    parse_exif_into(&head_buf, &mut metadata);

    // 3. Partial hash (and full hash if entire file was already read into head_buf)
    if file_size <= HEADER_READ_SIZE as u64 && head_len as u64 == file_size {
        let mut full_hasher = Xxh3::new();
        full_hasher.update(&head_buf);
        let full_hash = full_hasher.digest128();

        let partial_hash = if file_size <= (PARTIAL_CHUNK_SIZE * 2) as u64 {
            full_hash
        } else {
            let mut ph = Xxh3::new();
            ph.update(&head_buf[..PARTIAL_CHUNK_SIZE]);
            ph.update(&head_buf[head_len - PARTIAL_CHUNK_SIZE..]);
            ph.update(&file_size.to_le_bytes());
            ph.digest128()
        };

        return Ok(HeaderInspection {
            metadata,
            partial_hash,
            full_hash: Some(full_hash),
        });
    }

    // Large file (> 64 KB): hash first 16 KB + seek to last 16 KB
    let mut ph = Xxh3::new();
    let head_sample = head_len.min(PARTIAL_CHUNK_SIZE);
    ph.update(&head_buf[..head_sample]);

    let tail_offset = file_size.saturating_sub(PARTIAL_CHUNK_SIZE as u64);
    file.seek(SeekFrom::Start(tail_offset))?;
    let mut tail_buf = [0u8; PARTIAL_CHUNK_SIZE];
    let tail_len = read_up_to(&mut file, &mut tail_buf)?;
    ph.update(&tail_buf[..tail_len]);
    ph.update(&file_size.to_le_bytes());

    Ok(HeaderInspection {
        metadata,
        partial_hash: ph.digest128(),
        full_hash: None,
    })
}

fn parse_exif_into(buf: &[u8], meta: &mut PhotoMetadata) {
    let mut cursor = Cursor::new(buf);
    // Header-only buffer: TIFF-based RAWs (CR2 especially) point to IFDs past the
    // 64 KB we read. Keep whatever was parsed instead of discarding everything.
    let exif_data = match exif::Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut cursor)
        .or_else(|e| e.distill_partial_result(|_| {}))
    {
        Ok(e) => e,
        Err(_) => return,
    };

    // Date taken: prefer DateTimeOriginal, fall back to DateTimeDigitized / DateTime
    let raw_date = get_ascii(&exif_data, Tag::DateTimeOriginal)
        .or_else(|| get_ascii(&exif_data, Tag::DateTimeDigitized))
        .or_else(|| get_ascii(&exif_data, Tag::DateTime));

    if let Some(dt) = raw_date {
        let normalized = normalize_exif_datetime(&dt);
        if normalized.len() >= 4 {
            if let Ok(year) = normalized[..4].parse::<i32>() {
                if (1900..=2200).contains(&year) {
                    meta.year_taken = Some(year);
                }
            }
        }
        meta.date_taken = Some(normalized);
    }

    meta.camera_make = get_ascii(&exif_data, Tag::Make);
    meta.camera_model = get_ascii(&exif_data, Tag::Model);
    meta.lens_model = get_ascii(&exif_data, Tag::LensModel);
    meta.orientation = get_uint(&exif_data, Tag::Orientation);
    meta.iso = get_uint(&exif_data, Tag::PhotographicSensitivity);
    meta.aperture = get_rational_f64(&exif_data, Tag::FNumber);
    meta.focal_length_mm = get_rational_f64(&exif_data, Tag::FocalLength);

    if let Some(field) = exif_data.get_field(Tag::ExposureTime, In::PRIMARY) {
        meta.shutter_speed = Some(field.display_value().to_string());
    }

    if let (Some(lat), Some(lon)) = (
        parse_gps_coord(&exif_data, Tag::GPSLatitude, Tag::GPSLatitudeRef),
        parse_gps_coord(&exif_data, Tag::GPSLongitude, Tag::GPSLongitudeRef),
    ) {
        meta.gps_lat = Some(lat);
        meta.gps_lon = Some(lon);
    }
}

fn get_ascii(exif_data: &exif::Exif, tag: Tag) -> Option<String> {
    let field = exif_data.get_field(tag, In::PRIMARY)?;
    let s = field.display_value().to_string();
    let trimmed = s.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn get_uint(exif_data: &exif::Exif, tag: Tag) -> Option<u32> {
    let field = exif_data.get_field(tag, In::PRIMARY)?;
    field.value.get_uint(0)
}

fn get_rational_f64(exif_data: &exif::Exif, tag: Tag) -> Option<f64> {
    let field = exif_data.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Rational(v) if !v.is_empty() && v[0].denom != 0 => {
            Some((v[0].num as f64) / (v[0].denom as f64))
        }
        _ => None,
    }
}

fn parse_gps_coord(exif_data: &exif::Exif, coord_tag: Tag, ref_tag: Tag) -> Option<f64> {
    let field = exif_data.get_field(coord_tag, In::PRIMARY)?;
    let ref_str = get_ascii(exif_data, ref_tag)?;
    if let Value::Rational(v) = &field.value {
        if v.len() >= 3 && v[0].denom != 0 && v[1].denom != 0 && v[2].denom != 0 {
            let deg = v[0].num as f64 / v[0].denom as f64;
            let min = v[1].num as f64 / v[1].denom as f64;
            let sec = v[2].num as f64 / v[2].denom as f64;
            let mut decimal = deg + min / 60.0 + sec / 3600.0;
            if ref_str.starts_with('S') || ref_str.starts_with('W') {
                decimal = -decimal;
            }
            return Some(decimal);
        }
    }
    None
}

/// Convert EXIF `"YYYY:MM:DD HH:MM:SS"` to `"YYYY-MM-DD HH:MM:SS"`.
fn normalize_exif_datetime(raw: &str) -> String {
    let bytes = raw.as_bytes();
    if bytes.len() >= 10 && bytes[4] == b':' && bytes[7] == b':' {
        let mut s = raw.to_string();
        // Safe because indices 4 and 7 are ASCII ':'
        unsafe {
            let v = s.as_bytes_mut();
            v[4] = b'-';
            v[7] = b'-';
        }
        s
    } else {
        raw.to_string()
    }
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = reader.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_exif_datetime() {
        assert_eq!(
            normalize_exif_datetime("2025:07:14 18:32:05"),
            "2025-07-14 18:32:05"
        );
        assert_eq!(
            normalize_exif_datetime("2025-07-14 18:32:05"),
            "2025-07-14 18:32:05"
        );
    }
}

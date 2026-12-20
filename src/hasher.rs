//! Full-file streaming `xxHash3-128` hasher using a reusable thread-local buffer.
//!
//! Strictly read-only: opens files with `File::open` and allocates zero heap
//! memory per file.

use anyhow::Result;
use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use xxhash_rust::xxh3::Xxh3;

const BUFFER_SIZE: usize = 256 * 1024;

thread_local! {
    static STREAM_BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0u8; BUFFER_SIZE]);
}

/// Compute the full-content `xxHash3-128` digest for `path`.
pub fn hash_file_streaming(path: &Path) -> Result<u128> {
    let mut file = File::open(path)?;
    let mut hasher = Xxh3::new();

    STREAM_BUFFER.with(|buf_cell| -> Result<()> {
        let mut buffer = buf_cell.borrow_mut();
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(())
    })?;

    Ok(hasher.digest128())
}

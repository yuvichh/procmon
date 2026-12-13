//! Looking files up in an image's ISO 9660 file system.

use std::fs::File;

use super::copy::Blocks as _;

const BLOCK: u64 = 2048;
/// Larger than any folder an installer image has near its root.
const FOLDER_LIMIT: u64 = 4 * 1024 * 1024;

/// A file or folder: where its contents are and how long.
#[derive(Debug, Clone, Copy)]
pub struct Record {
    block: u64,
    length: u64,
    pub folder: bool,
}

fn u32_at(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes(
        bytes[at..at + 4].try_into().expect("4 bytes"),
    ))
}

fn record(bytes: &[u8]) -> Record {
    Record {
        block: u32_at(bytes, 2),
        length: u32_at(bytes, 10),
        folder: bytes[25] & 0x02 != 0,
    }
}

/// The file or folder at `path`, given as names from the root. Names are
/// matched the way ISO 9660 stores them: without case, without the `;1`
/// version suffix.
pub fn find(file: &File, path: &[&str]) -> Option<Record> {
    let mut descriptor = [0u8; BLOCK as usize];
    file.read_at(16 * BLOCK, &mut descriptor).ok()?;
    if descriptor[0] != 1 || &descriptor[1..6] != b"CD001" {
        return None;
    }
    let mut current = record(&descriptor[156..190]);
    for name in path {
        if !current.folder {
            return None;
        }
        let entries = read(file, &current, FOLDER_LIMIT)?;
        current = entry(&entries, name)?;
    }
    Some(current)
}

/// The contents of `record`, unless they are longer than `limit`.
pub fn read(file: &File, record: &Record, limit: u64) -> Option<Vec<u8>> {
    if record.length > limit {
        return None;
    }
    let mut bytes = vec![0u8; record.length as usize];
    file.read_at(record.block.checked_mul(BLOCK)?, &mut bytes)
        .ok()?;
    Some(bytes)
}

/// The entry called `name` in a folder's contents.
fn entry(folder: &[u8], name: &str) -> Option<Record> {
    let mut at = 0;
    while at + 34 <= folder.len() {
        let length = usize::from(folder[at]);
        if length == 0 {
            // Entries never cross a block; the rest of this one is padding.
            at = (at / BLOCK as usize + 1) * BLOCK as usize;
            continue;
        }
        let bytes = folder.get(at..at + length)?;
        let stored = bytes.get(33..33 + usize::from(*bytes.get(32)?))?;
        let stored = stored.split(|b| *b == b';').next().unwrap_or(stored);
        let stored = stored.strip_suffix(b".").unwrap_or(stored);
        if stored.eq_ignore_ascii_case(name.as_bytes()) {
            return Some(record(bytes));
        }
        at += length;
    }
    None
}

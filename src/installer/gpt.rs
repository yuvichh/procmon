//! Reading a disk's GUID partition table.

use std::io;

use super::copy::Blocks;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Counted from 1, as firmware and Windows number partitions.
    pub number: u32,
    /// Partition type and unique identifier, in their on-disk byte order.
    pub kind: [u8; 16],
    pub id: [u8; 16],
    /// First and last sector, inclusive.
    pub first: u64,
    pub last: u64,
}

impl Entry {
    pub fn sectors(&self) -> u64 {
        self.last - self.first + 1
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

fn number<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N].try_into().expect("length is N")
}

/// A disk's primary partition table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// The disk's identifier, in its on-disk byte order.
    pub disk: [u8; 16],
    /// The first sector a partition may use.
    pub first: u64,
    pub entries: Vec<Entry>,
}

/// Every partition in the primary table of `disk`, whose sectors are
/// `sector` bytes long.
pub fn entries(disk: &dyn Blocks, sector: u64) -> io::Result<Vec<Entry>> {
    read(disk, sector).map(|table| table.entries)
}

/// The primary table of `disk`, whose sectors are `sector` bytes long.
pub fn read(disk: &dyn Blocks, sector: u64) -> io::Result<Table> {
    let mut header = vec![0u8; sector as usize];
    disk.read_at(sector, &mut header)?;
    if &header[..8] != b"EFI PART" {
        return Err(invalid("no GUID partition table"));
    }
    let table = u64::from_le_bytes(number(&header, 72));
    let count = u32::from_le_bytes(number(&header, 80)) as usize;
    let size = u32::from_le_bytes(number(&header, 84)) as usize;
    if !(1..=1024).contains(&count) || !(128..=1024).contains(&size) {
        return Err(invalid("unexpected partition table size"));
    }
    let mut bytes = vec![0u8; (count * size).next_multiple_of(sector as usize)];
    let offset = table
        .checked_mul(sector)
        .ok_or_else(|| invalid("partition table out of range"))?;
    disk.read_at(offset, &mut bytes)?;
    let entries = bytes
        .chunks_exact(size)
        .take(count)
        .enumerate()
        .filter_map(|(index, entry)| {
            let first = u64::from_le_bytes(number(entry, 32));
            let last = u64::from_le_bytes(number(entry, 40));
            let used = entry[..16].iter().any(|b| *b != 0) && first > 0 && last >= first;
            used.then(|| Entry {
                number: index as u32 + 1,
                kind: number(entry, 0),
                id: number(entry, 16),
                first,
                last,
            })
        })
        .collect();
    Ok(Table {
        disk: number(&header, 56),
        first: u64::from_le_bytes(number(&header, 40)),
        entries,
    })
}

/// `8be4df61-93ca-11d2-aa0d-00e098032b8c`, with or without braces, as the 16
/// bytes a partition table or firmware stores: the first three groups are
/// little-endian.
pub fn guid_bytes(text: &str) -> Option<[u8; 16]> {
    let hex: String = text
        .trim()
        .trim_matches(['{', '}'])
        .chars()
        .filter(|c| *c != '-')
        .collect();
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    bytes[..4].reverse();
    bytes[4..6].reverse();
    bytes[6..8].reverse();
    Some(bytes)
}

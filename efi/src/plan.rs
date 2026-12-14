//! What Procmon, running in Windows, asked to have erased.
//!
//! Windows cannot remove the partitions it is running from, so Procmon leaves
//! this list on its loader partition and the removal happens here, before any
//! operating system starts. The list names one disk and the partitions on it
//! to remove, each by the identifier its table entry carries.

/// First bytes of the file.
pub const MAGIC: &[u8; 16] = b"PROCMON-ERASE-1\n";
/// Where the file is on the loader partition.
pub const PATH: &str = "\\EFI\\PROCMON\\ERASE.PLN";
/// The most partitions one list may name.
pub const LIMIT: usize = 128;
/// The types of the two partitions Procmon keeps: the loader this program
/// starts from and the installer, as a partition table stores them.
pub const KEPT: [[u8; 16]; 2] = [
    [
        0x86, 0xEF, 0xA9, 0x43, 0x9D, 0x0D, 0x96, 0x4B, 0x9A, 0x83, 0x84, 0x11, 0xB8, 0x12, 0x8D,
        0x02,
    ],
    [
        0x60, 0x3B, 0x49, 0xE0, 0xFF, 0x3C, 0x15, 0x40, 0xA6, 0xC9, 0x15, 0x84, 0x52, 0x3E, 0x3C,
        0x09,
    ],
];

/// A list read from the loader partition. Identifiers are in the byte order
/// the partition table stores them in.
pub struct Plan<'a> {
    pub disk: [u8; 16],
    ids: &'a [u8],
}

impl<'a> Plan<'a> {
    /// Reads a list. A file that is cut short, names nothing or carries
    /// anything after its last identifier is refused whole.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < 36 || &bytes[..16] != MAGIC {
            return None;
        }
        let count = u32::from_le_bytes(bytes[32..36].try_into().ok()?) as usize;
        if count == 0 || count > LIMIT || bytes.len() != 36 + count * 16 {
            return None;
        }
        Some(Plan {
            disk: bytes[16..32].try_into().ok()?,
            ids: &bytes[36..],
        })
    }

    /// Whether the list names this partition.
    pub fn names(&self, id: &[u8]) -> bool {
        id.iter().any(|&byte| byte != 0)
            && self.ids.as_chunks::<16>().0.iter().any(|named| named == id)
    }
}

/// Writes a list as `parse` reads it. `None` if it names nothing or too much.
#[cfg(not(target_os = "uefi"))]
pub fn encode(disk: [u8; 16], ids: &[[u8; 16]]) -> Option<Vec<u8>> {
    if ids.is_empty() || ids.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::with_capacity(36 + ids.len() * 16);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&disk);
    bytes.extend_from_slice(&(ids.len() as u32).to_le_bytes());
    for id in ids {
        bytes.extend_from_slice(id);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_back_what_was_written() {
        let bytes = encode([7; 16], &[[1; 16], [2; 16]]).unwrap();
        let plan = Plan::parse(&bytes).unwrap();
        assert_eq!(plan.disk, [7; 16]);
        assert!(plan.names(&[1; 16]) && plan.names(&[2; 16]));
        assert!(!plan.names(&[3; 16]));
    }

    #[test]
    fn never_names_an_empty_table_entry() {
        let bytes = encode([7; 16], &[[0; 16]]).unwrap();
        assert!(!Plan::parse(&bytes).unwrap().names(&[0; 16]));
    }

    #[test]
    fn refuses_damaged_lists() {
        let good = encode([7; 16], &[[1; 16]]).unwrap();
        assert!(Plan::parse(&good[..good.len() - 1]).is_none(), "cut short");
        let mut longer = good.clone();
        longer.push(0);
        assert!(Plan::parse(&longer).is_none(), "trailing bytes");
        let mut other = good.clone();
        other[0] = b'X';
        assert!(Plan::parse(&other).is_none(), "another file");
        assert!(encode([7; 16], &[]).is_none(), "names nothing");
        let mut empty = good;
        empty[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(Plan::parse(&empty[..36]).is_none(), "count of zero");
    }
}

//! Just enough FAT to check that a boot image holds a UEFI loader.

use std::fs::File;

use super::copy::Blocks as _;

/// A FAT12, FAT16 or FAT32 file system starting `base` bytes into a file.
pub struct Volume<'a> {
    file: &'a File,
    base: u64,
    sector: u64,
    cluster: u64,
    /// Offsets from `base` of the first FAT and of cluster 2.
    table: u64,
    data: u64,
    clusters: u64,
    root: Root,
    total: u64,
}

enum Root {
    /// FAT12 and FAT16 keep the root folder in a fixed area.
    Fixed {
        offset: u64,
        entries: u64,
    },
    Cluster(u32),
}

struct Entry {
    name: [u8; 11],
    folder: bool,
    cluster: u32,
    size: u32,
}

/// More clusters than any real boot image folder uses; stops a damaged
/// chain from looping.
const CHAIN_LIMIT: usize = 4096;

impl<'a> Volume<'a> {
    pub fn open(file: &'a File, base: u64) -> Option<Self> {
        let mut boot = [0u8; 512];
        file.read_at(base, &mut boot).ok()?;
        let u16_at = |at: usize| u64::from(u16::from_le_bytes([boot[at], boot[at + 1]]));
        let u32_at = |at: usize| {
            u64::from(u32::from_le_bytes([
                boot[at],
                boot[at + 1],
                boot[at + 2],
                boot[at + 3],
            ]))
        };
        if !matches!(boot[0], 0xEB | 0xE9) || boot[510..] != [0x55, 0xAA] {
            return None;
        }
        let sector = u16_at(11);
        let per_cluster = u64::from(boot[13]);
        let reserved = u16_at(14);
        let tables = u64::from(boot[16]);
        let root_entries = u16_at(17);
        if ![512, 1024, 2048, 4096].contains(&sector)
            || !per_cluster.is_power_of_two()
            || reserved == 0
            || !(1..=2).contains(&tables)
        {
            return None;
        }
        let total = match u16_at(19) {
            0 => u32_at(32),
            small => small,
        };
        let table_sectors = match u16_at(22) {
            0 => u32_at(36),
            small => small,
        };
        let root_sectors = (root_entries * 32).div_ceil(sector);
        let first_data = reserved + tables * table_sectors + root_sectors;
        if table_sectors == 0 || total <= first_data {
            return None;
        }
        let clusters = (total - first_data) / per_cluster;
        let root = if clusters >= 65525 {
            Root::Cluster(u32_at(44) as u32)
        } else {
            Root::Fixed {
                offset: (reserved + tables * table_sectors) * sector,
                entries: root_entries,
            }
        };
        Some(Self {
            file,
            base,
            sector,
            cluster: sector * per_cluster,
            table: reserved * sector,
            data: first_data * sector,
            clusters,
            root,
            total: total * sector,
        })
    }

    /// Bytes the file system spans.
    pub fn size(&self) -> u64 {
        self.total
    }

    /// Whether a non-empty file exists at `path`, given as 8.3 names from
    /// the root: `["EFI", "BOOT", "BOOTX64.EFI"]`.
    pub fn has_file(&self, path: &[&str]) -> bool {
        let Some((file, folders)) = path.split_last() else {
            return false;
        };
        let mut entries = match self.root {
            Root::Fixed { offset, entries } => self.read(offset, entries * 32),
            Root::Cluster(first) => self.chain(first),
        };
        for folder in folders {
            let wanted = short_name(folder);
            let Some(next) = entries
                .as_deref()
                .and_then(|bytes| parse(bytes).find(|e| e.folder && e.name == wanted))
            else {
                return false;
            };
            entries = self.chain(next.cluster);
        }
        let wanted = short_name(file);
        entries
            .as_deref()
            .is_some_and(|bytes| parse(bytes).any(|e| !e.folder && e.size > 0 && e.name == wanted))
    }

    fn read(&self, offset: u64, length: u64) -> Option<Vec<u8>> {
        if offset.checked_add(length)? > self.total + self.sector {
            return None;
        }
        let mut bytes = vec![0u8; length as usize];
        self.file.read_at(self.base + offset, &mut bytes).ok()?;
        Some(bytes)
    }

    /// The contents of the folder starting at cluster `first`.
    fn chain(&self, first: u32) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut cluster = u64::from(first);
        for _ in 0..CHAIN_LIMIT {
            if cluster < 2 || cluster >= self.clusters + 2 {
                break;
            }
            bytes.extend(self.read(self.data + (cluster - 2) * self.cluster, self.cluster)?);
            cluster = self.next(cluster)?;
        }
        Some(bytes)
    }

    /// The cluster after `cluster`; values past the last cluster end a chain.
    fn next(&self, cluster: u64) -> Option<u64> {
        let (offset, width) = match self.clusters {
            0..4085 => (cluster + cluster / 2, 2),
            4085..65525 => (cluster * 2, 2),
            _ => (cluster * 4, 4),
        };
        let bytes = self.read(self.table + offset, width)?;
        Some(match self.clusters {
            0..4085 => {
                let pair = u64::from(u16::from_le_bytes([bytes[0], bytes[1]]));
                if cluster & 1 == 1 {
                    pair >> 4
                } else {
                    pair & 0xFFF
                }
            }
            4085..65525 => u64::from(u16::from_le_bytes([bytes[0], bytes[1]])),
            _ => u64::from(
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & 0x0FFF_FFFF,
            ),
        })
    }
}

/// The short-name entries of a folder, up to its end marker.
fn parse(bytes: &[u8]) -> impl Iterator<Item = Entry> + '_ {
    bytes
        .as_chunks::<32>()
        .0
        .iter()
        .take_while(|entry| entry[0] != 0)
        // Skip deleted entries, long-name pieces and volume labels.
        .filter(|entry| entry[0] != 0xE5 && entry[11] & 0x08 == 0)
        .map(|entry| Entry {
            name: entry[..11].try_into().expect("11 bytes"),
            folder: entry[11] & 0x10 != 0,
            cluster: u32::from(u16::from_le_bytes([entry[20], entry[21]])) << 16
                | u32::from(u16::from_le_bytes([entry[26], entry[27]])),
            size: u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]),
        })
}

/// `BOOTX64.EFI` as a directory stores it: `BOOTX64 EFI`, space padded.
fn short_name(name: &str) -> [u8; 11] {
    let mut short = [b' '; 11];
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    for (slot, byte) in short[..8].iter_mut().zip(stem.bytes()) {
        *slot = byte.to_ascii_uppercase();
    }
    for (slot, byte) in short[8..].iter_mut().zip(extension.bytes()) {
        *slot = byte.to_ascii_uppercase();
    }
    short
}

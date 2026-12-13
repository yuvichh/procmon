//! Just enough FAT to check that a boot image holds a UEFI loader, and to
//! add one small file to a boot image held in memory.

use std::fs::File;

use super::copy::Blocks as _;

/// Where a file system's bytes are read from.
pub trait Bytes {
    /// Fills `buffer` from `offset`; `false` when that is out of reach.
    fn read(&self, offset: u64, buffer: &mut [u8]) -> bool;
}

/// A file system starting some bytes into a file.
pub struct InFile<'a>(pub &'a File, pub u64);

impl Bytes for InFile<'_> {
    fn read(&self, offset: u64, buffer: &mut [u8]) -> bool {
        self.0.read_at(self.1 + offset, buffer).is_ok()
    }
}

impl Bytes for [u8] {
    fn read(&self, offset: u64, buffer: &mut [u8]) -> bool {
        let found = usize::try_from(offset)
            .ok()
            .and_then(|start| self.get(start..start.checked_add(buffer.len())?));
        match found {
            Some(bytes) => {
                buffer.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

/// The layout of a FAT12, FAT16 or FAT32 file system. Offsets are from its
/// first byte.
#[derive(Clone, Copy)]
pub struct Volume {
    sector: u64,
    cluster: u64,
    /// The first file allocation table, how many copies follow one another,
    /// and how long each is.
    table: u64,
    tables: u64,
    table_bytes: u64,
    /// Where cluster 2, the first one, starts.
    data: u64,
    clusters: u64,
    root: Root,
    total: u64,
}

#[derive(Clone, Copy)]
enum Root {
    /// FAT12 and FAT16 keep the root folder in a fixed area.
    Fixed {
        offset: u64,
        entries: u64,
    },
    Cluster(u32),
}

#[derive(Clone, Copy)]
enum Folder {
    Root,
    /// A folder whose contents start at this cluster.
    At(u32),
}

struct Entry {
    folder: bool,
    cluster: u32,
    size: u32,
}

/// More clusters than any real boot image folder uses; stops a damaged
/// chain from looping.
const CHAIN_LIMIT: usize = 4096;

/// Marks the last cluster of a chain, in any of the three table widths.
const LAST: u64 = 0x0FFF_FFFF;

impl Volume {
    pub fn open(source: &(impl Bytes + ?Sized)) -> Option<Self> {
        let mut boot = [0u8; 512];
        if !source.read(0, &mut boot) {
            return None;
        }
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
            sector,
            cluster: sector * per_cluster,
            table: reserved * sector,
            tables,
            table_bytes: table_sectors * sector,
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
    pub fn has_file(&self, source: &(impl Bytes + ?Sized), path: &[&str]) -> bool {
        self.lookup(source, path)
            .is_some_and(|entry| !entry.folder && entry.size > 0)
    }

    /// The contents of the file at `path`.
    #[cfg(test)]
    pub fn file(&self, source: &(impl Bytes + ?Sized), path: &[&str]) -> Option<Vec<u8>> {
        let entry = self.lookup(source, path).filter(|entry| !entry.folder)?;
        let mut bytes = Vec::new();
        for (offset, length) in self.chain(source, entry.cluster)? {
            bytes.extend(self.read(source, offset, length)?);
        }
        bytes.truncate(entry.size as usize);
        Some(bytes)
    }

    fn lookup(&self, source: &(impl Bytes + ?Sized), path: &[&str]) -> Option<Entry> {
        let (last, folders) = path.split_last()?;
        let mut folder = Folder::Root;
        for name in folders {
            let entry = self.find(source, folder, name).filter(|e| e.folder)?;
            folder = Folder::At(entry.cluster);
        }
        self.find(source, folder, last)
    }

    fn read(&self, source: &(impl Bytes + ?Sized), offset: u64, length: u64) -> Option<Vec<u8>> {
        if offset.checked_add(length)? > self.total + self.sector {
            return None;
        }
        let mut bytes = vec![0u8; length as usize];
        source.read(offset, &mut bytes).then_some(bytes)
    }

    /// Where on the volume the contents of `folder` are: `(offset, length)`.
    fn extents(&self, source: &(impl Bytes + ?Sized), folder: Folder) -> Option<Vec<(u64, u64)>> {
        match (folder, self.root) {
            (Folder::Root, Root::Fixed { offset, entries }) => Some(vec![(offset, entries * 32)]),
            (Folder::Root, Root::Cluster(first)) | (Folder::At(first), _) => {
                self.chain(source, first)
            }
        }
    }

    /// The clusters of the chain starting at `first`, as `(offset, length)`.
    fn chain(&self, source: &(impl Bytes + ?Sized), first: u32) -> Option<Vec<(u64, u64)>> {
        let mut found = Vec::new();
        let mut cluster = u64::from(first);
        for _ in 0..CHAIN_LIMIT {
            if cluster < 2 || cluster >= self.clusters + 2 {
                break;
            }
            found.push((self.data + (cluster - 2) * self.cluster, self.cluster));
            cluster = self.next(source, cluster)?;
        }
        Some(found)
    }

    /// Every 32-byte slot of `folder` with its offset, used or not.
    fn slots(
        &self,
        source: &(impl Bytes + ?Sized),
        folder: Folder,
    ) -> Option<Vec<(u64, [u8; 32])>> {
        let mut slots = Vec::new();
        for (offset, length) in self.extents(source, folder)? {
            let bytes = self.read(source, offset, length)?;
            let (entries, _) = bytes.as_chunks::<32>();
            slots.extend((offset..).step_by(32).zip(entries.iter().copied()));
        }
        Some(slots)
    }

    fn find(&self, source: &(impl Bytes + ?Sized), folder: Folder, name: &str) -> Option<Entry> {
        let wanted = short_name(name);
        self.slots(source, folder)?
            .iter()
            .map(|(_, slot)| slot)
            .take_while(|slot| slot[0] != 0)
            // Skip deleted entries, long-name pieces and volume labels.
            .find(|slot| slot[0] != 0xE5 && slot[11] & 0x08 == 0 && slot[..11] == wanted)
            .map(|slot| Entry {
                folder: slot[11] & 0x10 != 0,
                cluster: u32::from(u16::from_le_bytes([slot[20], slot[21]])) << 16
                    | u32::from(u16::from_le_bytes([slot[26], slot[27]])),
                size: u32::from_le_bytes([slot[28], slot[29], slot[30], slot[31]]),
            })
    }

    /// Where the table entry for `cluster` is, and how many bytes it spans.
    fn table_entry(&self, cluster: u64) -> (u64, usize) {
        match self.clusters {
            0..4085 => (cluster + cluster / 2, 2),
            4085..65525 => (cluster * 2, 2),
            _ => (cluster * 4, 4),
        }
    }

    /// The table entry for `cluster`: 0 when free, the next cluster of its
    /// chain, or a value past the last cluster at the end of one.
    fn next(&self, source: &(impl Bytes + ?Sized), cluster: u64) -> Option<u64> {
        let (offset, width) = self.table_entry(cluster);
        let bytes = self.read(source, self.table + offset, width as u64)?;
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

    /// Points `cluster` at `value` in every copy of the table.
    fn set_next(&self, image: &mut [u8], cluster: u64, value: u64) -> Option<()> {
        let (offset, width) = self.table_entry(cluster);
        for copy in 0..self.tables {
            let at = usize::try_from(self.table + copy * self.table_bytes + offset).ok()?;
            let entry = image.get_mut(at..at + width)?;
            match self.clusters {
                0..4085 => {
                    let pair = u16::from_le_bytes([entry[0], entry[1]]);
                    let value = value as u16 & 0xFFF;
                    let pair = if cluster & 1 == 1 {
                        pair & 0x000F | value << 4
                    } else {
                        pair & 0xF000 | value
                    };
                    entry.copy_from_slice(&pair.to_le_bytes());
                }
                4085..65525 => entry.copy_from_slice(&(value as u16).to_le_bytes()),
                _ => entry.copy_from_slice(&(value as u32 & 0x0FFF_FFFF).to_le_bytes()),
            }
        }
        Some(())
    }

    /// Takes a free cluster, zeroed and marked as the end of a chain.
    fn allocate(&self, image: &mut [u8]) -> Option<u32> {
        let cluster = (2..self.clusters + 2).find(|c| self.next(&*image, *c) == Some(0))?;
        self.set_next(image, cluster, LAST)?;
        let at = usize::try_from(self.data + (cluster - 2) * self.cluster).ok()?;
        image.get_mut(at..at + self.cluster as usize)?.fill(0);
        Some(cluster as u32)
    }

    /// Puts `entry` in the first free slot of `folder`, giving the folder
    /// another cluster when it is full.
    fn add_entry(&self, image: &mut [u8], folder: Folder, entry: [u8; 32]) -> Option<()> {
        let slots = self.slots(&*image, folder)?;
        let free = slots.iter().find(|(_, slot)| matches!(slot[0], 0 | 0xE5));
        let at = match (free, folder, self.root) {
            (Some((offset, _)), ..) => *offset,
            // The fixed root folder cannot grow.
            (None, Folder::Root, Root::Fixed { .. }) => return None,
            (None, Folder::Root, Root::Cluster(first)) | (None, Folder::At(first), _) => {
                let (last, _) = *self.chain(&*image, first)?.last()?;
                let added = self.allocate(image)?;
                self.set_next(
                    image,
                    (last - self.data) / self.cluster + 2,
                    u64::from(added),
                )?;
                self.data + u64::from(added - 2) * self.cluster
            }
        };
        let at = usize::try_from(at).ok()?;
        image.get_mut(at..at + 32)?.copy_from_slice(&entry);
        Some(())
    }

    fn make_folder(&self, image: &mut [u8], parent: Folder, name: &str) -> Option<u32> {
        let cluster = self.allocate(image)?;
        let above = match parent {
            Folder::Root => 0,
            Folder::At(cluster) => cluster,
        };
        let at = usize::try_from(self.data + u64::from(cluster - 2) * self.cluster).ok()?;
        let own = image.get_mut(at..at + 64)?;
        own[..32].copy_from_slice(&entry(*b".          ", 0x10, cluster, 0));
        own[32..].copy_from_slice(&entry(*b"..         ", 0x10, above, 0));
        self.add_entry(image, parent, entry(short_name(name), 0x10, cluster, 0))?;
        Some(cluster)
    }
}

/// Adds a file to the FAT file system held in `image`, creating the folders
/// on the way. `path` is 8.3 names from the root. `None` when there is no
/// room or something is already there; the image may then be half changed
/// and must be thrown away.
pub fn add_file(image: &mut [u8], path: &[&str], contents: &[u8]) -> Option<()> {
    let volume = Volume::open(&*image)?;
    let (name, folders) = path.split_last()?;
    let mut folder = Folder::Root;
    for part in folders {
        folder = Folder::At(match volume.find(&*image, folder, part) {
            Some(entry) if entry.folder => entry.cluster,
            Some(_) => return None,
            None => volume.make_folder(image, folder, part)?,
        });
    }
    if volume.find(&*image, folder, name).is_some() {
        return None;
    }
    let mut first = 0;
    let mut previous = None;
    for piece in contents.chunks(volume.cluster as usize) {
        let cluster = volume.allocate(image)?;
        let at = usize::try_from(volume.data + u64::from(cluster - 2) * volume.cluster).ok()?;
        image.get_mut(at..at + piece.len())?.copy_from_slice(piece);
        match previous {
            Some(before) => volume.set_next(image, before, u64::from(cluster))?,
            None => first = cluster,
        }
        previous = Some(u64::from(cluster));
    }
    let size = u32::try_from(contents.len()).ok()?;
    volume.add_entry(image, folder, entry(short_name(name), 0x20, first, size))?;
    if let Root::Cluster(_) = volume.root {
        forget_free_count(image, volume.sector);
    }
    Some(())
}

/// FAT32 keeps a count of free clusters as a hint. It is stale now; the
/// "unknown" value makes readers count for themselves.
fn forget_free_count(image: &mut [u8], sector: u64) {
    let at = usize::from(u16::from_le_bytes([image[48], image[49]])) * sector as usize;
    if let Some(info) = image.get_mut(at..at + 512)
        && info[..4] == *b"RRaA"
        && info[484..488] == *b"rrAa"
    {
        info[488..496].fill(0xFF);
    }
}

/// A directory entry dated 1 January 1980, the earliest FAT can express.
fn entry(name: [u8; 11], attributes: u8, cluster: u32, size: u32) -> [u8; 32] {
    let mut entry = [0u8; 32];
    entry[..11].copy_from_slice(&name);
    entry[11] = attributes;
    for date in [16, 18, 24] {
        entry[date..date + 2].copy_from_slice(&0x0021u16.to_le_bytes());
    }
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..].copy_from_slice(&size.to_le_bytes());
    entry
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

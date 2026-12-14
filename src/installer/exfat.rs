//! An exFAT file system holding one file.
//!
//! An installer that starts from an image kept as a file can install onto
//! the disk the file is on. The file has to sit in a file system both the
//! boot loader and Linux read and that holds more than 4 GB in one file,
//! which leaves exFAT. Windows never sees this one: its partition has a type
//! only Procmon uses.
//!
//! The file is laid out in one piece, so only what comes before it has to be
//! built: the boot sectors, the allocation table and three clusters.

/// Clusters of 32 KiB, which is what formatters choose for a volume this size.
const CLUSTER: u64 = 32 * 1024;
/// The allocation table and the clusters each start on one of these.
const ALIGN: u64 = 1024 * 1024;
/// Sectors in each of the two copies of the boot region.
const BOOT_SECTORS: usize = 12;
/// Marks the last cluster of a chain.
const LAST: u32 = 0xFFFF_FFFF;
/// 1 January 1980, the earliest date the format can express.
const DATE: u32 = 0x0021_0000;

/// A volume laid out for one partition and one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    sector: u64,
    size: u64,
    /// Where the allocation table and cluster 2 start.
    table: u64,
    heap: u64,
    clusters: u64,
    /// Clusters the allocation bitmap takes, from cluster 2. The table that
    /// folds names to capitals and the root folder take one each after it,
    /// and the file follows.
    bitmap: u64,
    name: String,
    length: u64,
    serial: u32,
}

impl Store {
    /// Lays out a volume of `size` bytes on a disk with `sector`-byte
    /// sectors, holding a file called `name` that is `length` bytes long.
    /// `None` when the file does not fit or the name is not plain ASCII.
    pub fn new(size: u64, sector: u64, name: &str, length: u64, serial: u32) -> Option<Self> {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte);
        if ![512, 1024, 2048, 4096].contains(&sector)
            || !size.is_multiple_of(sector)
            || length == 0
            || name.is_empty()
            || name.len() > 60
            || !name.bytes().all(plain)
        {
            return None;
        }
        // The table is sized for the most clusters the volume could have;
        // the clusters then take what is left after it.
        let table = ((size / CLUSTER + 2) * 4).next_multiple_of(ALIGN);
        let heap = ALIGN + table;
        let clusters = size.checked_sub(heap)? / CLUSTER;
        let bitmap = clusters.div_ceil(8).div_ceil(CLUSTER);
        let store = Self {
            sector,
            size,
            table: ALIGN,
            heap,
            clusters,
            bitmap,
            name: name.to_owned(),
            length,
            serial,
        };
        (store.used() <= clusters && clusters < u64::from(u32::MAX) - 10).then_some(store)
    }

    /// The smallest partition, in whole MiB, that holds a file this long.
    pub fn room(length: u64) -> u64 {
        let mut size = length.next_multiple_of(ALIGN) + 2 * ALIGN;
        while Self::new(size, 512, "x", length, 0).is_none() {
            size += ALIGN;
        }
        size
    }

    /// Clusters in use: the bitmap, the capitals table, the root folder and
    /// the file.
    fn used(&self) -> u64 {
        self.bitmap + 2 + self.length.div_ceil(CLUSTER)
    }

    /// The first cluster of the file. Clusters are numbered from 2.
    fn first(&self) -> u64 {
        2 + self.bitmap + 2
    }

    /// Where the file's bytes start, from the start of the volume.
    pub fn file(&self) -> u64 {
        self.heap + (self.first() - 2) * CLUSTER
    }

    /// Everything that comes before the file.
    pub fn head(&self) -> Vec<u8> {
        let mut head = vec![0u8; self.file() as usize];
        let boot = self.boot();
        head[..boot.len()].copy_from_slice(&boot);
        head[boot.len()..2 * boot.len()].copy_from_slice(&boot);

        // Media type, a reserved entry, then one chain per metadata file.
        // The file itself is marked as one piece and has no chain.
        let mut chains = vec![0xFFFF_FFF8, LAST];
        chains.extend((3..2 + self.bitmap as u32).chain([LAST, LAST, LAST]));
        let table = self.table as usize;
        for (index, next) in chains.iter().enumerate() {
            head[table + index * 4..table + index * 4 + 4].copy_from_slice(&next.to_le_bytes());
        }

        let heap = self.heap as usize;
        let used = self.used() as usize;
        head[heap..heap + used / 8].fill(0xFF);
        if !used.is_multiple_of(8) {
            head[heap + used / 8] = (1 << (used % 8)) - 1;
        }
        let capitals = capitals();
        let at = heap + (self.bitmap * CLUSTER) as usize;
        head[at..at + capitals.len()].copy_from_slice(&capitals);
        let root = self.root(&capitals);
        let at = at + CLUSTER as usize;
        head[at..at + root.len()].copy_from_slice(&root);
        head
    }

    /// One copy of the boot region: the boot sector, eight sectors that only
    /// carry a signature, two that are empty, and one of checksums.
    fn boot(&self) -> Vec<u8> {
        let sector = self.sector as usize;
        let mut region = vec![0u8; BOOT_SECTORS * sector];
        region[..11].copy_from_slice(b"\xEB\x76\x90EXFAT   ");
        let sectors = |bytes: u64| ((bytes / self.sector) as u32).to_le_bytes();
        region[72..80].copy_from_slice(&(self.size / self.sector).to_le_bytes());
        region[80..84].copy_from_slice(&sectors(self.table));
        region[84..88].copy_from_slice(&sectors(self.heap - self.table));
        region[88..92].copy_from_slice(&sectors(self.heap));
        region[92..96].copy_from_slice(&(self.clusters as u32).to_le_bytes());
        // The root folder is the last cluster before the file.
        region[96..100].copy_from_slice(&(self.first() as u32 - 1).to_le_bytes());
        region[100..104].copy_from_slice(&self.serial.to_le_bytes());
        // Revision 1.0, then how big sectors and clusters are, as powers of two.
        region[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        region[108] = self.sector.trailing_zeros() as u8;
        region[109] = (CLUSTER / self.sector).trailing_zeros() as u8;
        // One allocation table, a hard disk, and how full the volume is.
        region[110] = 1;
        region[111] = 0x80;
        region[112] = (self.used() * 100 / self.clusters) as u8;
        region[120..510].fill(0xF4);
        region[510..512].copy_from_slice(&[0x55, 0xAA]);
        for extended in 1..=8 {
            let end = (extended + 1) * sector;
            region[end - 4..end].copy_from_slice(&[0, 0, 0x55, 0xAA]);
        }
        // The flags and the fullness may change while mounted, so the
        // checksum leaves them out.
        let covered = region[..11 * sector]
            .iter()
            .enumerate()
            .filter(|(at, _)| ![106, 107, 112].contains(at))
            .map(|(_, byte)| *byte);
        let sum = sum32(covered).to_le_bytes();
        for word in region[11 * sector..].as_chunks_mut::<4>().0 {
            *word = sum;
        }
        region
    }

    /// The root folder: the volume's label, where its bitmap and capitals
    /// table are, and the file.
    fn root(&self, capitals: &[u8]) -> Vec<u8> {
        let mut label = [0u8; 32];
        label[0] = 0x83;
        label[1] = 7;
        for (index, unit) in "PROCMON".encode_utf16().enumerate() {
            label[2 + index * 2..4 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }

        let located = |kind: u8, cluster: u64, length: u64| {
            let mut entry = [0u8; 32];
            entry[0] = kind;
            entry[20..24].copy_from_slice(&(cluster as u32).to_le_bytes());
            entry[24..].copy_from_slice(&length.to_le_bytes());
            entry
        };
        let bitmap = located(0x81, 2, self.clusters.div_ceil(8));
        let mut table = located(0x82, 2 + self.bitmap, capitals.len() as u64);
        table[4..8].copy_from_slice(&sum32(capitals.iter().copied()).to_le_bytes());

        // The file takes three kinds of entry: what it is, where it is, and
        // its name fifteen characters at a time.
        let units: Vec<u16> = self.name.encode_utf16().collect();
        let names = units.chunks(15);
        let mut file = [0u8; 32];
        file[0] = 0x85;
        file[1] = 1 + names.len() as u8;
        // An archive file, created, changed and read at the same moment, UTC.
        file[4] = 0x20;
        for stamp in [8, 12, 16] {
            file[stamp..stamp + 4].copy_from_slice(&DATE.to_le_bytes());
        }
        file[22..25].fill(0x80);

        let mut stream = located(0xC0, self.first(), self.length);
        // Its clusters follow one another, so no chain is kept for them.
        stream[1] = 0x03;
        stream[3] = units.len() as u8;
        let folded = units.iter().flat_map(|unit| {
            (*unit as u8)
                .to_ascii_uppercase()
                .to_le_bytes()
                .into_iter()
                .chain([0])
        });
        stream[4..6].copy_from_slice(&sum16(folded).to_le_bytes());
        stream[8..16].copy_from_slice(&self.length.to_le_bytes());

        let mut set = vec![file, stream];
        for piece in names {
            let mut entry = [0u8; 32];
            entry[0] = 0xC1;
            for (index, unit) in piece.iter().enumerate() {
                entry[2 + index * 2..4 + index * 2].copy_from_slice(&unit.to_le_bytes());
            }
            set.push(entry);
        }
        // The checksum covers the whole set except itself.
        let covered = set
            .iter()
            .flatten()
            .enumerate()
            .filter(|(at, _)| ![2, 3].contains(at))
            .map(|(_, byte)| *byte);
        let sum = sum16(covered).to_le_bytes();
        set[0][2..4].copy_from_slice(&sum);

        let mut root = vec![label, bitmap, table];
        root.extend(set);
        root.concat()
    }
}

/// The table that folds names to capitals, in its compressed form: the
/// letters a to z fold, and everything else is itself.
fn capitals() -> Vec<u8> {
    // 0xFFFF followed by a count stands for that many unchanged characters.
    let mut units = vec![0xFFFF, u16::from(b'a')];
    units.extend(u16::from(b'A')..=u16::from(b'Z'));
    units.extend([0xFFFF, 0xFFFF - u16::from(b'z')]);
    units.into_iter().flat_map(u16::to_le_bytes).collect()
}

/// The format's checksum: rotate right by one bit, add the next byte.
fn sum32(bytes: impl Iterator<Item = u8>) -> u32 {
    bytes.fold(0u32, |sum, byte| {
        sum.rotate_right(1).wrapping_add(u32::from(byte))
    })
}

fn sum16(bytes: impl Iterator<Item = u8>) -> u16 {
    bytes.fold(0u16, |sum, byte| {
        sum.rotate_right(1).wrapping_add(u16::from(byte))
    })
}

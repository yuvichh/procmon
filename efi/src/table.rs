//! The disk's partition table (GPT), checked and edited in memory.
//!
//! A table is a header block and an array of entries, kept twice: at the
//! start of the disk and again at its end. Both carry checksums, so an edit
//! means clearing entries and signing the array and each header again.

/// What a header says, as far as removing partitions needs.
#[derive(Debug, PartialEq)]
pub struct Header {
    /// Bytes of the header its checksum covers.
    pub size: usize,
    /// The block the other copy of the header is in.
    pub other: u64,
    pub disk: [u8; 16],
    /// First block of this copy's entry array.
    pub entries: u64,
    pub count: usize,
    /// Bytes in one entry.
    pub entry: usize,
    entries_crc: u32,
}

impl Header {
    /// Bytes in the whole entry array.
    pub fn array(&self) -> usize {
        self.count * self.entry
    }

    /// Whether `entries` is the array this header signed.
    pub fn signed(&self, entries: &[u8]) -> bool {
        entries.len() == self.array() && crc(&[entries]) == self.entries_crc
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn long(bytes: &[u8], at: usize) -> u64 {
    u64::from(word(bytes, at)) | u64::from(word(bytes, at + 4)) << 32
}

/// Reads a header block. `None` unless it is a GPT header whose own checksum
/// holds and whose numbers are ones this program handles.
pub fn header(block: &[u8]) -> Option<Header> {
    if block.len() < 92 || &block[..8] != b"EFI PART" {
        return None;
    }
    let size = word(block, 12) as usize;
    if !(92..=block.len()).contains(&size) || sign(&block[..size]) != word(block, 16) {
        return None;
    }
    let (count, entry) = (word(block, 80) as usize, word(block, 84) as usize);
    if !(128..=1024).contains(&entry) || entry % 8 != 0 || !(1..=1024).contains(&count) {
        return None;
    }
    let mut disk = [0; 16];
    disk.copy_from_slice(&block[56..72]);
    Some(Header {
        size,
        other: long(block, 32),
        disk,
        entries: long(block, 72),
        count,
        entry,
        entries_crc: word(block, 88),
    })
}

/// How many entries `doomed` picks. Empty entries are never offered to it.
pub fn count(entries: &[u8], entry: usize, doomed: impl Fn(&[u8]) -> bool) -> usize {
    entries
        .chunks_exact(entry)
        .filter(|slot| slot[..16].iter().any(|&byte| byte != 0) && doomed(&slot[16..32]))
        .count()
}

/// How many partitions `known` does not pick, by the type and the
/// identifier it is given. Empty entries are never offered to it.
pub fn strangers(entries: &[u8], entry: usize, known: impl Fn(&[u8], &[u8]) -> bool) -> usize {
    entries
        .chunks_exact(entry)
        .filter(|slot| {
            slot[..16].iter().any(|&byte| byte != 0) && !known(&slot[..16], &slot[16..32])
        })
        .count()
}

/// Clears every entry `doomed` picks, by the identifier it is given.
pub fn remove(entries: &mut [u8], entry: usize, doomed: impl Fn(&[u8]) -> bool) {
    for slot in entries.chunks_exact_mut(entry) {
        if slot[..16].iter().any(|&byte| byte != 0) && doomed(&slot[16..32]) {
            slot.fill(0);
        }
    }
}

/// Signs a header block again for an edited entry array.
pub fn seal(block: &mut [u8], size: usize, entries: &[u8]) {
    block[88..92].copy_from_slice(&crc(&[entries]).to_le_bytes());
    let signature = sign(&block[..size]);
    block[16..20].copy_from_slice(&signature.to_le_bytes());
}

/// A header's checksum: over the header with the checksum field as zero.
fn sign(header: &[u8]) -> u32 {
    crc(&[&header[..16], &[0; 4], &header[20..]])
}

/// CRC-32 as the table uses it, over the parts one after another.
pub fn crc(parts: &[&[u8]]) -> u32 {
    let mut value = !0u32;
    for part in parts {
        for &byte in *part {
            value ^= u32::from(byte);
            for _ in 0..8 {
                value = (value >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(value & 1));
            }
        }
    }
    !value
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 512-byte header block and a four-entry array holding three
    /// partitions, identified 1, 2 and 3.
    fn table() -> (Vec<u8>, Vec<u8>) {
        let mut entries = vec![0u8; 4 * 128];
        for (slot, id) in [(0, 1u8), (1, 2), (3, 3)] {
            entries[slot * 128..slot * 128 + 16].fill(0xA0 + id);
            entries[slot * 128 + 16..slot * 128 + 32].fill(id);
        }
        let mut block = vec![0u8; 512];
        block[..8].copy_from_slice(b"EFI PART");
        block[12..16].copy_from_slice(&92u32.to_le_bytes());
        block[32..40].copy_from_slice(&999u64.to_le_bytes());
        block[56..72].fill(0xD1);
        block[72..80].copy_from_slice(&2u64.to_le_bytes());
        block[80..84].copy_from_slice(&4u32.to_le_bytes());
        block[84..88].copy_from_slice(&128u32.to_le_bytes());
        seal(&mut block, 92, &entries);
        (block, entries)
    }

    #[test]
    fn checksum_matches_the_standard_one() {
        assert_eq!(crc(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn reads_a_header_it_signed() {
        let (block, entries) = table();
        let header = header(&block).unwrap();
        assert_eq!((header.size, header.other, header.entries), (92, 999, 2));
        assert_eq!(
            (header.count, header.entry, header.disk),
            (4, 128, [0xD1; 16])
        );
        assert!(header.signed(&entries));
    }

    #[test]
    fn refuses_a_header_that_was_changed() {
        let (mut block, entries) = table();
        block[40] ^= 1;
        assert!(header(&block).is_none());
        let (block, _) = table();
        let mut other = entries;
        other[200] ^= 1;
        assert!(!header(&block).unwrap().signed(&other));
    }

    #[test]
    fn removes_only_the_named_partitions() {
        let (mut block, mut entries) = table();
        let doomed = |id: &[u8]| id == [1; 16] || id == [3; 16];
        assert_eq!(count(&entries, 128, doomed), 2);
        remove(&mut entries, 128, doomed);
        assert!(entries[..128].iter().all(|&byte| byte == 0));
        assert_eq!(entries[128 + 16..128 + 32], [2; 16]);
        assert!(entries[3 * 128..].iter().all(|&byte| byte == 0));
        assert_eq!(count(&entries, 128, doomed), 0);

        seal(&mut block, 92, &entries);
        let header = header(&block).expect("still a valid header");
        assert!(header.signed(&entries));
    }

    #[test]
    fn counts_partitions_nobody_listed() {
        let (_, entries) = table();
        // Listed by identifier, or Procmon's own by type.
        let known = |kind: &[u8], id: &[u8]| id == [1; 16] || kind == [0xA2; 16];
        assert_eq!(strangers(&entries, 128, known), 1);
        let all = |_: &[u8], id: &[u8]| id != [0; 16];
        assert_eq!(strangers(&entries, 128, all), 0);
        assert_eq!(strangers(&entries, 128, |_, _| false), 3);
    }

    #[test]
    fn never_picks_an_empty_entry() {
        let (_, mut entries) = table();
        let before = entries.clone();
        assert_eq!(count(&entries, 128, |id| id == [0; 16]), 0);
        remove(&mut entries, 128, |id| id == [0; 16]);
        assert_eq!(entries, before);
    }
}

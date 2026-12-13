use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use super::copy::{Blocks, Progress, Stage};
use super::image::{Image, MIB, inspect};
use super::plan::{Plan, room};
use super::{LOADER_TYPE, MEDIA_TYPE, WriteError, boot, gpt, write};
use crate::storage::partitions::Target;

const SECTOR: usize = 512;
const BLOCK: usize = 2048;
/// Where the test images keep their boot image, and how long it is.
const EFI_BLOCK: usize = 20;
const EFI_BYTES: usize = MIB as usize;

/// A file that is deleted when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(bytes: &[u8]) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "procmon-installer-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, bytes).expect("temporary file");
        Self(path)
    }

    fn open(&self) -> File {
        File::options()
            .read(true)
            .write(true)
            .open(&self.0)
            .expect("temporary file")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_file(&self.0).ok();
    }
}

fn put(bytes: &mut [u8], at: usize, data: &[u8]) {
    bytes[at..at + data.len()].copy_from_slice(data);
}

/// A FAT12 file system holding `EFI/BOOT/<loader>`. The BOOT folder spans
/// two clusters with the loader in the second, so finding it means following
/// the cluster chain.
fn boot_image(loader: &str) -> Vec<u8> {
    let mut image = vec![0u8; EFI_BYTES];
    put(&mut image, 0, &[0xEB, 0x3C, 0x90]);
    put(&mut image, 11, &512u16.to_le_bytes());
    image[13] = 1; // sectors per cluster
    put(&mut image, 14, &1u16.to_le_bytes()); // reserved sectors
    image[16] = 2; // FATs
    put(&mut image, 17, &16u16.to_le_bytes()); // root entries: one sector
    put(&mut image, 19, &((EFI_BYTES / SECTOR) as u16).to_le_bytes());
    put(&mut image, 22, &6u16.to_le_bytes()); // sectors per FAT
    put(&mut image, 510, &[0x55, 0xAA]);

    let entry = |name: &[u8; 11], attributes: u8, cluster: u16, size: u32| {
        let mut entry = [0u8; 32];
        entry[..11].copy_from_slice(name);
        entry[11] = attributes;
        entry[26..28].copy_from_slice(&cluster.to_le_bytes());
        entry[28..].copy_from_slice(&size.to_le_bytes());
        entry
    };
    let (stem, extension) = loader.split_once('.').expect("a file name");
    let mut short = [b' '; 11];
    short[..stem.len()].copy_from_slice(stem.as_bytes());
    short[8..8 + extension.len()].copy_from_slice(extension.as_bytes());

    // Clusters: 2 is EFI, 3 then 5 are BOOT, 4 is the loader's contents.
    let fat = SECTOR;
    let root = SECTOR * 13;
    let cluster = |number: usize| SECTOR * (14 + number - 2);
    for copy in 0..2 {
        let table = &mut image[fat + copy * 6 * SECTOR..];
        for (number, value) in [
            (0, 0xFF8u16),
            (1, 0xFFF),
            (2, 0xFFF),
            (3, 5),
            (4, 0xFFF),
            (5, 0xFFF),
        ] {
            let at = number + number / 2;
            let pair = u16::from_le_bytes([table[at], table[at + 1]]);
            let pair = if number % 2 == 1 {
                pair & 0x000F | value << 4
            } else {
                pair & 0xF000 | value
            };
            table[at..at + 2].copy_from_slice(&pair.to_le_bytes());
        }
    }
    put(&mut image, root, &entry(b"NO NAME    ", 0x08, 0, 0));
    put(&mut image, root + 32, &entry(b"EFI        ", 0x10, 2, 0));
    put(&mut image, cluster(2), &entry(b"BOOT       ", 0x10, 3, 0));
    for filler in 0..16 {
        let name = format!("FILLER{filler:02}TXT");
        let name: [u8; 11] = name.as_bytes().try_into().expect("11 bytes");
        put(
            &mut image,
            cluster(3) + filler * 32,
            &entry(&name, 0x20, 0, 0),
        );
    }
    put(&mut image, cluster(5), &entry(&short, 0x20, 4, 4));
    put(&mut image, cluster(4), b"MZ\x90\x00");
    image
}

#[derive(Clone, Copy, PartialEq)]
enum Table {
    /// A partition table entry of the EFI type.
    Mbr,
    Gpt,
    /// Only the CD boot catalog names the boot image.
    Catalog,
    /// Not a hybrid image: nothing in the first sector.
    None,
}

/// An installer image like the ones distributions publish: partition
/// tables in the first blocks, ISO 9660 descriptors from block 16, a boot
/// catalog, the boot image, then the installer's files.
fn installer_image(table: Table, loader: &str) -> Vec<u8> {
    let efi_sector = (EFI_BLOCK * BLOCK / SECTOR) as u32;
    let efi_sectors = (EFI_BYTES / SECTOR) as u32;
    let mut image = vec![0u8; (EFI_BLOCK + 8) * BLOCK + EFI_BYTES];
    for (index, byte) in image.iter_mut().enumerate().skip(EFI_BLOCK * BLOCK) {
        *byte = (index % 251) as u8;
    }
    let partition = |kind: u8, first: u32, count: u32| {
        let mut entry = [0u8; 16];
        entry[4] = kind;
        entry[8..12].copy_from_slice(&first.to_le_bytes());
        entry[12..].copy_from_slice(&count.to_le_bytes());
        entry
    };
    if table != Table::None {
        put(&mut image, 510, &[0x55, 0xAA]);
    }
    match table {
        Table::Mbr => {
            put(&mut image, 446, &partition(0x00, 0, 1));
            put(&mut image, 462, &partition(0xEF, efi_sector, efi_sectors));
        }
        Table::Gpt => {
            put(&mut image, 446, &partition(0xEE, 1, u32::MAX));
            put(&mut image, 512, b"EFI PART");
            put(&mut image, 512 + 72, &2u64.to_le_bytes());
            put(&mut image, 512 + 80, &4u32.to_le_bytes());
            put(&mut image, 512 + 84, &128u32.to_le_bytes());
            let entry = 2 * SECTOR + 128;
            let system = gpt::guid_bytes("c12a7328-f81f-11d2-ba4b-00a0c93ec93b").unwrap();
            put(&mut image, entry, &system);
            put(&mut image, entry + 32, &u64::from(efi_sector).to_le_bytes());
            let last = u64::from(efi_sector + efi_sectors - 1);
            put(&mut image, entry + 40, &last.to_le_bytes());
        }
        Table::Catalog => put(&mut image, 446, &partition(0x17, 0, 1)),
        Table::None => {}
    }
    let descriptor = 16 * BLOCK;
    image[descriptor] = 1;
    put(&mut image, descriptor + 1, b"CD001");
    put(
        &mut image,
        descriptor + 40,
        b"PROCMON TEST                    ",
    );
    let record = 17 * BLOCK;
    put(&mut image, record + 1, b"CD001");
    put(&mut image, record + 7, b"EL TORITO SPECIFICATION");
    put(&mut image, record + 0x47, &19u32.to_le_bytes());
    // Validation entry for PC BIOS, its boot entry, then a UEFI section.
    let catalog = 19 * BLOCK;
    put(&mut image, catalog, &[1, 0]);
    put(&mut image, catalog + 30, &[0x55, 0xAA]);
    put(&mut image, catalog + 32, &[0x88]);
    put(&mut image, catalog + 40, &999u32.to_le_bytes());
    put(&mut image, catalog + 64, &[0x91, 0xEF, 1, 0]);
    put(&mut image, catalog + 96, &[0x88]);
    put(&mut image, catalog + 104, &(EFI_BLOCK as u32).to_le_bytes());
    put(&mut image, EFI_BLOCK * BLOCK, &boot_image(loader));
    image
}

fn inspected(table: Table) -> (Scratch, Image) {
    let file = Scratch::new(&installer_image(table, "BOOTX64.EFI"));
    let image = inspect(&file.0, "BOOTX64.EFI").expect("a usable image");
    (file, image)
}

#[test]
fn finds_the_boot_image_through_each_table() {
    for table in [Table::Mbr, Table::Gpt, Table::Catalog] {
        let (_file, image) = inspected(table);
        assert_eq!(image.label.as_deref(), Some("PROCMON TEST"));
        assert_eq!(image.efi.offset, (EFI_BLOCK * BLOCK) as u64);
        assert_eq!(image.efi.length, EFI_BYTES as u64);
        assert_eq!(image.size, ((EFI_BLOCK + 8) * BLOCK + EFI_BYTES) as u64);
        // One MiB for the loader, the image rounded up to whole MiB.
        assert_eq!(image.partition_sizes(), (MIB, 2 * MIB));
        assert_eq!(image.caution(), None);
    }
    let debian = Image {
        label: Some("Debian 13.8.0 amd64 n".into()),
        ..inspected(Table::Mbr).1
    };
    assert!(debian.caution().is_some());
    let live = Image {
        label: Some("d-live 13.8.0 gn amd64".into()),
        ..debian
    };
    assert_eq!(live.caution(), None);
}

#[test]
fn says_why_an_image_cannot_be_started() {
    let reason = |bytes: &[u8], loader: &str| {
        let file = Scratch::new(bytes);
        inspect(&file.0, loader).expect_err("an unusable image")
    };
    let hybrid = installer_image(Table::Mbr, "BOOTX64.EFI");
    assert!(reason(&hybrid, "BOOTAA64.EFI").contains("EFI/BOOT/BOOTAA64.EFI"));
    assert!(reason(&installer_image(Table::None, "BOOTX64.EFI"), "BOOTX64.EFI").contains("DVD"));
    assert!(reason(&vec![0x5A; 64 * 1024], "BOOTX64.EFI").contains("isn't an installer image"));
    assert!(reason(b"short", "BOOTX64.EFI").contains("too small"));
    let mut packed = vec![0u8; 64 * 1024];
    put(&mut packed, 0, &[0xFD, b'7', b'z', b'X', b'Z', 0]);
    assert!(reason(&packed, "BOOTX64.EFI").contains("compressed"));
    // A boot image that is not a file system is passed over, not trusted.
    let mut broken = hybrid;
    broken[EFI_BLOCK * BLOCK] = 0;
    assert!(reason(&broken, "BOOTX64.EFI").contains("no UEFI loader"));
}

const FILL: u8 = 0xA5;
const LOADER_ID: [u8; 16] = [0x11; 16];
const MEDIA_ID: [u8; 16] = [0x22; 16];
/// First sectors of the test disk's partitions: one that must never be
/// touched, the loader's and the installer's.
const OTHER: u64 = 2048;
const LOADER: u64 = 4096;
const MEDIA: u64 = 8192;

/// A 16 MiB disk filled with a pattern, with three partitions. `kinds` and
/// `media_sectors` let a test build a table the copy must refuse.
fn disk(loader_kind: &str, media_kind: &str, media_sectors: u64) -> Scratch {
    let mut bytes = vec![FILL; 16 * MIB as usize];
    bytes[..34 * SECTOR].fill(0);
    put(&mut bytes, 512, b"EFI PART");
    put(&mut bytes, 512 + 72, &2u64.to_le_bytes());
    put(&mut bytes, 512 + 80, &128u32.to_le_bytes());
    put(&mut bytes, 512 + 84, &128u32.to_le_bytes());
    let mut entry = |index: usize, kind: &str, id: [u8; 16], first: u64, sectors: u64| {
        let at = 2 * SECTOR + index * 128;
        put(&mut bytes, at, &gpt::guid_bytes(kind).unwrap());
        put(&mut bytes, at + 16, &id);
        put(&mut bytes, at + 32, &first.to_le_bytes());
        put(&mut bytes, at + 40, &(first + sectors - 1).to_le_bytes());
    };
    entry(
        0,
        "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7",
        [0x33; 16],
        OTHER,
        2048,
    );
    // The second slot is left empty: partition numbers follow slots.
    entry(2, loader_kind, LOADER_ID, LOADER, 2048);
    entry(3, media_kind, MEDIA_ID, MEDIA, media_sectors);
    Scratch::new(&bytes)
}

#[test]
fn copies_into_its_own_partitions_and_nowhere_else() {
    let (file, image) = inspected(Table::Mbr);
    let source = fs::read(&file.0).unwrap();
    let target = disk(LOADER_TYPE, MEDIA_TYPE, 4096);
    let before = fs::read(&target.0).unwrap();
    let progress = Progress::default();
    let partition = write(&image, &target.open(), 512, LOADER_ID, MEDIA_ID, &progress).unwrap();
    assert_eq!(
        partition,
        boot::Partition {
            number: 3,
            start: LOADER,
            sectors: 2048,
            id: LOADER_ID
        }
    );
    assert_eq!(progress.stage(), Stage::Checking);
    assert_eq!(progress.bytes(), (image.size + MIB, image.size + MIB));

    let after = fs::read(&target.0).unwrap();
    let at = |sector: u64| (sector * 512) as usize;
    assert_eq!(after[at(MEDIA)..at(MEDIA) + source.len()], source[..]);
    assert_eq!(
        after[at(LOADER)..at(LOADER) + EFI_BYTES],
        source[EFI_BLOCK * BLOCK..EFI_BLOCK * BLOCK + EFI_BYTES]
    );
    // Everything before the loader partition and after the copied image is
    // exactly as it was, including the neighbouring partition.
    assert_eq!(after[..at(LOADER)], before[..at(LOADER)]);
    assert_eq!(
        after[at(MEDIA) + source.len()..],
        before[at(MEDIA) + source.len()..]
    );
}

#[test]
fn refuses_a_disk_that_is_not_as_planned() {
    let (_file, image) = inspected(Table::Mbr);
    let basic = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
    for (target, loader_id) in [
        // Partitions of the right identity but not Procmon's types.
        (disk(basic, MEDIA_TYPE, 4096), LOADER_ID),
        (disk(LOADER_TYPE, basic, 4096), LOADER_ID),
        // Too small for the image.
        (disk(LOADER_TYPE, MEDIA_TYPE, 2048), LOADER_ID),
        // An identifier the disk does not have.
        (disk(LOADER_TYPE, MEDIA_TYPE, 4096), [0x44; 16]),
    ] {
        let before = fs::read(&target.0).unwrap();
        let result = write(
            &image,
            &target.open(),
            512,
            loader_id,
            MEDIA_ID,
            &Progress::default(),
        );
        assert!(matches!(result, Err(WriteError::Layout(_))));
        assert_eq!(fs::read(&target.0).unwrap(), before);
    }
    // A disk with no partition table at all.
    let blank = Scratch::new(&vec![0u8; MIB as usize]);
    let result = write(
        &image,
        &blank.open(),
        512,
        LOADER_ID,
        MEDIA_ID,
        &Progress::default(),
    );
    assert!(matches!(result, Err(WriteError::Layout(_))));
}

/// A disk that stores one byte wrong.
struct Faulty(File);

impl Blocks for Faulty {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut data = data.to_vec();
        if offset == MEDIA * 512 + 5 * MIB {
            data[100] ^= 1;
        }
        self.0.write_at(offset, &data)
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn notices_a_bad_copy_and_stops_when_cancelled() {
    // Large enough that the copy takes more than one piece.
    let mut bytes = installer_image(Table::Mbr, "BOOTX64.EFI");
    bytes.resize(6 * MIB as usize, 0x3C);
    let file = Scratch::new(&bytes);
    let image = inspect(&file.0, "BOOTX64.EFI").unwrap();
    let target = disk(LOADER_TYPE, MEDIA_TYPE, 6 * 2048);
    let faulty = Faulty(target.open());
    let result = write(
        &image,
        &faulty,
        512,
        LOADER_ID,
        MEDIA_ID,
        &Progress::default(),
    );
    assert!(matches!(result, Err(WriteError::Mismatch)));

    let target = disk(LOADER_TYPE, MEDIA_TYPE, 6 * 2048);
    let before = fs::read(&target.0).unwrap();
    let progress = Progress::default();
    progress.cancel();
    let result = write(&image, &target.open(), 512, LOADER_ID, MEDIA_ID, &progress);
    assert!(matches!(result, Err(WriteError::Cancelled)));
    assert!(progress.is_cancelled());
    assert_eq!(fs::read(&target.0).unwrap(), before);
}

#[test]
fn reads_partition_tables_with_large_sectors() {
    // The same table on a disk with 4096-byte sectors sits at other offsets.
    let mut bytes = vec![0u8; 64 * 4096];
    put(&mut bytes, 4096, b"EFI PART");
    put(&mut bytes, 4096 + 72, &2u64.to_le_bytes());
    put(&mut bytes, 4096 + 80, &128u32.to_le_bytes());
    put(&mut bytes, 4096 + 84, &128u32.to_le_bytes());
    let at = 2 * 4096 + 5 * 128;
    put(&mut bytes, at, &gpt::guid_bytes(LOADER_TYPE).unwrap());
    put(&mut bytes, at + 16, &LOADER_ID);
    put(&mut bytes, at + 32, &40u64.to_le_bytes());
    put(&mut bytes, at + 40, &47u64.to_le_bytes());
    let file = Scratch::new(&bytes);
    let entries = gpt::entries(&file.open(), 4096).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((entries[0].number, entries[0].sectors()), (6, 8));
    assert!(gpt::entries(&file.open(), 512).is_err());
}

#[test]
fn writes_identifiers_the_way_disks_store_them() {
    assert_eq!(
        gpt::guid_bytes("{C12A7328-F81F-11D2-BA4B-00A0C93EC93B}"),
        Some([
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B
        ])
    );
    assert_eq!(gpt::guid_bytes("c12a7328"), None);
    assert_eq!(
        gpt::guid_bytes("z12a7328-f81f-11d2-ba4b-00a0c93ec93b"),
        None
    );
}

#[test]
fn builds_the_boot_entry_firmware_expects() {
    let partition = boot::Partition {
        number: 5,
        start: 0x0123_4567,
        sectors: 0x2000,
        id: gpt::guid_bytes("a1b2c3d4-e5f6-0718-293a-4b5c6d7e8f90").unwrap(),
    };
    let option = boot::load_option(&partition, "BOOTX64.EFI");
    let utf16 = |text: &str| -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    };
    let mut expected = vec![
        1, 0, 0, 0, // active
        94, 0, // bytes of device path
    ];
    expected.extend(utf16("Procmon installer"));
    expected.extend([
        0x04, 0x01, 42, 0, // hard drive
        5, 0, 0, 0, // partition number
        0x67, 0x45, 0x23, 0x01, 0, 0, 0, 0, // first sector
        0x00, 0x20, 0, 0, 0, 0, 0, 0, // sectors
        0xD4, 0xC3, 0xB2, 0xA1, 0xF6, 0xE5, 0x18, 0x07, 0x29, 0x3A, 0x4B, 0x5C, 0x6D, 0x7E, 0x8F,
        0x90, // partition identifier
        2, 2, // GPT, identified by GUID
        0x04, 0x04, 48, 0, // file path
    ]);
    expected.extend(utf16(r"\EFI\BOOT\BOOTX64.EFI"));
    expected.extend([0x7F, 0xFF, 4, 0]);
    assert_eq!(option, expected);

    assert!(boot::is_ours(&option));
    let mut windows = option.clone();
    windows[6] = b'W';
    assert!(!boot::is_ours(&windows));
    assert!(!boot::is_ours(&[1, 0]));

    // Last in the order, once, and gone again afterwards.
    let order = [0, 0, 3, 0];
    assert_eq!(boot::order_with(&order, 7), [0, 0, 3, 0, 7, 0]);
    assert_eq!(boot::order_with(&[0, 0, 7, 0, 3, 0], 7), [0, 0, 3, 0, 7, 0]);
    assert_eq!(boot::order_without(&[0, 0, 7, 0, 3, 0], 7), order);
}

fn target(volume: &str, max: u64) -> Target {
    serde_json::from_str(&format!(
        r#"{{"disk":0,"guid":"d","partition":"p","offset":1048576,"original":{},"name":"SSD","volume":"{volume}","max":{max}}}"#,
        max * 2
    ))
    .unwrap()
}

#[test]
fn plans_room_for_the_installer_and_the_new_system() {
    let (_file, image) = inspected(Table::Mbr);
    const GIB: u64 = 1024 * MIB;
    // The image takes 3 MiB and one more is lost to alignment.
    let volume = target("C", 10 * GIB + 4 * MIB);
    assert_eq!(room(&image, &volume), 10);
    assert_eq!(room(&image, &target("C", 10 * GIB + 4 * MIB - 1)), 9);
    for invalid in ["", "0", "11", "1.5", "-1", "ten"] {
        assert!(Plan::new(&image, &volume, invalid).is_err());
    }
    let plan = Plan::new(&image, &volume, " 10 ").unwrap();
    assert_eq!(plan.bytes(), 10 * GIB + 4 * MIB);
    assert!(
        plan.summary()
            .starts_with("Shrink C: on Disk 0 (SSD) by 10.0 GB")
    );
    assert!(plan.summary().contains("leave 10 GB unallocated"));

    let free = target("", 2 * GIB);
    let plan = Plan::new(&image, &free, "1").unwrap();
    assert!(plan.summary().contains("unallocated space on Disk 0 (SSD)"));
    let cramped = Plan::new(&image, &target("", 3 * MIB), "1").err().unwrap();
    assert!(cramped.contains("no room"));
}

/// Writes the small installer image these tests use to
/// `PROCMON_LAB_FIXTURE`, for tests that need one on a real disk.
#[test]
#[ignore = "writes a file where PROCMON_LAB_FIXTURE says"]
fn lab_writes_a_fixture() {
    let path = std::env::var("PROCMON_LAB_FIXTURE").expect("PROCMON_LAB_FIXTURE");
    let loader = std::env::var("PROCMON_LAB_LOADER").unwrap_or_else(|_| "BOOTX64.EFI".into());
    fs::write(path, installer_image(Table::Gpt, &loader)).expect("the fixture");
}

/// Copies a real installer image into a real disk or disk image whose
/// partitions of Procmon's types already exist, then prints the boot entry:
///
/// `PROCMON_LAB_IMAGE=x.iso PROCMON_LAB_DISK=disk.img cargo test lab -- --ignored --nocapture`
///
/// Without `PROCMON_LAB_DISK` it only reports what it found in the image.
#[test]
#[ignore = "needs an installer image and a prepared disk"]
fn lab_copies_a_real_image() {
    let path = std::env::var("PROCMON_LAB_IMAGE").expect("PROCMON_LAB_IMAGE");
    let loader = std::env::var("PROCMON_LAB_LOADER").unwrap_or_else(|_| "BOOTX64.EFI".into());
    let image = inspect(path.as_ref(), &loader).expect("a usable image");
    println!(
        "{}: label {:?}, {} bytes, boot image at {} for {} bytes",
        image.file_name(),
        image.label,
        image.size,
        image.efi.offset,
        image.efi.length
    );
    let Ok(target) = std::env::var("PROCMON_LAB_DISK") else {
        return;
    };
    let sector = std::env::var("PROCMON_LAB_SECTOR").map_or(512, |s| s.parse().unwrap());
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&target)
        .expect("the disk");
    let entries = gpt::entries(&disk, sector).expect("a partition table");
    let of_kind = |kind: &str| {
        let kind = gpt::guid_bytes(kind);
        entries
            .iter()
            .find(|entry| Some(entry.kind) == kind)
            .unwrap_or_else(|| panic!("no partition of type {kind:?}"))
            .id
    };
    let progress = Progress::default();
    let partition = write(
        &image,
        &disk,
        sector,
        of_kind(LOADER_TYPE),
        of_kind(MEDIA_TYPE),
        &progress,
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let hex: String = boot::load_option(&partition, &loader)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!("loader partition {partition:?}");
    println!("boot entry {hex}");
}

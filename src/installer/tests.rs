use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use super::copy::{Blocks, Progress, Stage};
use super::exfat::Store;
use super::image::{Image, MIB, inspect};
use super::plan::{Plan, room};
use super::whole::{self, Chance, Release};
use super::{LOADER_TYPE, MEDIA_TYPE, WriteError, boot, erase, fat, gpt, write};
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
    live_image(table, loader, None)
}

/// The menu an Ubuntu image carries, and what Procmon makes of it.
const UBUNTU_MENU: &str = "set timeout=30\nmenuentry \"Try or Install Ubuntu\" {\n\tlinux\t/casper/vmlinuz  --- quiet splash\n\tinitrd\t/casper/initrd\n}\nmenuentry \"Old style\" {\n    linux /casper/vmlinuz boot=casper quiet\n}\nmenuentry 'UEFI Firmware Settings' {\n\tfwsetup\n}\n";
const PROCMON_MENU: &str = "search --no-floppy --set=root --label 'PROCMON TEST'\nset prefix=($root)/boot/grub\nset timeout=30\nmenuentry \"Try or Install Ubuntu\" {\n\tlinux\t/casper/vmlinuz  nopersistent --- quiet splash\n\tinitrd\t/casper/initrd\n}\nmenuentry \"Old style\" {\n    linux /casper/vmlinuz boot=casper quiet nopersistent\n}\nmenuentry 'UEFI Firmware Settings' {\n\tfwsetup\n}\n";

/// One ISO 9660 directory entry.
fn iso_entry(name: &[u8], block: u32, length: u32, folder: bool) -> Vec<u8> {
    let mut entry = vec![0u8; (33 + name.len()).next_multiple_of(2)];
    entry[0] = entry.len() as u8;
    entry[2..6].copy_from_slice(&block.to_le_bytes());
    entry[10..14].copy_from_slice(&length.to_le_bytes());
    entry[25] = if folder { 2 } else { 0 };
    entry[32] = name.len() as u8;
    entry[33..33 + name.len()].copy_from_slice(name);
    entry
}

/// An installer image; with `menu`, one that has a `casper` folder and
/// that GRUB menu in `boot/grub/grub.cfg`, as Ubuntu's images do.
fn live_image(table: Table, loader: &str, menu: Option<&str>) -> Vec<u8> {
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
    if let Some(menu) = menu {
        // Folders in the blocks after the boot image: the root, boot,
        // boot/grub and casper, then the menu itself.
        let first = (EFI_BLOCK + EFI_BYTES / BLOCK) as u32;
        let (root, boot, grub, casper, file) = (first, first + 1, first + 2, first + 3, first + 4);
        image[first as usize * BLOCK..].fill(0);
        let folder = |own: u32, above: u32, entries: &[Vec<u8>]| {
            let mut bytes = iso_entry(&[0], own, BLOCK as u32, true);
            bytes.extend(iso_entry(&[1], above, BLOCK as u32, true));
            bytes.extend(entries.concat());
            bytes
        };
        let size = BLOCK as u32;
        put(
            &mut image,
            descriptor + 156,
            &iso_entry(&[0], root, size, true)[..34],
        );
        let entries = [
            iso_entry(b"BOOT", boot, size, true),
            iso_entry(b"CASPER", casper, size, true),
        ];
        put(
            &mut image,
            root as usize * BLOCK,
            &folder(root, root, &entries),
        );
        let entries = [iso_entry(b"GRUB", grub, size, true)];
        put(
            &mut image,
            boot as usize * BLOCK,
            &folder(boot, root, &entries),
        );
        let entries = [iso_entry(b"GRUB.CFG;1", file, menu.len() as u32, false)];
        put(
            &mut image,
            grub as usize * BLOCK,
            &folder(grub, boot, &entries),
        );
        put(
            &mut image,
            casper as usize * BLOCK,
            &folder(casper, root, &[]),
        );
        put(&mut image, file as usize * BLOCK, menu.as_bytes());
    }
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

#[test]
fn gives_ubuntu_style_images_a_menu_that_keeps_free_space() {
    let file = Scratch::new(&live_image(Table::Gpt, "BOOTX64.EFI", Some(UBUNTU_MENU)));
    let image = inspect(&file.0, "BOOTX64.EFI").unwrap();
    assert_eq!(image.caution(), None);
    let loader = image.loader.clone().expect("a boot image with a menu");
    assert_eq!(loader.len() as u64, image.efi.length);
    let volume = fat::Volume::open(&loader[..]).unwrap();
    let menu = volume.file(&loader[..], &["BOOT", "GRUB", "GRUB.CFG"]);
    assert_eq!(menu.as_deref(), Some(PROCMON_MENU.as_bytes()));
    // The loader itself is still there, and nothing else changed size.
    assert_eq!(
        volume
            .file(&loader[..], &["EFI", "BOOT", "BOOTX64.EFI"])
            .as_deref(),
        Some(&b"MZ\x90\x00"[..])
    );

    // That boot image, not the one in the file, is what reaches the disk.
    let target = disk(LOADER_TYPE, MEDIA_TYPE, 4096);
    write(
        &image,
        &target.open(),
        512,
        LOADER_ID,
        MEDIA_ID,
        &Progress::default(),
    )
    .unwrap();
    let after = fs::read(&target.0).unwrap();
    let start = (LOADER * 512) as usize;
    assert_eq!(after[start..start + loader.len()], loader[..]);

    // A menu that never starts the live system gives nothing to change, so
    // the person is told what the live system will do.
    let plain = "menuentry 'Memory test' {\n\tlinux /boot/memtest\n}\n";
    let file = Scratch::new(&live_image(Table::Gpt, "BOOTX64.EFI", Some(plain)));
    let image = inspect(&file.0, "BOOTX64.EFI").unwrap();
    assert_eq!(image.loader, None);
    assert!(image.caution().unwrap().contains("partition of its own"));
}

/// An empty FAT file system of `sectors` 512-byte sectors, one per cluster:
/// FAT12, FAT16 or FAT32 by how many clusters that makes.
fn blank_fat(sectors: u32) -> Vec<u8> {
    let mut image = vec![0u8; sectors as usize * SECTOR];
    let wide = sectors >= 70_000;
    let (reserved, root_entries) = if wide { (32u32, 0u32) } else { (1, 32) };
    let width = if wide {
        4
    } else if sectors >= 5000 {
        2
    } else {
        3
    };
    // Twice the entries' bytes for FAT12, which packs two in three bytes.
    let table_sectors = (sectors * width)
        .div_ceil(if width == 3 { 2 } else { 1 })
        .div_ceil(512)
        + 1;
    put(&mut image, 0, &[0xEB, 0x3C, 0x90]);
    put(&mut image, 11, &512u16.to_le_bytes());
    image[13] = 1;
    put(&mut image, 14, &(reserved as u16).to_le_bytes());
    image[16] = 2;
    put(&mut image, 17, &(root_entries as u16).to_le_bytes());
    put(&mut image, 32, &sectors.to_le_bytes());
    put(&mut image, 510, &[0x55, 0xAA]);
    let table = reserved as usize * SECTOR;
    for copy in 0..2 {
        let at = table + copy * table_sectors as usize * SECTOR;
        if wide {
            // Media, end-of-chain, and the root folder's one cluster.
            put(
                &mut image,
                at,
                &[
                    0xF8, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F,
                ],
            );
        } else if width == 2 {
            put(&mut image, at, &[0xF8, 0xFF, 0xFF, 0xFF]);
        } else {
            put(&mut image, at, &[0xF8, 0xFF, 0xFF]);
        }
    }
    if wide {
        put(&mut image, 36, &table_sectors.to_le_bytes());
        put(&mut image, 44, &2u32.to_le_bytes());
        put(&mut image, 48, &1u16.to_le_bytes());
        put(&mut image, SECTOR, b"RRaA");
        put(&mut image, SECTOR + 484, b"rrAa");
        put(&mut image, SECTOR + 488, &12345u32.to_le_bytes());
    } else {
        put(&mut image, 22, &(table_sectors as u16).to_le_bytes());
    }
    image
}

#[test]
fn adds_files_to_every_kind_of_fat() {
    // FAT12, FAT16 and FAT32.
    for sectors in [4000, 20_000, 80_000] {
        let mut image = blank_fat(sectors);
        let long: Vec<u8> = (0..3000u32).map(|n| (n % 251) as u8).collect();
        fat::add_file(&mut image, &["EFI", "BOOT", "BOOTX64.EFI"], b"MZ").unwrap();
        fat::add_file(&mut image, &["BOOT", "GRUB", "GRUB.CFG"], &long).unwrap();
        // More entries than one cluster of a folder holds.
        for number in 0..40 {
            let name = format!("FILE{number}.TXT");
            fat::add_file(&mut image, &["BOOT", "GRUB", &name], name.as_bytes()).unwrap();
        }
        let volume = fat::Volume::open(&image[..]).unwrap();
        let read = |path: &[&str]| volume.file(&image[..], path);
        assert_eq!(
            read(&["EFI", "BOOT", "BOOTX64.EFI"]).as_deref(),
            Some(&b"MZ"[..])
        );
        assert_eq!(read(&["BOOT", "GRUB", "GRUB.CFG"]), Some(long.clone()));
        assert_eq!(
            read(&["BOOT", "GRUB", "FILE39.TXT"]).as_deref(),
            Some(&b"FILE39.TXT"[..])
        );
        assert!(volume.has_file(&image[..], &["boot", "grub", "grub.cfg"]));
        assert!(!volume.has_file(&image[..], &["BOOT", "GRUB", "MISSING.CFG"]));
        // Both copies of the allocation table agree.
        let reserved = u16::from_le_bytes([image[14], image[15]]) as usize * SECTOR;
        let length = match u16::from_le_bytes([image[22], image[23]]) {
            0 => u32::from_le_bytes(image[36..40].try_into().unwrap()) as usize,
            small => small as usize,
        } * SECTOR;
        assert_eq!(
            image[reserved..reserved + length],
            image[reserved + length..reserved + 2 * length]
        );
        if sectors == 80_000 {
            // The stale free-cluster hint was withdrawn.
            assert_eq!(image[SECTOR + 488..SECTOR + 492], [0xFF; 4]);
        }
        // What is already there is left alone, and so is a file in the way.
        assert!(fat::add_file(&mut image.clone(), &["BOOT", "GRUB", "GRUB.CFG"], b"x").is_none());
        assert!(
            fat::add_file(&mut image.clone(), &["BOOT", "GRUB", "GRUB.CFG", "A"], b"x").is_none()
        );
    }
    // No room: a file larger than the file system.
    let mut image = blank_fat(4000);
    assert!(fat::add_file(&mut image, &["BIG.BIN"], &vec![1u8; 4000 * SECTOR]).is_none());
    // And a full fixed root folder.
    let mut image = blank_fat(4000);
    for number in 0..32 {
        fat::add_file(&mut image, &[&format!("ROOT{number}")], b"").unwrap();
    }
    assert!(fat::add_file(&mut image, &["ONE.TOO"], b"").is_none());
}

#[test]
fn stores_names_too_long_for_a_short_one() {
    for sectors in [4000, 20_000, 80_000] {
        let mut image = blank_fat(sectors);
        let answers = "user_configuration.json";
        let other = "user_credentials.json";
        fat::add_file(&mut image, &[answers], b"{}").unwrap();
        fat::add_file(&mut image, &[other], b"[]").unwrap();
        fat::add_file(&mut image, &["defer-provisioning"], b"").unwrap();
        fat::add_file(&mut image, &["boot", "2026-12-02-14-42-47-00.uuid"], b"").unwrap();
        fat::add_file(&mut image, &["boot", "grub", "grub.cfg"], b"menu").unwrap();
        let volume = fat::Volume::open(&image[..]).unwrap();
        let read = |path: &[&str]| volume.file(&image[..], path);
        assert_eq!(read(&[answers]).as_deref(), Some(&b"{}"[..]));
        assert_eq!(read(&[other]).as_deref(), Some(&b"[]"[..]));
        assert_eq!(read(&["DEFER-PROVISIONING"]).as_deref(), Some(&b""[..]));
        assert_eq!(
            read(&["BOOT", "2026-12-02-14-42-47-00.UUID"]).as_deref(),
            Some(&b""[..])
        );
        assert_eq!(
            read(&["BOOT", "GRUB", "GRUB.CFG"]).as_deref(),
            Some(&b"menu"[..])
        );
        // Each long name got a short one of its own, and neither answers to
        // a name that merely starts the same.
        assert_eq!(read(&["USER_C~1.JSO"]).as_deref(), Some(&b"{}"[..]));
        assert_eq!(read(&["USER_C~2.JSO"]).as_deref(), Some(&b"[]"[..]));
        assert!(read(&["user_configuration.jso"]).is_none());
        assert!(read(&["user_con.jso"]).is_none());
        assert!(fat::add_file(&mut image.clone(), &[answers], b"again").is_none());
    }
}

#[test]
fn names_a_file_system() {
    for sectors in [4000, 20_000, 80_000] {
        let mut image = blank_fat(sectors);
        // One with the label in its boot sector, as formatters leave it.
        let mark = if sectors == 80_000 { 66 } else { 38 };
        image[mark] = 0x29;
        put(&mut image, mark + 5, b"ARCHISO_EFI");
        fat::add_file(&mut image, &["FIRST.TXT"], b"1").unwrap();
        let labels = |image: &[u8]| {
            let root = if sectors == 80_000 {
                // Cluster 2, after the reserved sectors and both tables.
                let tables = u32::from_le_bytes(image[36..40].try_into().unwrap()) as usize;
                (32 + 2 * tables) * SECTOR
            } else {
                let tables = u16::from_le_bytes([image[22], image[23]]) as usize;
                (1 + 2 * tables) * SECTOR
            };
            image[root..root + 16 * 32]
                .as_chunks::<32>()
                .0
                .iter()
                .filter(|slot| slot[0] != 0 && slot[11] == 0x08)
                .map(|slot| slot[..11].to_vec())
                .collect::<Vec<_>>()
        };
        assert!(labels(&image).is_empty());
        fat::set_label(&mut image, "cidata").unwrap();
        assert_eq!(labels(&image), [b"CIDATA     ".to_vec()]);
        assert_eq!(&image[mark + 5..mark + 16], b"CIDATA     ");
        // A second label replaces the first.
        fat::set_label(&mut image, "OTHER").unwrap();
        assert_eq!(labels(&image), [b"OTHER      ".to_vec()]);
        assert!(fat::set_label(&mut image, "far too long a label").is_none());
        let volume = fat::Volume::open(&image[..]).unwrap();
        assert!(volume.has_file(&image[..], &["FIRST.TXT"]));
        assert!(!volume.has_file(&image[..], &["OTHER"]));
    }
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
    let option = boot::load_option(&partition, &boot::loader_path("BOOTX64.EFI"));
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

/// A place on an NVMe disk to keep an installer: the volume `letter`, or
/// unallocated space, ending `end` bytes into the disk.
fn place(disk: u32, letter: &str, max: u64, end: u64) -> Target {
    serde_json::from_value(serde_json::json!({
        "disk": disk, "guid": "d", "partition": "p", "offset": MIB, "original": end - MIB,
        "name": "SSD", "volume": letter, "max": max, "end": end,
        "bus": "NVMe", "nvme": 1, "sector": 512, "letters": "CD",
    }))
    .unwrap()
}

#[test]
fn plans_an_install_over_the_whole_disk() {
    let (file, mut image) = inspected(Table::Mbr);
    const GIB: u64 = 1024 * MIB;
    let volume = place(0, "C", 100 * GIB, 400 * GIB);
    // Only an image Procmon was tried with.
    assert!(Plan::whole(&image, &volume).is_err());
    assert!(image.installs_beside());
    image.release = Some(fixture_release(&fs::read(&file.0).unwrap()));
    assert!(!image.installs_beside());

    let plan = Plan::whole(&image, &volume).unwrap();
    assert_eq!(plan.release().unwrap().name, "Fixture 1.0");
    // The boot image, the file system that holds the image, and one MiB
    // lost to alignment. None of it is room for the new system.
    let (loader, media) = image.store_sizes();
    assert_eq!(plan.bytes(), loader + media + MIB);
    assert!(plan.bytes() < 8 * MIB);
    assert_eq!(
        plan.summary(),
        "Erase Disk 0 (SSD) and install Fixture 1.0 on it?"
    );
    let detail = plan.detail();
    assert!(detail.contains("shrinks C: by"), "{detail}");
    assert!(detail.contains("Nothing is erased yet"));
    assert!(detail.contains("everything on Disk 0 is deleted for good, including C: and D:"));
    assert_eq!(plan.action(), "Copy installer");
    let beside = Plan::new(&image, &volume, "1").unwrap();
    assert!(beside.release().is_none());
    assert!(beside.detail().contains("BitLocker"));
    assert_eq!(beside.action(), "Add installer");

    // No room for the installer, or too little before it for a system.
    let full = Plan::whole(&image, &place(0, "C", 2 * MIB, 400 * GIB));
    assert!(full.err().unwrap().contains("no room for the installer"));
    let early = Plan::whole(&image, &place(0, "C", 100 * GIB, 30 * GIB));
    assert!(
        early
            .err()
            .unwrap()
            .contains("too little room before the end of C:")
    );
    // Not the computer's one NVMe drive.
    let mut sata = serde_json::to_value(serde_json::json!({
        "disk": 0, "guid": "d", "partition": "p", "offset": MIB, "original": GIB,
        "name": "SSD", "volume": "C", "max": 100 * GIB, "end": 400 * GIB,
        "bus": "SATA", "nvme": 0, "sector": 512, "letters": "C",
    }))
    .unwrap();
    let target: Target = serde_json::from_value(sata.take()).unwrap();
    assert!(Plan::whole(&image, &target).err().unwrap().contains("NVMe"));

    // Of several places on a disk, the one furthest along it is used, and
    // places on other disks are not considered.
    let targets = [
        place(0, "C", 100 * GIB, 200 * GIB),
        place(0, "", 50 * GIB, 300 * GIB),
        place(0, "D", 2 * MIB, 400 * GIB),
        place(1, "E", 100 * GIB, 900 * GIB),
    ];
    let chosen = Plan::whole_on(&image, &targets, 0).unwrap();
    assert_eq!(chosen.target.end(), 300 * GIB);
    assert!(chosen.detail().contains("into the unallocated space"));
    assert!(
        Plan::whole_on(&image, &targets[2..3], 0)
            .err()
            .unwrap()
            .contains("no room")
    );
    assert!(Plan::whole_on(&image, &targets, 7).is_err());
}

/// The checksums exFAT uses, written out again so the tests do not trust
/// the code they check.
fn rotate_sum(bytes: impl Iterator<Item = u8>, bits: u32) -> u32 {
    bytes.fold(0u32, |sum, byte| {
        let turned = if bits == 16 {
            u32::from((sum as u16).rotate_right(1))
        } else {
            sum.rotate_right(1)
        };
        let sum = turned.wrapping_add(u32::from(byte));
        if bits == 16 { sum & 0xFFFF } else { sum }
    })
}

/// What a reader finds in an exFAT volume held in memory up to its file:
/// the file's name, where its bytes start and how long it is. Panics on
/// anything a careful reader would refuse.
fn read_store(head: &[u8], size: u64, serial: u32) -> (String, u64, u64) {
    let u32_at = |at: usize| u64::from(u32::from_le_bytes(head[at..at + 4].try_into().unwrap()));
    let u64_at = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().unwrap());
    assert_eq!(&head[..11], b"\xEB\x76\x90EXFAT   ");
    assert!(head[11..64].iter().all(|byte| *byte == 0));
    assert_eq!(head[510..512], [0x55, 0xAA]);
    let sector = 1u64 << head[108];
    let cluster = sector << head[109];
    assert_eq!((sector, cluster), (512, 32 * 1024));
    assert_eq!(u64_at(72) * sector, size);
    let (table, table_length, heap) = (u32_at(80), u32_at(84), u32_at(88));
    let clusters = u32_at(92);
    assert!(table >= 24 && heap >= table + table_length);
    assert!(table_length * sector >= (clusters + 2) * 4);
    assert_eq!(clusters, (size / sector - heap) / (cluster / sector));
    assert_eq!(u32_at(100), u64::from(serial));
    assert_eq!((head[104], head[105], head[110]), (0, 1, 1));
    // Both boot regions are the same and carry the checksum of their first
    // eleven sectors in every word of the twelfth.
    let region = &head[..12 * 512];
    assert_eq!(region, &head[12 * 512..24 * 512]);
    let covered = region[..11 * 512]
        .iter()
        .enumerate()
        .filter(|(at, _)| ![106, 107, 112].contains(at))
        .map(|(_, byte)| *byte);
    let sum = rotate_sum(covered, 32).to_le_bytes();
    assert!(
        region[11 * 512..]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|word| *word == sum)
    );

    let at = |number: u64| ((heap * sector) + (number - 2) * cluster) as usize;
    let root = &head[at(u32_at(96))..at(u32_at(96)) + cluster as usize];
    let entries = root.as_chunks::<32>().0;
    let of = |kind: u8| entries.iter().position(|entry| entry[0] == kind).unwrap();
    let field =
        |entry: &[u8; 32], at: usize| u64::from_le_bytes(entry[at..at + 8].try_into().unwrap());
    let first = |entry: &[u8; 32]| u64::from(u32::from_le_bytes(entry[20..24].try_into().unwrap()));

    let file = of(0x85);
    let stream = &entries[file + 1];
    assert_eq!((stream[0], stream[1]), (0xC0, 0x03), "one piece, no chain");
    let count = usize::from(entries[file][1]);
    let set = &entries[file..=file + count];
    let covered = set
        .iter()
        .flatten()
        .enumerate()
        .filter(|(at, _)| ![2, 3].contains(at))
        .map(|(_, byte)| *byte);
    assert_eq!(
        rotate_sum(covered, 16) as u16,
        u16::from_le_bytes([set[0][2], set[0][3]])
    );
    let units: Vec<u16> = set[2..]
        .iter()
        .inspect(|entry| assert_eq!(entry[0], 0xC1))
        .flat_map(|entry| {
            entry[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|unit| u16::from_le_bytes(*unit))
        })
        .take(usize::from(stream[3]))
        .collect();
    let name = String::from_utf16(&units).unwrap();
    let folded = name
        .to_ascii_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    assert_eq!(
        rotate_sum(folded.into_iter(), 16) as u16,
        u16::from_le_bytes([stream[4], stream[5]])
    );
    let length = field(stream, 24);
    assert_eq!(field(stream, 8), length);

    // The bitmap marks exactly the clusters in use, which are the first.
    let bitmap = &entries[of(0x81)];
    assert_eq!(
        (first(bitmap), field(bitmap, 24)),
        (2, clusters.div_ceil(8))
    );
    let capitals = &entries[of(0x82)];
    let used = first(stream) - 2 + length.div_ceil(cluster);
    let bits = &head[at(2)..at(2) + field(bitmap, 24) as usize];
    for number in 0..clusters {
        let set = bits[(number / 8) as usize] >> (number % 8) & 1 == 1;
        assert_eq!(set, number < used, "cluster {}", number + 2);
    }
    assert_eq!(first(capitals), 2 + field(bitmap, 24).div_ceil(cluster));
    assert_eq!(u32_at(96), first(capitals) + 1);
    assert_eq!(first(stream), u32_at(96) + 1);
    // The capitals table folds a to z and says so for every character.
    let table = &head[at(first(capitals))..at(first(capitals)) + field(capitals, 24) as usize];
    assert_eq!(
        rotate_sum(table.iter().copied(), 32),
        u32::from_le_bytes(capitals[4..8].try_into().unwrap())
    );
    let mut folds = Vec::new();
    let mut units = table
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit));
    while let Some(unit) = units.next() {
        match unit {
            0xFFFF => {
                let run = u32::from(units.next().unwrap());
                let from = folds.len() as u32;
                folds.extend((from..from + run).map(|same| same as u16));
            }
            other => folds.push(other),
        }
    }
    assert_eq!(folds.len(), 0x10000);
    for (index, folded) in folds.iter().enumerate() {
        let expected = match index as u8 {
            letter @ b'a'..=b'z' if index < 128 => u16::from(letter.to_ascii_uppercase()),
            _ => index as u16,
        };
        assert_eq!(*folded, expected);
    }
    // Chains: the media type, a reserved entry, then each metadata file.
    let chain = |number: u64| u32_at((table_offset(head) + number * 4) as usize);
    assert_eq!((chain(0), chain(1)), (0xFFFF_FFF8, 0xFFFF_FFFF));
    for number in 2..first(stream) {
        let ends = number + 1 == first(capitals) || number >= first(capitals);
        assert_eq!(chain(number), if ends { 0xFFFF_FFFF } else { number + 1 });
    }
    assert_eq!(chain(first(stream)), 0);
    (name, at(first(stream)) as u64, length)
}

fn table_offset(head: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes(head[80..84].try_into().unwrap())) * 512
}

#[test]
fn lays_out_a_file_system_around_one_file() {
    for (size, length) in [
        (64 * MIB, 50 * MIB + 123),
        (8 * MIB, 1),
        // Large enough that the bitmap takes more than one cluster.
        (9000 * MIB, 6_427_947_008),
    ] {
        let store = Store::new(size, 512, "installer.iso", length, 0x2026_1214).unwrap();
        let head = store.head();
        assert_eq!(head.len() as u64, store.file());
        let (name, offset, found) = read_store(&head, size, 0x2026_1214);
        assert_eq!(
            (name.as_str(), offset, found),
            ("installer.iso", store.file(), length)
        );
    }
    // The smallest partition for a file holds it, and one MiB less does not.
    for length in [1, 32 * 1024, 700 * MIB, 6_427_947_008] {
        let room = Store::room(length);
        assert_eq!(room % MIB, 0);
        assert!(Store::new(room, 512, "installer.iso", length, 1).is_some());
        assert!(Store::new(room - MIB, 512, "installer.iso", length, 1).is_none());
        assert!(room - length < 4 * MIB, "{} wasted", room - length);
    }
    assert!(Store::new(64 * MIB, 512, "installer.iso", 0, 1).is_none());
    assert!(Store::new(64 * MIB, 500, "installer.iso", 1, 1).is_none());
    assert!(Store::new(64 * MIB, 512, "an installer.iso", 1, 1).is_none());
}

/// A disk that keeps only what was written to it and reads as zeros
/// everywhere else, so that it can be as large as a real one.
#[derive(Default)]
struct Sparse(Mutex<BTreeMap<u64, Vec<u8>>>);

const PAGE: u64 = 64 * 1024;

impl Sparse {
    /// Pages that were written, by their number.
    fn written(&self) -> Vec<u64> {
        self.0.lock().unwrap().keys().copied().collect()
    }

    fn read(&self, offset: u64, length: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; length];
        self.read_at(offset, &mut bytes).unwrap();
        bytes
    }
}

impl Blocks for Sparse {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let pages = self.0.lock().unwrap();
        for (index, byte) in buffer.iter_mut().enumerate() {
            let at = offset + index as u64;
            *byte = pages
                .get(&(at / PAGE))
                .map_or(0, |page| page[(at % PAGE) as usize]);
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        assert_eq!((offset % 512, data.len() % 512), (0, 0), "whole sectors");
        let mut pages = self.0.lock().unwrap();
        for (index, byte) in data.iter().enumerate() {
            let at = offset + index as u64;
            pages
                .entry(at / PAGE)
                .or_insert_with(|| vec![0; PAGE as usize])[(at % PAGE) as usize] = *byte;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

const DISK_ID: [u8; 16] = [0xD1; 16];
const GIB: u64 = 1024 * MIB;

/// A Windows computer's disk after Procmon made its two partitions:
/// Windows' own three before them, at `loader` GiB, and a recovery
/// partition after. `sector` is how long the table says sectors are.
fn windows_disk(loader: u64, sector: u64) -> (Sparse, Vec<[u8; 16]>) {
    let disk = Sparse::default();
    let mut header = vec![0u8; sector as usize];
    put(&mut header, 0, b"EFI PART");
    put(&mut header, 40, &34u64.to_le_bytes());
    put(&mut header, 56, &DISK_ID);
    put(&mut header, 72, &2u64.to_le_bytes());
    put(&mut header, 80, &128u32.to_le_bytes());
    put(&mut header, 84, &128u32.to_le_bytes());
    disk.write_at(sector, &header).unwrap();
    let basic = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
    let at = |mib: u64| mib * MIB / sector;
    let start = loader * 1024;
    let parts = [
        ("c12a7328-f81f-11d2-ba4b-00a0c93ec93b", [0x31; 16], 1, 100),
        ("e3c9e316-0b5c-4db8-817d-f92df00215ae", [0x32; 16], 101, 16),
        (basic, [0x33; 16], 117, start - 117),
        (LOADER_TYPE, LOADER_ID, start, 2),
        (MEDIA_TYPE, MEDIA_ID, start + 2, 12),
        (
            "de94bba4-06d1-4d40-a16a-bfd50179d6ac",
            [0x34; 16],
            start + 14,
            1024,
        ),
    ];
    let mut entries = vec![0u8; 128 * 128];
    for (index, (kind, id, first, mib)) in parts.iter().enumerate() {
        let entry = index * 128;
        put(&mut entries, entry, &gpt::guid_bytes(kind).unwrap());
        put(&mut entries, entry + 16, id);
        put(&mut entries, entry + 32, &at(*first).to_le_bytes());
        put(
            &mut entries,
            entry + 40,
            &(at(first + mib) - 1).to_le_bytes(),
        );
    }
    disk.write_at(2 * sector, &entries).unwrap();
    let others = vec![[0x31; 16], [0x32; 16], [0x33; 16], [0x34; 16]];
    (disk, others)
}

fn fixture_release(bytes: &[u8]) -> &'static Release {
    use sha2::{Digest as _, Sha256};
    let digest: String = Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Box::leak(Box::new(Release {
        name: "Fixture 1.0",
        label: "Test Installer",
        made: "2026120214424700",
        size: bytes.len() as u64,
        digest: Box::leak(digest.into_boxed_str()),
    }))
}

#[test]
fn stages_a_whole_disk_install_in_its_own_partitions() {
    let (file, image) = inspected(Table::Gpt);
    let source = fs::read(&file.0).unwrap();
    let release = fixture_release(&source);
    release.check(&image, &Progress::default()).unwrap();
    let (disk, others) = windows_disk(50, 512);
    let before = disk.written();
    let chance = Chance {
        serial: 0x2026_1214,
        passphrase: "not the real one".into(),
    };
    let progress = Progress::default();
    let program = b"MZ the boot-time program";
    let partition = whole::write(
        &image, release, &disk, 512, LOADER_ID, MEDIA_ID, program, &chance, &progress,
    )
    .unwrap();
    let loader = 50 * GIB;
    assert_eq!(
        partition,
        boot::Partition {
            number: 4,
            start: loader / 512,
            sectors: 2 * MIB / 512,
            id: LOADER_ID
        }
    );
    assert_eq!(progress.stage(), Stage::Checking);
    let (done, total) = progress.bytes();
    assert_eq!(done, total);

    // Nothing was written outside the two partitions.
    let touched: Vec<u64> = disk
        .written()
        .into_iter()
        .filter(|page| !before.contains(page))
        .collect();
    let pages = loader / PAGE..(loader + 14 * MIB) / PAGE;
    assert!(touched.iter().all(|page| pages.contains(page)));

    // The loader partition: the image's own loader, the menu and the mark
    // its loader looks for, Procmon's program and list, and the answers.
    let boot_image = disk.read(loader, EFI_BYTES);
    let volume = fat::Volume::open(&boot_image[..]).unwrap();
    let read = |path: &[&str]| volume.file(&boot_image[..], path).unwrap();
    assert_eq!(read(&["EFI", "BOOT", "BOOTX64.EFI"]), b"MZ\x90\x00");
    let menu = String::from_utf8(read(&["boot", "grub", "grub.cfg"])).unwrap();
    assert!(menu.contains("set iso_path=/installer.iso"));
    assert!(menu.contains("configfile /boot/grub/loopback.cfg"));
    assert_eq!(read(&["boot", "2026-12-02-14-42-47-00.uuid"]), b"");
    assert_eq!(read(whole::PROGRAM), program);
    assert_eq!(read(&["defer-provisioning"]), b"");
    assert_eq!(
        read(&["user_credentials.json"]),
        b"{\"encryption_password\": \"not the real one\"}\n"
    );
    let answers: serde_json::Value =
        serde_json::from_slice(&read(&["user_configuration.json"])).unwrap();
    let plan = &answers["omarchy_install"]["free_space_plan"];
    assert_eq!(plan["disk"], "/dev/nvme0n1");
    assert_eq!(plan["needs_mklabel"], false);
    assert_eq!(plan["efi_start_b"], MIB);
    assert_eq!(plan["efi_end_b"], MIB + 2 * GIB);
    assert_eq!(plan["root_start_b"], 2 * MIB + 2 * GIB);
    assert_eq!(plan["root_end_b"], loader);
    assert_eq!(answers["omarchy_install"]["mode"], "protected");
    assert_eq!(answers["bootloader_config"]["bootloader"], "Limine");
    let root = 13 * SECTOR;
    assert_eq!(&boot_image[root..root + 11], b"CIDATA     ");

    // The boot-time program keeps partitions of the same two types.
    assert_eq!(
        erase::KEPT.to_vec(),
        [LOADER_TYPE, MEDIA_TYPE].map(|kind| gpt::guid_bytes(kind).unwrap())
    );
    // The list names this disk and every partition but Procmon's two.
    let list = read(whole::LIST);
    let named = erase::Plan::parse(&list).unwrap();
    assert_eq!(named.disk, DISK_ID);
    assert_eq!(list.len(), 36 + others.len() * 16);
    assert!(others.iter().all(|id| named.names(id)));
    assert!(!named.names(&LOADER_ID) && !named.names(&MEDIA_ID));

    // The installer partition: a file system holding the image as a file.
    let media = loader + 2 * MIB;
    let head = disk.read(media, 4 * MIB as usize);
    let (name, offset, length) = read_store(&head, 12 * MIB, 0x2026_1214);
    assert_eq!(
        (name.as_str(), length),
        ("installer.iso", source.len() as u64)
    );
    assert_eq!(disk.read(media + offset, source.len()), source);
}

#[test]
fn refuses_a_whole_disk_install_it_cannot_promise() {
    let (file, image) = inspected(Table::Gpt);
    let source = fs::read(&file.0).unwrap();
    let release = fixture_release(&source);
    let chance = Chance {
        serial: 1,
        passphrase: String::new(),
    };
    let attempt = |disk: &Sparse, sector: u64, media: [u8; 16]| {
        let before = disk.written();
        let result = whole::write(
            &image,
            release,
            disk,
            sector,
            LOADER_ID,
            media,
            b"MZ",
            &chance,
            &Progress::default(),
        );
        assert_eq!(disk.written(), before, "nothing may be written");
        result
    };
    // Too little room before the installer for a system.
    let (small, _) = windows_disk(20, 512);
    assert!(matches!(
        attempt(&small, 512, MEDIA_ID),
        Err(WriteError::Layout(_))
    ));
    // Sectors Linux could not read the answers from.
    let (large, _) = windows_disk(50, 4096);
    assert!(matches!(
        attempt(&large, 4096, MEDIA_ID),
        Err(WriteError::Layout(_))
    ));
    // A partition that is not the one Windows reported.
    let (disk, _) = windows_disk(50, 512);
    assert!(matches!(
        attempt(&disk, 512, [0x44; 16]),
        Err(WriteError::Layout(_))
    ));

    // An image that is not what was published.
    let wrong = Release {
        name: "Fixture 1.0",
        label: release.label,
        made: release.made,
        size: release.size,
        digest: "0000000000000000000000000000000000000000000000000000000000000000",
    };
    assert!(matches!(
        wrong.check(&image, &Progress::default()),
        Err(WriteError::Damaged)
    ));
    let cancelled = Progress::default();
    cancelled.cancel();
    assert!(matches!(
        release.check(&image, &cancelled),
        Err(WriteError::Cancelled)
    ));
}

#[test]
fn knows_the_releases_it_was_tried_with() {
    let made = b"2026120214424700";
    let known = Release::of(Some("OMARCHY_202612"), made, 6_427_947_008).unwrap();
    assert_eq!(known.name, "Omarchy 4.6.1");
    // The same label on another image is not the same release.
    assert!(Release::of(Some("OMARCHY_202612"), made, 6_427_947_009).is_none());
    assert!(Release::of(Some("OMARCHY_202612"), b"2026120214424701", 6_427_947_008).is_none());
    assert!(Release::of(None, made, 6_427_947_008).is_none());
    assert!(Release::untried(Some("OMARCHY_202701")));
    assert!(!Release::untried(Some("Ubuntu 24.04.1 LTS amd64")));
    assert!(Release::tried().contains("Omarchy 4.6.1"));

    // A serial number that reads the same in capitals and small letters.
    for _ in 0..50 {
        let chance = Chance::new().unwrap();
        let serial = format!("{:08x}", chance.serial);
        assert!(
            serial.bytes().all(|digit| digit.is_ascii_digit()),
            "{serial}"
        );
        assert_eq!(chance.passphrase.len(), 48);
    }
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

/// Adds a menu file to the FAT image at `PROCMON_LAB_FAT`, in place, so
/// other tools can check the result.
#[test]
#[ignore = "changes the file PROCMON_LAB_FAT names"]
fn lab_adds_a_file() {
    let path = std::env::var("PROCMON_LAB_FAT").expect("PROCMON_LAB_FAT");
    let mut image = fs::read(&path).expect("a FAT image");
    fat::add_file(
        &mut image,
        &["BOOT", "GRUB", "GRUB.CFG"],
        PROCMON_MENU.as_bytes(),
    )
    .expect("room for the file");
    fs::write(path, image).expect("the changed image");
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
    println!(
        "menu added: {}, caution: {:?}",
        image.loader.is_some(),
        image.caution()
    );
    if let (Some(loader), Ok(path)) = (&image.loader, std::env::var("PROCMON_LAB_LOADER_OUT")) {
        fs::write(path, &loader[..]).expect("the boot image");
    }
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
    let hex: String = boot::load_option(&partition, &boot::loader_path(&loader))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!("loader partition {partition:?}");
    println!("boot entry {hex}");
}

/// Prepares a whole-disk install of a real image on a real disk or disk
/// image whose partitions of Procmon's types already exist, then prints the
/// boot entry that starts it:
///
/// `PROCMON_LAB_IMAGE=x.iso PROCMON_LAB_PROGRAM=procmon.efi PROCMON_LAB_DISK=disk.img cargo test lab_stages_a_whole_disk -- --ignored --nocapture`
///
/// Without `PROCMON_LAB_DISK` it only prints how large the two partitions
/// have to be, in MiB.
#[test]
#[ignore = "needs an installer image and a prepared disk"]
fn lab_stages_a_whole_disk() {
    let path = std::env::var("PROCMON_LAB_IMAGE").expect("PROCMON_LAB_IMAGE");
    let image = inspect(path.as_ref(), "BOOTX64.EFI").expect("a usable image");
    let release = image
        .release
        .expect("a release Procmon installs over the whole disk");
    let (loader, media) = image.store_sizes();
    println!("{}: sizes {} {}", release.name, loader / MIB, media / MIB);
    let Ok(target) = std::env::var("PROCMON_LAB_DISK") else {
        return;
    };
    let progress = Progress::default();
    release
        .check(&image, &progress)
        .expect("the published image");
    let program = std::env::var("PROCMON_LAB_PROGRAM").expect("PROCMON_LAB_PROGRAM");
    let program = fs::read(program).expect("the boot-time program");
    let disk = File::options()
        .read(true)
        .write(true)
        .open(&target)
        .expect("the disk");
    let entries = gpt::entries(&disk, 512).expect("a partition table");
    let of_kind = |kind: &str| {
        let kind = gpt::guid_bytes(kind);
        entries
            .iter()
            .find(|entry| Some(entry.kind) == kind)
            .unwrap_or_else(|| panic!("no partition of type {kind:?}"))
            .id
    };
    let chance = Chance::new().expect("random bytes");
    let partition = whole::write(
        &image,
        release,
        &disk,
        512,
        of_kind(LOADER_TYPE),
        of_kind(MEDIA_TYPE),
        &program,
        &chance,
        &progress,
    )
    .unwrap_or_else(|err| panic!("{err}"));
    let hex: String = boot::load_option(&partition, boot::ERASER)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!("file system serial {:08x}", chance.serial);
    println!("boot entry {hex}");
}

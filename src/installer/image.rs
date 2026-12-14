//! Reading an installer image: what it is called and where its UEFI boot
//! image sits.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::copy::Blocks as _;
use super::exfat::Store;
use super::whole::Release;
use super::{fat, iso};

pub const MIB: u64 = 1024 * 1024;

/// Sectors of the image's own partition tables, and of its ISO 9660 blocks.
const SECTOR: u64 = 512;
const BLOCK: u64 = 2048;

/// The EFI system partition type, in on-disk byte order.
const EFI_SYSTEM: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub length: u64,
}

/// An installer image that can start from a disk partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub path: PathBuf,
    pub size: u64,
    /// The volume label: "Ubuntu 24.04.1 LTS amd64".
    pub label: Option<String>,
    /// The FAT image holding the UEFI loader.
    pub efi: Extent,
    /// That boot image with a boot menu of Procmon's added, for images that
    /// need a boot option to behave on an internal disk.
    pub loader: Option<Arc<Vec<u8>>>,
    /// The live system will make a partition of its own in free space, and
    /// Procmon could not add the option that stops it.
    pub(super) claims_space: bool,
    /// What the image is, when Procmon can install it over the whole disk.
    pub release: Option<&'static Release>,
    /// A newer or older release of such a system, which it cannot.
    pub(super) untried: bool,
}

impl Image {
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
    }

    /// Sizes of the loader and installer partitions, in whole MiB.
    pub fn partition_sizes(&self) -> (u64, u64) {
        (
            self.efi.length.div_ceil(MIB) * MIB,
            self.size.div_ceil(MIB) * MIB,
        )
    }

    /// Sizes of the loader partition and of the partition that holds the
    /// image as a file, for an install over the whole disk.
    pub fn store_sizes(&self) -> (u64, u64) {
        (self.partition_sizes().0, Store::room(self.size))
    }

    /// Whether the image is one to install beside Windows. Those that take
    /// a whole disk are offered that instead, when Procmon knows how.
    pub fn installs_beside(&self) -> bool {
        self.release.is_none() && !self.untried
    }

    /// A warning for images known not to install smoothly this way.
    pub fn caution(&self) -> Option<String> {
        if self.untried {
            return Some(format!(
                "Procmon installs {} without a USB drive, and this is another release. Its installer does not offer the disk it was started from.",
                Release::tried()
            ));
        }
        self.advice().map(str::to_owned)
    }

    fn advice(&self) -> Option<&'static str> {
        // Debian's installer images are labelled "Debian 13.8.0 amd64 n";
        // its live images, which start differently, "d-live 13.8.0 gn amd64".
        if self
            .label
            .as_deref()
            .is_some_and(|label| label.starts_with("Debian "))
        {
            return Some(
                "Debian's standard installer looks for its files on CD and USB drives only, so it stops soon after starting from a disk.",
            );
        }
        self.claims_space.then_some(
            "This image's live system makes a partition of its own in the free space when it starts from a disk. Its installer may then only offer to erase the disk: choose manual installation there and use that partition.",
        )
    }

    /// Disk space both partitions take.
    pub fn footprint(&self) -> u64 {
        let (loader, media) = self.partition_sizes();
        loader + media
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32::from_le_bytes(
        bytes[at..at + 4].try_into().expect("4 bytes"),
    ))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// Checks that `path` is an installer image that can start from a partition
/// on a computer whose firmware loads `loader` (`BOOTX64.EFI`). The error
/// says what is wrong in words for the person who picked the file.
pub fn inspect(path: &Path, loader: &str) -> Result<Image, String> {
    let file = File::open(path).map_err(|err| format!("The image couldn't be opened: {err}."))?;
    let size = file
        .metadata()
        .map_err(|err| format!("The image couldn't be read: {err}."))?
        .len();
    // The partition tables, then the ISO 9660 descriptors from block 16.
    let mut head = vec![0u8; 18 * BLOCK as usize];
    if size < head.len() as u64 || file.read_at(0, &mut head).is_err() {
        return Err("This file is too small to be an installer image.".into());
    }
    if [
        &[0xFD, b'7', b'z', b'X'][..],
        &[0x1F, 0x8B],
        b"PK\x03\x04",
        &[0x28, 0xB5, 0x2F, 0xFD],
    ]
    .iter()
    .any(|magic| head.starts_with(magic))
    {
        return Err("This file is compressed. Unpack it, then choose the .iso inside.".into());
    }
    let descriptor = &head[16 * BLOCK as usize..];
    if descriptor[0] != 1 || &descriptor[1..6] != b"CD001" {
        return Err(
            "This file isn't an installer image. Choose the .iso a Linux distribution offers for download."
                .into(),
        );
    }
    let partitioned =
        head[510..512] == [0x55, 0xAA] && (0..4).any(|index| head[446 + index * 16 + 4] != 0);
    if !partitioned {
        return Err(
            "This image only starts from a DVD. Windows installer images are like that. Procmon starts hybrid images, which is how Linux installers are published."
                .into(),
        );
    }
    let label = String::from_utf8_lossy(&descriptor[40..72])
        .trim()
        .to_string();
    let efi = candidates(&file, &head)
        .into_iter()
        .find_map(|(offset, length)| boot_image(&file, size, offset, length, loader))
        .ok_or_else(|| {
            format!("This image has no UEFI loader for this computer (EFI/BOOT/{loader}).")
        })?;
    let label = (!label.is_empty()).then_some(label);
    // When the image was made, as its volume descriptor records it.
    let release = Release::of(label.as_deref(), &descriptor[813..829], size);
    let live = iso::find(&file, &["casper"]).is_some_and(|found| found.folder);
    let loader = label
        .as_deref()
        .filter(|_| live)
        .and_then(|label| menu(&file, label))
        .and_then(|menu| with_menu(&file, efi, &menu))
        .map(Arc::new);
    Ok(Image {
        path: path.to_path_buf(),
        size,
        efi,
        claims_space: live && loader.is_none(),
        loader,
        release,
        untried: release.is_none() && Release::untried(label.as_deref()),
        label,
    })
}

/// Ubuntu and the systems built on it start a live system called casper.
/// Started from a drive with free space, it takes that space for a
/// partition of its own, as it would on a USB stick. Here that is the space
/// left for the new system, and the installer then no longer offers to
/// install beside what is on the disk. This option turns that off.
const KEEP_FREE_SPACE: &str = "nopersistent";

/// Boot images larger than this are copied as they are.
const MENU_LIMIT: u64 = 64 * MIB;

/// The image's own GRUB menu with [`KEEP_FREE_SPACE`] added to every entry
/// that starts the live system. `None` when the image has no such menu.
fn menu(file: &File, label: &str) -> Option<String> {
    if label.contains('\'') {
        return None;
    }
    let found = iso::find(file, &["boot", "grub", "grub.cfg"]).filter(|found| !found.folder)?;
    let original = String::from_utf8(iso::read(file, &found, 256 * 1024)?).ok()?;
    // The loader looks for its menu on its own partition first. This one
    // points it at the installer partition, then continues as the original.
    let mut menu =
        format!("search --no-floppy --set=root --label '{label}'\nset prefix=($root)/boot/grub\n");
    let mut changed = false;
    for line in original.lines() {
        let command = line.trim_start();
        let starts_live = ["linux ", "linux\t", "linuxefi "]
            .iter()
            .any(|word| command.starts_with(word))
            && line.contains("/casper/")
            && !line.contains(KEEP_FREE_SPACE);
        match (starts_live, line.find(" ---")) {
            // Options after the dashes are also kept for the installed system.
            (true, Some(at)) => {
                menu.push_str(&format!("{} {KEEP_FREE_SPACE}{}", &line[..at], &line[at..]));
            }
            (true, None) => menu.push_str(&format!("{line} {KEEP_FREE_SPACE}")),
            (false, _) => menu.push_str(line),
        }
        changed |= starts_live;
        menu.push('\n');
    }
    changed.then_some(menu)
}

/// The boot image with `menu` added where GRUB looks first.
fn with_menu(file: &File, efi: Extent, menu: &str) -> Option<Vec<u8>> {
    if efi.length > MENU_LIMIT {
        return None;
    }
    let mut bytes = vec![0u8; efi.length as usize];
    file.read_at(efi.offset, &mut bytes).ok()?;
    fat::add_file(&mut bytes, &["BOOT", "GRUB", "GRUB.CFG"], menu.as_bytes())?;
    Some(bytes)
}

/// Where the image says its boot image is: `(offset, length when stated)`.
/// Images disagree on which table is right, so all three are consulted.
fn candidates(file: &File, head: &[u8]) -> Vec<(u64, Option<u64>)> {
    let mut found = Vec::new();
    let gpt = &head[SECTOR as usize..2 * SECTOR as usize];
    if &gpt[..8] == b"EFI PART" {
        let table = u64_at(gpt, 72);
        let count = u32_at(gpt, 80).min(256) as usize;
        let entry_size = u32_at(gpt, 84) as usize;
        let sized = (128..=512).contains(&entry_size);
        let mut entries = vec![0u8; if sized { count * entry_size } else { 0 }];
        if sized
            && table
                .checked_mul(SECTOR)
                .is_some_and(|offset| file.read_at(offset, &mut entries).is_ok())
        {
            for entry in entries.chunks_exact(entry_size) {
                let (first, last) = (u64_at(entry, 32), u64_at(entry, 40));
                if entry[..16] == EFI_SYSTEM && last >= first {
                    found.push((
                        first.saturating_mul(SECTOR),
                        Some((last - first + 1).saturating_mul(SECTOR)),
                    ));
                }
            }
        }
    }
    for index in 0..4 {
        let entry = &head[446 + index * 16..462 + index * 16];
        if entry[4] == 0xEF {
            found.push((u32_at(entry, 8) * SECTOR, Some(u32_at(entry, 12) * SECTOR)));
        }
    }
    found.extend(el_torito(file, head).map(|offset| (offset, None)));
    found
}

/// The UEFI entry of the CD boot catalog, the one table every bootable image
/// has. It gives a start but no trustworthy length.
fn el_torito(file: &File, head: &[u8]) -> Option<u64> {
    let record = &head[17 * BLOCK as usize..];
    if record[0] != 0 || &record[1..6] != b"CD001" || &record[7..30] != b"EL TORITO SPECIFICATION" {
        return None;
    }
    let mut catalog = vec![0u8; BLOCK as usize];
    file.read_at(u32_at(record, 0x47) * BLOCK, &mut catalog)
        .ok()?;
    // The validation entry names the platform of the entry after it; section
    // headers name the platform of theirs. 0xEF is UEFI.
    let mut platform = catalog[1];
    for entry in catalog.as_chunks::<32>().0.iter().skip(1) {
        match entry[0] {
            0x90 | 0x91 => platform = entry[1],
            0x88 if platform == 0xEF => return Some(u32_at(entry, 8) * BLOCK),
            _ => {}
        }
    }
    None
}

/// The extent of the FAT image at `offset`, if it holds the loader.
fn boot_image(
    file: &File,
    size: u64,
    offset: u64,
    stated: Option<u64>,
    loader: &str,
) -> Option<Extent> {
    if offset == 0 || offset >= size {
        return None;
    }
    let source = fat::InFile(file, offset);
    let volume = fat::Volume::open(&source)?;
    if !volume.has_file(&source, &["EFI", "BOOT", loader]) {
        return None;
    }
    // The partition tables may round the image up; the file system is what
    // must fit, and nothing past the end of the file can be copied.
    let length = stated.unwrap_or(0).max(volume.size()).min(size - offset);
    Some(Extent { offset, length })
}

//! Installing a system over the whole disk, with Windows removed, and still
//! no USB drive.
//!
//! Windows cannot delete the partitions it runs from, and an installer does
//! not offer the disk it started from. So the pieces are these:
//!
//! - The image is kept whole, as a file, in the installer partition. Its own
//!   loader starts it from there, and the installer then sees an ordinary
//!   internal disk.
//! - The loader partition carries a small program of Procmon's that the
//!   firmware starts first. It asks once more, removes every other partition
//!   from the disk's table, and starts the image's loader.
//! - The same partition carries the answers to the installer's questions, so
//!   it installs into the space that was freed without showing a screen on
//!   which the wrong choice could be made.
//!
//! The answers are in the installer's own format, which may change from one
//! release to the next, and by the time the installer reads them Windows is
//! gone. Only releases this was tried with are accepted.

use std::fs::File;
use std::io;

use sha2::{Digest as _, Sha256};

use super::copy::{self, Blocks, Progress, Stage};
use super::exfat::Store;
use super::image::{Extent, Image, MIB};
use super::{WriteError, boot, erase, fat};

const GIB: u64 = 1024 * MIB;

/// The disk as Linux will name it. Linux numbers NVMe drives from zero in
/// the order it finds them, so the name is only certain on a computer with
/// one. Procmon checks that in Windows, and its boot-time program checks it
/// again before removing anything.
pub const DISK: &str = "/dev/nvme0n1";

/// What the installer asks for at the least, with a little to spare.
pub const SPACE: u64 = 36 * GIB;

/// The image as a file in the installer partition.
const FILE: &str = "installer.iso";

/// Boot images larger than this are not ones Procmon knows.
const LOADER_LIMIT: u64 = 64 * MIB;

/// Where the boot-time program and its list are on the loader partition.
pub const PROGRAM: &[&str] = &["EFI", "PROCMON", "ERASE.EFI"];
pub const LIST: &[&str] = &["EFI", "PROCMON", "ERASE.PLN"];

/// A release whose installer was tried with the answers below.
#[derive(Debug, PartialEq, Eq)]
pub struct Release {
    /// "Omarchy 4.6.1".
    pub name: &'static str,
    /// The image's volume label, when it was made, and how long it is.
    pub(super) label: &'static str,
    pub(super) made: &'static str,
    pub(super) size: u64,
    /// SHA-256 of the image, as its publisher lists it.
    pub(super) digest: &'static str,
}

const RELEASES: &[Release] = &[Release {
    name: "Omarchy 4.6.1",
    label: "OMARCHY_202612",
    made: "2026120214424700",
    size: 6_427_947_008,
    digest: "9421056d1963885737e2748ccd8e4c64776a04c335588c8dd70c97b621d4a594",
}];

/// What makes a label one of a system Procmon installs this way, whichever
/// release it is.
const FAMILY: &str = "OMARCHY_";

impl Release {
    /// The release an image is, by its label, the time in its volume
    /// descriptor and its length. The contents are checked before use.
    pub fn of(label: Option<&str>, made: &[u8], size: u64) -> Option<&'static Release> {
        RELEASES.iter().find(|release| {
            label == Some(release.label) && made == release.made.as_bytes() && size == release.size
        })
    }

    /// Whether the label is of a release that was not tried.
    pub fn untried(label: Option<&str>) -> bool {
        label.is_some_and(|label| label.starts_with(FAMILY))
    }

    /// The releases that were tried, for telling someone which to get.
    pub fn tried() -> String {
        let names: Vec<_> = RELEASES.iter().map(|release| release.name).collect();
        names.join(", ")
    }

    /// Reads the whole image and compares it with what was published. A
    /// download that went wrong must be found now, while Windows is still
    /// there.
    pub fn check(&self, image: &Image, progress: &Progress) -> Result<(), WriteError> {
        let file = File::open(&image.path).map_err(WriteError::Image)?;
        progress.begin(Stage::Verifying, image.size);
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; 4 * MIB as usize];
        let mut offset = 0;
        while offset < image.size {
            if progress.is_cancelled() {
                return Err(WriteError::Cancelled);
            }
            let length = (image.size - offset).min(buffer.len() as u64) as usize;
            file.read_at(offset, &mut buffer[..length])
                .map_err(WriteError::Image)?;
            hash.update(&buffer[..length]);
            offset += length as u64;
            progress.advance(length as u64);
        }
        let found: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if found == self.digest {
            Ok(())
        } else {
            Err(WriteError::Damaged)
        }
    }

    /// The name of the empty file the image's loader looks for to find the
    /// partition its menu is on.
    fn mark(&self) -> String {
        let made = self.made;
        let parts = [
            &made[..4],
            &made[4..6],
            &made[6..8],
            &made[8..10],
            &made[10..12],
            &made[12..14],
            &made[14..],
        ];
        format!("{}.uuid", parts.join("-"))
    }
}

/// The menu the image's loader reads from the loader partition. It finds the
/// image by its file name and hands over to the menu the image carries for
/// being started this way.
const MENU: &str = r#"# Written by Procmon. The installer image is kept as a file on this disk and
# started through its own loopback.cfg, the same way a multi-boot stick does.
insmod part_gpt
insmod exfat
insmod iso9660
insmod loopback
set iso_path=/installer.iso
export iso_path
if search --no-floppy --set=procmon_store --file "${iso_path}"; then
    loopback loop "(${procmon_store})${iso_path}"
    set root=loop
    configfile /boot/grub/loopback.cfg
else
    echo "Procmon: the installer image ${iso_path} was not found on any disk."
    sleep 30
fi
"#;

/// The installer's answers, as its own configurator writes them for an
/// install into free space, with the places left open that depend on the
/// disk.
const ANSWERS: &str = include_str!("omarchy.json");

/// The answers for installing into `space`, given in bytes from the start
/// of the disk: a 2 GiB boot partition, then the system to the end.
fn answers(space: std::ops::Range<u64>) -> String {
    let mut answers: serde_json::Value =
        serde_json::from_str(ANSWERS).expect("the answers are valid JSON");
    let boot_end = space.start + 2 * GIB;
    let plan = &mut answers["omarchy_install"]["free_space_plan"];
    plan["disk"] = DISK.into();
    plan["efi_start_b"] = space.start.into();
    plan["efi_end_b"] = boot_end.into();
    plan["root_start_b"] = (boot_end + MIB).into();
    plan["root_end_b"] = space.end.into();
    let mut text = serde_json::to_string_pretty(&answers).expect("JSON of JSON");
    text.push('\n');
    text
}

/// What only this computer and this moment decide.
pub struct Chance {
    /// The file system's serial number.
    pub serial: u32,
    /// The disk's first passphrase. The person who first starts the new
    /// system chooses the real one, and this one stops working.
    pub passphrase: String,
}

impl Chance {
    pub fn new() -> io::Result<Self> {
        let mut bytes = [0u8; 28];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        // The boot loader prints a serial number in small letters and Linux
        // in capitals, so one with a letter in it would be two names. Eight
        // decimal digits are the same to both.
        let serial = bytes[..4]
            .iter()
            .flat_map(|byte| [byte % 10, byte / 10 % 10])
            .fold(0, |serial, digit| serial << 4 | u32::from(digit));
        let passphrase = bytes[4..]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(Self { serial, passphrase })
    }
}

/// Puts the image, Procmon's boot-time `program` and the installer's
/// answers into the two partitions made for them, then reads everything
/// back. Every other partition `disk` has now goes on the list of what the
/// program removes.
///
/// As with [`super::write`], the partitions are looked up in the disk's own
/// table, must have Procmon's types, and every write is confined to them.
#[allow(clippy::too_many_arguments)]
pub fn write(
    image: &Image,
    release: &Release,
    disk: &dyn Blocks,
    sector: u64,
    loader_id: [u8; 16],
    media_id: [u8; 16],
    program: &[u8],
    chance: &Chance,
    progress: &Progress,
) -> Result<boot::Partition, WriteError> {
    let layout = |detail: &str| WriteError::Layout(detail.to_owned());
    // Linux refuses a FAT file system whose sectors are smaller than the
    // disk's, and the boot image's are 512 bytes.
    if sector != 512 {
        return Err(layout("its sectors are not 512 bytes long"));
    }
    let (table, loader, media) = super::partitions(disk, sector, loader_id, media_id)?;

    // The new system gets everything before Procmon's partitions.
    let start = (table.first * sector).next_multiple_of(MIB);
    let end = loader.first.min(media.first) * sector / MIB * MIB;
    if end.saturating_sub(start) < SPACE {
        return Err(layout("there is too little room before the installer"));
    }
    let doomed: Vec<[u8; 16]> = table
        .entries
        .iter()
        .filter(|entry| entry.id != loader.id && entry.id != media.id)
        .map(|entry| entry.id)
        .collect();
    let list = match doomed.len() {
        0 => None,
        _ => Some(
            erase::encode(table.disk, &doomed)
                .ok_or_else(|| layout("it has too many partitions"))?,
        ),
    };

    let file = File::open(&image.path).map_err(WriteError::Image)?;
    if image.efi.length > LOADER_LIMIT {
        return Err(layout("the image's boot image is too large"));
    }
    let mut boot_image = vec![0u8; image.efi.length as usize];
    file.read_at(image.efi.offset, &mut boot_image)
        .map_err(WriteError::Image)?;
    let credentials = format!("{{\"encryption_password\": \"{}\"}}\n", chance.passphrase);
    let mark = release.mark();
    let mut files: Vec<(Vec<&str>, &[u8])> = vec![
        (vec!["boot", "grub", "grub.cfg"], MENU.as_bytes()),
        (vec!["boot", &mark], b""),
        (PROGRAM.to_vec(), program),
    ];
    let plan = answers(start..end);
    files.extend([
        (vec!["user_configuration.json"], plan.as_bytes()),
        (vec!["user_credentials.json"], credentials.as_bytes()),
        // The account is made by whoever first starts the new system.
        (vec!["defer-provisioning"], &b""[..]),
    ]);
    if let Some(list) = &list {
        files.push((LIST.to_vec(), list));
    }
    for (path, contents) in files {
        fat::add_file(&mut boot_image, &path, contents)
            .ok_or_else(|| layout("the image's boot image has no room for Procmon's files"))?;
    }
    // The label is how the installer finds its answers.
    fat::set_label(&mut boot_image, "CIDATA")
        .ok_or_else(|| layout("the image's boot image could not be labelled"))?;

    let length = |entry: &super::gpt::Entry| entry.sectors() * sector;
    if length(&loader) < boot_image.len() as u64 {
        return Err(layout("the loader partition is too small"));
    }
    let store = Store::new(length(&media), sector, FILE, image.size, chance.serial)
        .ok_or_else(|| layout("the installer partition is too small"))?;
    let head = store.head();

    let media_start = media.first * sector;
    let contents = copy::Source::File(
        &file,
        Extent {
            offset: 0,
            length: image.size,
        },
    );
    let contents_region = copy::Region::new(
        disk,
        media_start + store.file(),
        length(&media) - store.file(),
    );
    let head_source = copy::Source::Memory(&head);
    let head_region = copy::Region::new(disk, media_start, store.file());
    let loader_source = copy::Source::Memory(&boot_image);
    let loader_region = copy::Region::new(disk, loader.first * sector, length(&loader));
    let total = image.size + head.len() as u64 + boot_image.len() as u64;

    progress.begin(Stage::Copying, total);
    // The file system around the image goes after the image, and the
    // loader last: until it is complete nothing can start a half-made copy.
    copy::copy(&contents, &contents_region, sector, progress)?;
    copy::copy(&head_source, &head_region, sector, progress)?;
    copy::copy(&loader_source, &loader_region, sector, progress)?;
    disk.flush().ok();
    progress.begin(Stage::Checking, total);
    copy::verify(&contents, &contents_region, sector, progress)?;
    copy::verify(&head_source, &head_region, sector, progress)?;
    copy::verify(&loader_source, &loader_region, sector, progress)?;
    Ok(boot::Partition {
        number: loader.number,
        start: loader.first,
        sectors: loader.sectors(),
        id: loader.id,
    })
}

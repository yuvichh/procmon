//! Starting an operating system installer from the internal disk, with no
//! USB drive.
//!
//! A Linux installer image is a small disk in one file: an ISO 9660 file
//! system holding the installer, and a FAT image holding the UEFI loader that
//! starts it. Procmon copies each into its own new partition beside Windows
//! and adds a firmware boot entry for the loader. The loader finds the
//! installer by its label or contents, exactly as it does on a USB drive.
//!
//! The two partitions carry type identifiers only Procmon uses, so Windows
//! leaves them alone and Procmon can find and remove them later.

mod boot;
mod copy;
/// The list of partitions to remove, in the form Procmon's boot-time program
/// reads it. Shared with that program so the two cannot disagree.
#[allow(dead_code)]
#[path = "../../efi/src/plan.rs"]
mod erase;
mod exfat;
mod fat;
mod gpt;
mod image;
mod iso;
mod plan;
mod whole;
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests;

pub use copy::{Progress, Stage};
pub use image::Image;
#[cfg(windows)]
pub use image::inspect;
#[cfg(windows)]
pub use plan::{Plan, room};
#[cfg(windows)]
pub use windows::{SECURE_BOOT, Staged, is_uefi, loader, remove, restart, secure_boot, staged};

/// GPT partition types of the two partitions, as Windows writes them.
pub const LOADER_TYPE: &str = "43a9ef86-0d9d-4b96-9a83-8411b8128d02";
pub const MEDIA_TYPE: &str = "e0493b60-3cff-4015-a6c9-1584523e3c09";

/// Why the installer could not be put on the disk.
#[derive(Debug)]
pub enum WriteError {
    Cancelled,
    /// The disk no longer matches what was planned; nothing was written.
    Layout(String),
    Image(std::io::Error),
    Disk(std::io::Error),
    /// The disk returned different bytes than were written.
    Mismatch,
    /// The image is not the one its publisher released.
    Damaged,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Cancelled => f.write_str("Cancelled."),
            WriteError::Layout(detail) => write!(f, "The disk layout is not as planned: {detail}."),
            WriteError::Image(err) => write!(f, "The image couldn't be read: {err}."),
            WriteError::Disk(err) => write!(f, "The disk couldn't be written: {err}."),
            WriteError::Mismatch => {
                f.write_str("The disk returned different data than was written to it.")
            }
            WriteError::Damaged => f.write_str(
                "The image is not the same as the one that was published. Download it again.",
            ),
        }
    }
}

/// Copies the installer and its loader into the two partitions made for
/// them, then reads both back. `disk` is the whole disk; the partitions are
/// looked up in its own table by their identifiers (in on-disk byte order),
/// must have Procmon's types, and every write is confined to them.
pub fn write(
    image: &Image,
    disk: &dyn copy::Blocks,
    sector: u64,
    loader_id: [u8; 16],
    media_id: [u8; 16],
    progress: &Progress,
) -> Result<boot::Partition, WriteError> {
    let (_, loader, media) = partitions(disk, sector, loader_id, media_id)?;
    let region = |entry: &gpt::Entry, needed: u64, what: &str| {
        let length = entry.sectors() * sector;
        if length < needed.next_multiple_of(sector) {
            return Err(WriteError::Layout(format!(
                "the {what} partition is too small"
            )));
        }
        Ok(copy::Region::new(disk, entry.first * sector, length))
    };
    let loader_region = region(&loader, image.efi.length, "loader")?;
    let media_region = region(&media, image.size, "installer")?;

    let file = std::fs::File::open(&image.path).map_err(WriteError::Image)?;
    let whole = image::Extent {
        offset: 0,
        length: image.size,
    };
    let media_source = copy::Source::File(&file, whole);
    let loader_source = match &image.loader {
        Some(bytes) => copy::Source::Memory(bytes),
        None => copy::Source::File(&file, image.efi),
    };
    progress.begin(Stage::Copying, image.size + image.efi.length);
    // The loader goes last: until it is complete nothing can start a
    // half-copied installer.
    copy::copy(&media_source, &media_region, sector, progress)?;
    copy::copy(&loader_source, &loader_region, sector, progress)?;
    // Not every disk takes a flush through its raw handle. Reading the copy
    // back is what proves it, and Windows empties its caches on restart.
    disk.flush().ok();
    progress.begin(Stage::Checking, image.size + image.efi.length);
    copy::verify(&media_source, &media_region, sector, progress)?;
    copy::verify(&loader_source, &loader_region, sector, progress)?;
    Ok(boot::Partition {
        number: loader.number,
        start: loader.first,
        sectors: loader.sectors(),
        id: loader.id,
    })
}

/// The disk's partition table and, from it, the two partitions made for the
/// installer: they must have the identifiers Windows reported and Procmon's
/// types.
fn partitions(
    disk: &dyn copy::Blocks,
    sector: u64,
    loader_id: [u8; 16],
    media_id: [u8; 16],
) -> Result<(gpt::Table, gpt::Entry, gpt::Entry), WriteError> {
    let table = gpt::read(disk, sector).map_err(|err| {
        WriteError::Layout(format!("the partition table couldn't be read ({err})"))
    })?;
    let find = |id: [u8; 16], kind: &str, what: &str| {
        let kind = gpt::guid_bytes(kind);
        table
            .entries
            .iter()
            .find(|entry| entry.id == id && Some(entry.kind) == kind)
            .copied()
            .ok_or_else(|| WriteError::Layout(format!("the {what} partition is missing")))
    };
    let loader = find(loader_id, LOADER_TYPE, "loader")?;
    let media = find(media_id, MEDIA_TYPE, "installer")?;
    Ok((table, loader, media))
}

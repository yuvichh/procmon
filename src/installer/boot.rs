//! The firmware boot entry that starts the installer: a UEFI load option
//! naming the loader partition and the loader's path on it.

/// How the entry appears in the firmware's boot menu, and how Procmon
/// recognises its own entry later.
pub const DESCRIPTION: &str = "Procmon installer";

/// The partition holding the loader, as its disk's partition table has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub number: u32,
    /// First sector and sector count.
    pub start: u64,
    pub sectors: u64,
    /// Unique partition identifier in on-disk byte order.
    pub id: [u8; 16],
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Where Procmon's boot-time program is on the loader partition of a
/// whole-disk install. It starts the image's loader when it is done.
pub const ERASER: &str = r"\EFI\PROCMON\ERASE.EFI";

/// Where an image keeps the loader the firmware starts: `BOOTX64.EFI`.
pub fn loader_path(loader: &str) -> String {
    format!(r"\EFI\BOOT\{loader}")
}

/// An `EFI_LOAD_OPTION` that loads the program at `path` from `partition`.
/// Firmware finds the partition on any disk by its identifier.
pub fn load_option(partition: &Partition, path: &str) -> Vec<u8> {
    let path = utf16(path);
    // Hard drive media node: type 4, subtype 1, 42 bytes.
    let mut device = vec![0x04, 0x01, 42, 0];
    device.extend(partition.number.to_le_bytes());
    device.extend(partition.start.to_le_bytes());
    device.extend(partition.sectors.to_le_bytes());
    device.extend(partition.id);
    // A GUID partition table, identified by the partition's GUID.
    device.extend([0x02, 0x02]);
    // File path media node: type 4, subtype 4.
    device.extend([0x04, 0x04]);
    device.extend((path.len() as u16 + 4).to_le_bytes());
    device.extend(path);
    // End of the device path.
    device.extend([0x7F, 0xFF, 4, 0]);

    // LOAD_OPTION_ACTIVE, then the device path's length.
    let mut option = 1u32.to_le_bytes().to_vec();
    option.extend((device.len() as u16).to_le_bytes());
    option.extend(utf16(DESCRIPTION));
    option.extend(device);
    option
}

/// Whether a load option read from firmware is one Procmon made.
pub fn is_ours(option: &[u8]) -> bool {
    option
        .get(6..)
        .is_some_and(|rest| rest.starts_with(&utf16(DESCRIPTION)))
}

/// `BootOrder` with `slot` last, so the computer keeps starting what it
/// started before and the entry still shows in the firmware's boot menu.
pub fn order_with(order: &[u8], slot: u16) -> Vec<u8> {
    let mut order = order_without(order, slot);
    order.extend(slot.to_le_bytes());
    order
}

pub fn order_without(order: &[u8], slot: u16) -> Vec<u8> {
    order
        .as_chunks::<2>()
        .0
        .iter()
        .filter(|entry| **entry != slot.to_le_bytes())
        .flatten()
        .copied()
        .collect()
}

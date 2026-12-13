//! What will change on the disk, worked out before anything does.

use super::image::{Image, MIB};
use crate::storage::partitions::Target;
use crate::units::Bytes;

const GIB: u64 = 1024 * MIB;

/// An installer image, where it goes, and how much room the new system gets.
#[derive(Clone)]
pub struct Plan {
    pub(super) image: Image,
    pub(super) target: Target,
    /// Whole GiB left unallocated for the new system.
    system: u64,
}

/// The most room for a new system `target` can give beside `image`, in GiB.
pub fn room(image: &Image, target: &Target) -> u64 {
    // One MiB is lost to aligning the partitions.
    target.max_bytes().saturating_sub(image.footprint() + MIB) / GIB
}

impl Plan {
    /// `input` is the room for the new system in GiB, as typed.
    pub fn new(image: &Image, target: &Target, input: &str) -> Result<Self, String> {
        let most = room(image, target);
        if most == 0 {
            return Err(format!(
                "{} has no room for the installer ({}) and a new system.",
                target.label(),
                Bytes(image.footprint()).decimal()
            ));
        }
        let system = input
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|gib| (1..=most).contains(gib))
            .ok_or_else(|| format!("Enter the space for the new system, from 1 to {most} GB."))?;
        Ok(Self {
            image: image.clone(),
            target: target.clone(),
            system,
        })
    }

    /// Bytes to free from the volume, or to find unallocated: the new
    /// system's room and the installer, in whole MiB.
    pub(super) fn bytes(&self) -> u64 {
        self.system * GIB + self.image.footprint() + MIB
    }

    pub fn summary(&self) -> String {
        let name = self.image.file_name();
        let disk = format!("Disk {} ({})", self.target.disk, self.target.name);
        if self.target.is_volume() {
            format!(
                "Shrink {} on {disk} by {}, copy {name} beside it and leave {} GB unallocated for the new system?",
                self.target.volume(),
                Bytes(self.bytes()).binary(),
                self.system
            )
        } else {
            format!(
                "Copy {name} into the unallocated space on {disk}, leaving at least {} GB of it for the new system?",
                self.system
            )
        }
    }
}

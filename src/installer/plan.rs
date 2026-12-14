//! What will change on the disk, worked out before anything does.

use super::image::{Image, MIB};
use super::whole::{self, Release};
use crate::storage::partitions::Target;
use crate::units::Bytes;

const GIB: u64 = 1024 * MIB;

/// An installer image, where it goes, and what becomes of the disk.
#[derive(Clone)]
pub struct Plan {
    pub(super) image: Image,
    pub(super) target: Target,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    /// Beside what is on the disk, with this many whole GiB left
    /// unallocated for the new system.
    Beside(u64),
    /// Over the whole disk, everything else on it removed.
    Whole(&'static Release),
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
            kind: Kind::Beside(system),
        })
    }

    /// An install over the whole of the disk `target` is on, with the
    /// installer kept in `target` until it is done.
    pub fn whole(image: &Image, target: &Target) -> Result<Self, String> {
        let release = image
            .release
            .ok_or("Procmon cannot install this image over a whole disk.")?;
        target.whole_disk()?;
        let plan = Self::over(image, target, release);
        let needed = plan.bytes();
        if target.max_bytes() < needed {
            return Err(format!(
                "{} has no room for the installer ({}).",
                target.label(),
                Bytes(needed).decimal()
            ));
        }
        // The new system gets what comes before the installer.
        if target.end() < needed + whole::SPACE + MIB {
            return Err(format!(
                "Disk {} has too little room before {} for {}.",
                target.disk,
                if target.is_volume() {
                    format!("the end of {}", target.volume())
                } else {
                    "the end of its unallocated space".to_owned()
                },
                release.name
            ));
        }
        Ok(plan)
    }

    /// A plan to install `release` over the disk `target` is on, whether
    /// or not that can be promised to work.
    pub(super) fn over(image: &Image, target: &Target, release: &'static Release) -> Self {
        Self {
            image: image.clone(),
            target: target.clone(),
            kind: Kind::Whole(release),
        }
    }

    /// The best place on disk `disk` to keep the installer for an install
    /// over that whole disk: the one furthest along it, which leaves the
    /// new system the most room. The error says why there is none.
    pub fn whole_on(image: &Image, targets: &[Target], disk: u32) -> Result<Self, String> {
        let mut reason = String::new();
        let mut best: Option<Self> = None;
        for target in targets.iter().filter(|target| target.disk == disk) {
            match Self::whole(image, target) {
                Ok(plan)
                    if best
                        .as_ref()
                        .is_none_or(|b| plan.target.end() > b.target.end()) =>
                {
                    best = Some(plan);
                }
                Ok(_) => {}
                Err(why) => reason = why,
            }
        }
        best.ok_or(reason)
    }

    /// The release to install over the whole disk, when that is the plan.
    pub(super) fn release(&self) -> Option<&'static Release> {
        match self.kind {
            Kind::Beside(_) => None,
            Kind::Whole(release) => Some(release),
        }
    }

    /// Bytes to free from the volume, or to find unallocated: the installer
    /// and, beside Windows, the new system's room, in whole MiB.
    pub(super) fn bytes(&self) -> u64 {
        match self.kind {
            Kind::Beside(system) => system * GIB + self.image.footprint() + MIB,
            Kind::Whole(_) => {
                let (loader, media) = self.image.store_sizes();
                loader + media + MIB
            }
        }
    }

    pub fn summary(&self) -> String {
        let name = self.image.file_name();
        let disk = format!("Disk {} ({})", self.target.disk, self.target.name);
        match self.kind {
            Kind::Whole(release) => format!("Erase {disk} and install {} on it?", release.name),
            Kind::Beside(system) if self.target.is_volume() => format!(
                "Shrink {} on {disk} by {}, copy {name} beside it and leave {system} GB unallocated for the new system?",
                self.target.volume(),
                Bytes(self.bytes()).binary(),
            ),
            Kind::Beside(system) => format!(
                "Copy {name} into the unallocated space on {disk}, leaving at least {system} GB of it for the new system?"
            ),
        }
    }

    /// What the person agreeing to the plan has to know.
    pub fn detail(&self) -> String {
        if self.release().is_none() {
            return "This changes the disk layout and adds a boot entry. Back up important files and keep your BitLocker recovery key before continuing.".into();
        }
        let room = if self.target.is_volume() {
            format!(
                "Procmon shrinks {} by {} and copies the installer there now.",
                self.target.volume(),
                Bytes(self.bytes()).binary()
            )
        } else {
            "Procmon copies the installer into the unallocated space now.".to_owned()
        };
        let volumes = match self.target.volumes() {
            volumes if volumes.is_empty() => String::new(),
            volumes => format!(", including {volumes}"),
        };
        format!(
            "{room} Nothing is erased yet. When you restart into the installer and press Y, everything on Disk {} is deleted for good{volumes}. Back up what you need first.",
            self.target.disk
        )
    }

    /// What the button that agrees to the plan says.
    pub fn action(&self) -> &'static str {
        match self.kind {
            Kind::Beside(_) => "Add installer",
            Kind::Whole(_) => "Copy installer",
        }
    }
}

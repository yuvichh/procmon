use serde::Deserialize;

const MIB: u64 = 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct Target {
    pub disk: u32,
    pub name: String,
    guid: String,
    partition: String,
    volume: String,
    offset: u64,
    original: u64,
    max: u64,
    /// Where the volume or the unallocated space ends, in bytes from the
    /// start of the disk. 0 when Windows did not say.
    #[serde(default)]
    end: u64,
    /// How the disk is connected ("NVMe"), its sector size, the NVMe drives
    /// Windows sees in this computer, and the drive letters on the disk.
    #[serde(default)]
    bus: String,
    #[serde(default)]
    sector: u64,
    #[serde(default)]
    nvme: u32,
    #[serde(default)]
    letters: String,
}

impl Target {
    pub fn label(&self) -> String {
        let location = if self.volume.is_empty() {
            "unallocated space".to_owned()
        } else {
            format!("{}: (NTFS)", self.volume)
        };
        format!("Disk {} · {} · {location}", self.disk, self.name)
    }

    pub fn action(&self) -> &'static str {
        if self.is_volume() {
            "Shrink volume"
        } else {
            "Create partition"
        }
    }

    pub fn max_mib(&self) -> u64 {
        self.max / MIB
    }

    /// Bytes that can be freed from the volume, or that are already free.
    pub fn max_bytes(&self) -> u64 {
        self.max
    }

    /// Where the volume or the unallocated space ends on the disk.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// The volumes on this disk: "C: and D:". Empty when it has none.
    pub fn volumes(&self) -> String {
        let letters: Vec<String> = self.letters.chars().map(|c| format!("{c}:")).collect();
        match letters.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => letters.concat(),
        }
    }

    /// Why a system cannot be installed over this whole disk without a USB
    /// drive, if it cannot. The installer is told the disk's name in Linux,
    /// which is only certain for a computer's one NVMe drive.
    pub fn whole_disk(&self) -> Result<(), String> {
        let disk = self.disk;
        if self.bus != "NVMe" {
            let found = match self.bus.as_str() {
                "" => String::new(),
                // What Windows calls a drive behind Intel's storage driver.
                "RAID" => format!(" Disk {disk} is in RAID mode."),
                bus => format!(" Disk {disk} is connected through {bus}."),
            };
            return Err(format!(
                "Erasing a whole disk works on an NVMe drive.{found}"
            ));
        }
        if self.nvme != 1 {
            return Err(
                "This computer has more than one NVMe drive, and Linux may number them differently."
                    .into(),
            );
        }
        if self.sector != 512 {
            return Err(format!(
                "Disk {disk} has {}-byte sectors, which the installer's boot files cannot be read from.",
                self.sector
            ));
        }
        Ok(())
    }

    /// Whether this is a volume to shrink, rather than unallocated space.
    pub fn is_volume(&self) -> bool {
        !self.volume.is_empty()
    }

    /// `C:` for a volume.
    pub fn volume(&self) -> String {
        format!("{}:", self.volume)
    }

    /// What the script checks against the live disk before changing it.
    #[cfg(windows)]
    pub fn identity(&self) -> Vec<(&'static str, String)> {
        vec![
            ("PROCMON_DISK_NUMBER", self.disk.to_string()),
            ("PROCMON_DISK_GUID", self.guid.clone()),
            ("PROCMON_PART_GUID", self.partition.clone()),
            ("PROCMON_VOLUME", self.volume.clone()),
            ("PROCMON_OFFSET", self.offset.to_string()),
            ("PROCMON_ORIGINAL", self.original.to_string()),
        ]
    }

    pub fn plan(&self, input: &str) -> Result<Plan, String> {
        let mib = input
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=self.max_mib()).contains(n))
            .ok_or_else(|| format!("Enter a size from 1 to {} MiB.", self.max_mib()))?;
        Ok(Plan {
            target: self.clone(),
            mib,
        })
    }
}

#[derive(Clone)]
pub struct Plan {
    target: Target,
    mib: u64,
}

impl Plan {
    pub fn summary(&self) -> String {
        let target = self.target.label();
        let amount = self.mib;
        if self.target.volume.is_empty() {
            format!("Create an unformatted {amount} MiB partition in {target}?")
        } else {
            format!(
                "Shrink {target} by {amount} MiB and leave that space unallocated for an OS installer?"
            )
        }
    }

    #[cfg(windows)]
    pub fn apply(&self) -> Result<String, String> {
        let operation = if self.target.is_volume() {
            "shrink"
        } else {
            "create"
        };
        let mut values = self.target.identity();
        values.push(("PROCMON_OPERATION", operation.into()));
        values.push(("PROCMON_BYTES", (self.mib * MIB).to_string()));
        crate::windows_shell::run(SCRIPT, &values)
    }
}

/// Every disk layout change goes through this one script.
#[cfg(windows)]
pub const SCRIPT: &str = include_str!("partition.ps1");

#[cfg(windows)]
pub fn list() -> Result<Vec<Target>, String> {
    let json = crate::windows_shell::run(SCRIPT, &[("PROCMON_OPERATION", "list".into())])?;
    serde_json::from_str(&json).map_err(|e| format!("Couldn't read the Windows disk layout: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plans_whole_mib_inside_the_extent() {
        let t: Target = serde_json::from_str(r#"{"disk":2,"guid":"id","partition":"","offset":0,"original":0,"name":"SSD","volume":"","max":3145729}"#).unwrap();
        for invalid in ["0", "4", "-1", "1.5", "", "18446744073709551615"] {
            assert!(t.plan(invalid).is_err());
        }
        assert!(t.plan("3").unwrap().summary().contains("Disk 2"));
        assert_eq!(t.action(), "Create partition");
        assert_eq!(
            (&*t.guid, &*t.partition, t.offset, t.original),
            ("id", "", 0, 0)
        );
    }

    #[test]
    fn only_erases_a_computers_one_nvme_drive() {
        let target = |bus: &str, nvme: u32, sector: u64, letters: &str| -> Target {
            serde_json::from_value(serde_json::json!({
                "disk": 0, "guid": "id", "partition": "p", "offset": 0, "original": 0,
                "name": "SSD", "volume": "C", "max": 0,
                "bus": bus, "nvme": nvme, "sector": sector, "letters": letters,
            }))
            .unwrap()
        };
        assert!(target("NVMe", 1, 512, "C").whole_disk().is_ok());
        assert!(
            target("SATA", 1, 512, "C")
                .whole_disk()
                .unwrap_err()
                .contains("SATA")
        );
        assert!(
            target("RAID", 0, 512, "C")
                .whole_disk()
                .unwrap_err()
                .contains("RAID mode")
        );
        assert!(
            target("NVMe", 2, 512, "C")
                .whole_disk()
                .unwrap_err()
                .contains("more than one")
        );
        assert!(
            target("NVMe", 1, 4096, "C")
                .whole_disk()
                .unwrap_err()
                .contains("4096")
        );
        // A layout read by an older script says nothing, which is a no.
        let old: Target = serde_json::from_str(r#"{"disk":2,"guid":"id","partition":"","offset":0,"original":0,"name":"SSD","volume":"","max":1}"#).unwrap();
        assert!(old.whole_disk().is_err());
        assert_eq!(target("NVMe", 1, 512, "").volumes(), "");
        assert_eq!(target("NVMe", 1, 512, "C").volumes(), "C:");
        assert_eq!(target("NVMe", 1, 512, "CD").volumes(), "C: and D:");
        assert_eq!(target("NVMe", 1, 512, "CDE").volumes(), "C:, D: and E:");
    }
}

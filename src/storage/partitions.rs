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
}

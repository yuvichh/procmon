//! The kernel's device and driver inventories in sysfs and procfs.
use std::fs;
use std::path::Path;

use super::model::*;

fn attr(path: &Path, key: &str) -> Option<String> {
    let value = fs::read_to_string(path.join(key)).ok()?.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn bound_driver(path: &Path) -> Option<String> {
    for entry in ["driver", "device/driver"] {
        if let Ok(target) = fs::read_link(path.join(entry)) {
            return Some(target.file_name()?.to_string_lossy().into_owned());
        }
    }
    None
}

pub fn collect() -> Inventory {
    let mut inventory = Inventory::default();
    for (class, dir) in [
        (DeviceClass::Usb, "/sys/bus/usb/devices"),
        (DeviceClass::Thunderbolt, "/sys/bus/thunderbolt/devices"),
        (DeviceClass::Bluetooth, "/sys/class/bluetooth"),
        (DeviceClass::Display, "/sys/class/drm"),
        (DeviceClass::Audio, "/sys/class/sound"),
        (DeviceClass::Camera, "/sys/class/video4linux"),
        (DeviceClass::Network, "/sys/class/net"),
        (DeviceClass::Storage, "/sys/block"),
    ] {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                inventory.errors.push(format!("{dir}: {e}"));
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let id = entry.file_name().to_string_lossy().into_owned();
            let numbered = |prefix| {
                id.strip_prefix(prefix)
                    .is_some_and(|n: &str| n.parse::<u32>().is_ok())
            };
            let skip = match class {
                DeviceClass::Usb => !path.join("idVendor").exists(),
                DeviceClass::Audio => !numbered("card"),
                DeviceClass::Display => {
                    !numbered("card") && attr(&path, "status").as_deref() != Some("connected")
                }
                DeviceClass::Storage | DeviceClass::Network => !path.join("device").exists(),
                _ => false,
            };
            if skip {
                continue;
            }
            let name = ["product", "device_name", "device/model", "name", "id"]
                .into_iter()
                .find_map(|key| attr(&path, key))
                .unwrap_or_else(|| id.clone());
            let mut facts = vec![id];
            facts.extend(
                ["manufacturer", "vendor_name", "device/vendor", "address"]
                    .into_iter()
                    .filter_map(|key| attr(&path, key)),
            );
            let status = if attr(&path, "authorized").as_deref() == Some("0") {
                DeviceStatus::Faulty
            } else {
                DeviceStatus::Connected
            };
            inventory.devices.push(Device {
                class,
                name,
                status,
                facts,
                driver: bound_driver(&path),
            });
        }
    }
    match fs::read_to_string("/proc/modules") {
        Ok(modules) => {
            for line in modules.lines() {
                let fields: Vec<_> = line.split_whitespace().collect();
                if let [name, _, refs, _, state, ..] = fields.as_slice() {
                    inventory.drivers.push(Driver {
                        bundle_id: (*name).into(),
                        name: None,
                        version: attr(&Path::new("/sys/module").join(name), "version"),
                        kind: DriverKind::KernelModule,
                        state: if *state == "Live" {
                            DriverState::Running
                        } else {
                            DriverState::Other((*state).into())
                        },
                        references: refs.parse().ok(),
                    });
                }
            }
        }
        Err(e) => inventory.errors.push(format!("Loaded modules: {e}")),
    }
    inventory.devices.sort_by(|a, b| a.name.cmp(&b.name));
    inventory
}

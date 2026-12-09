use serde::Deserialize;

use super::model::*;

const INVENTORY: &str = r#"
$devices = @(Get-CimInstance Win32_PnPEntity -Filter 'Present = True' | Select-Object Name,PNPClass,Manufacturer,Service,ConfigManagerErrorCode)
$drivers = @(Get-CimInstance Win32_SystemDriver -Filter "State = 'Running'" | Select-Object Name,DisplayName)
@{devices=$devices;drivers=$drivers} | ConvertTo-Json -Depth 3 -Compress
"#;

#[derive(Deserialize)]
struct Report {
    devices: Vec<PnpDevice>,
    drivers: Vec<SystemDriver>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PnpDevice {
    name: Option<String>,
    #[serde(rename = "PNPClass")]
    class: Option<String>,
    manufacturer: Option<String>,
    service: Option<String>,
    config_manager_error_code: Option<u32>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SystemDriver {
    name: String,
    display_name: Option<String>,
}

fn inventory() -> Result<Inventory, String> {
    let json = crate::windows_shell::run(INVENTORY, &[])?;
    let report: Report = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    let devices = report
        .devices
        .into_iter()
        .filter_map(|row| {
            let name = row.name?;
            let class = match row
                .class
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                _ if name.to_ascii_lowercase().contains("thunderbolt") || name.contains("USB4") => {
                    DeviceClass::Thunderbolt
                }
                "usb" | "usbdevice" => DeviceClass::Usb,
                "bluetooth" => DeviceClass::Bluetooth,
                "display" | "monitor" => DeviceClass::Display,
                "audioendpoint" | "media" => DeviceClass::Audio,
                "camera" | "image" => DeviceClass::Camera,
                "net" => DeviceClass::Network,
                "diskdrive" | "cdrom" | "scsiadapter" => DeviceClass::Storage,
                _ => return None,
            };
            let mut facts: Vec<_> = row.manufacturer.into_iter().collect();
            let status = match row.config_manager_error_code {
                Some(code) if code != 0 => {
                    facts.push(format!("Device Manager code {code}"));
                    DeviceStatus::Faulty
                }
                _ => DeviceStatus::Connected,
            };
            Some(Device {
                class,
                name,
                status,
                facts,
                driver: row.service,
            })
        })
        .collect();
    let drivers = report
        .drivers
        .into_iter()
        .map(|d| Driver {
            bundle_id: d.name,
            name: d.display_name,
            kind: DriverKind::SystemDriver,
            state: DriverState::Running,
            references: None,
            version: None,
        })
        .collect();
    Ok(Inventory {
        devices,
        drivers,
        errors: vec![],
    })
}

pub fn collect() -> Inventory {
    inventory().unwrap_or_else(|e| Inventory {
        errors: vec![e],
        ..Default::default()
    })
}

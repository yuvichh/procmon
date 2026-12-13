//! The Windows side: making the partitions, writing them through the raw
//! disk, and telling the firmware to start the installer next.

use std::fs::File;
use std::os::windows::fs::OpenOptionsExt as _;
use std::process::Command;

use serde::Deserialize;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ENVVAR_NOT_FOUND, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
use windows_sys::Win32::System::SystemInformation::{
    FirmwareTypeUefi, GetFirmwareType, IMAGE_FILE_MACHINE_ARM64,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::{
    GetFirmwareEnvironmentVariableExW, SetFirmwareEnvironmentVariableExW,
};

use super::copy::{Progress, Stage};
use super::plan::Plan;
use super::{WriteError, boot, gpt};
use crate::storage::partitions::SCRIPT;
use crate::windows_shell;

/// Whether this computer starts through UEFI; legacy BIOS has no boot
/// entries to add.
pub fn is_uefi() -> bool {
    let mut kind = 0;
    // SAFETY: writes one integer.
    unsafe { GetFirmwareType(&mut kind) != 0 && kind == FirmwareTypeUefi }
}

/// The loader this computer's firmware starts from `EFI\BOOT`.
pub fn loader() -> &'static str {
    let (mut process, mut native) = (0u16, 0u16);
    // SAFETY: writes two integers; the pseudo handle needs no closing.
    let known = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) != 0 };
    if known && native == IMAGE_FILE_MACHINE_ARM64 {
        "BOOTAA64.EFI"
    } else {
        "BOOTX64.EFI"
    }
}

#[derive(Deserialize)]
struct Made {
    disk: u32,
    sector: u64,
    loader: String,
    media: String,
}

impl Plan {
    /// Makes room, copies the installer and registers it to start on the
    /// next restart. On any failure the installer partitions are removed
    /// again; space already freed stays unallocated.
    pub fn apply(&self, progress: &Progress) -> Result<String, String> {
        progress.begin(Stage::Preparing, 0);
        let (loader_bytes, media_bytes) = self.image.partition_sizes();
        let mut values = self.target.identity();
        values.extend([
            ("PROCMON_OPERATION", "stage".to_string()),
            ("PROCMON_BYTES", self.bytes().to_string()),
            ("PROCMON_LOADER_BYTES", loader_bytes.to_string()),
            ("PROCMON_MEDIA_BYTES", media_bytes.to_string()),
        ]);
        let json = windows_shell::run(SCRIPT, &values)?;
        let made: Made = serde_json::from_str(&json)
            .map_err(|err| format!("Couldn't read what Windows created: {err}"))?;
        self.fill(&made, progress).map_err(|err| {
            let undone = match remove() {
                Ok(_) => "The installer was removed again.".to_string(),
                Err(detail) => format!("Removing the installer also failed: {detail}"),
            };
            let freed = if self.target.is_volume() {
                format!(
                    " The space freed from {} stays unallocated.",
                    self.target.volume()
                )
            } else {
                String::new()
            };
            format!("{err} {undone}{freed}")
        })?;
        Ok("The installer is ready and starts on the next restart. In the installer, use the unallocated space on this disk. Do not let it erase the whole disk: that removes Windows.".into())
    }

    fn fill(&self, made: &Made, progress: &Progress) -> Result<(), String> {
        let disk = open_disk(made.disk)?;
        let id = |text: &str| {
            gpt::guid_bytes(text).ok_or("Windows reported an unreadable partition identifier.")
        };
        let partition = super::write(
            &self.image,
            &disk,
            made.sector.max(512),
            id(&made.loader)?,
            id(&made.media)?,
            progress,
        )
        .map_err(|err| err.to_string())?;
        drop(disk);
        if progress.is_cancelled() {
            return Err(WriteError::Cancelled.to_string());
        }
        progress.begin(Stage::Registering, 0);
        register(&partition, loader())
            .map_err(|err| format!("The firmware refused the boot entry: {err}."))
    }
}

/// An installer Procmon put on a disk earlier.
#[derive(Clone, Deserialize)]
pub struct Staged {
    count: u32,
    /// Disk space the installer takes.
    pub bytes: u64,
    pub disk: u32,
    sector: u64,
}

/// The installer on this computer's disks, if there is one.
pub fn staged() -> Result<Option<Staged>, String> {
    let json = windows_shell::run(SCRIPT, &[("PROCMON_OPERATION", "staged".into())])?;
    let found: Staged = serde_json::from_str(&json)
        .map_err(|err| format!("Couldn't read the Windows disk layout: {err}"))?;
    Ok((found.count > 0).then_some(found))
}

/// The raw disk, shared with Windows, which keeps its own volumes open.
fn open_disk(number: u32) -> Result<File, String> {
    File::options()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(format!(r"\\.\PhysicalDrive{number}"))
        .map_err(|err| WriteError::Disk(err).to_string())
}

impl Staged {
    /// Asks the firmware to start this installer on the next restart. The
    /// entry is rebuilt from the disk, so it is right even if partitions
    /// were added or removed since the installer was copied.
    pub fn arm(&self) -> Result<(), String> {
        let disk = open_disk(self.disk)?;
        let sector = self.sector.max(512);
        let kind = gpt::guid_bytes(super::LOADER_TYPE);
        let entry = gpt::entries(&disk, sector)
            .map_err(|err| WriteError::Disk(err).to_string())?
            .into_iter()
            .find(|entry| Some(entry.kind) == kind)
            .ok_or("The installer's loader partition is missing.")?;
        let partition = boot::Partition {
            number: entry.number,
            start: entry.first,
            sectors: entry.sectors(),
            id: entry.id,
        };
        register(&partition, loader())
            .map_err(|err| format!("The firmware refused the boot entry: {err}."))
    }
}

/// Deletes the installer partitions and the boot entry.
pub fn remove() -> Result<String, String> {
    let removed = windows_shell::run(SCRIPT, &[("PROCMON_OPERATION", "unstage".into())])?;
    Ok(match unregister() {
        Ok(()) => removed,
        Err(err) => format!("{removed} Its boot entry couldn't be removed: {err}."),
    })
}

/// Restarts Windows now. A restart, unlike shutting down, always goes
/// through the firmware, which is where the boot entry is read.
pub fn restart() -> Result<(), String> {
    Command::new(windows_shell::system_dir()?.join("shutdown.exe"))
        .args(["/r", "/t", "0"])
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// The namespace of the boot variables every UEFI firmware defines.
const GLOBAL: &str = "{8BE4DF61-93CA-11D2-AA0D-00E098032B8C}";
/// Non-volatile, visible to the boot loader and to the running system.
const ATTRIBUTES: u32 = 7;
/// Entries Procmon looks through. Firmware and Windows number theirs from
/// zero, so a free one is always found long before this.
const SLOTS: u16 = 0x100;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn slot_name(slot: u16) -> String {
    format!("Boot{slot:04X}")
}

fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

/// Lets this process read and write firmware variables. Administrators hold
/// the privilege switched off.
fn enable_firmware_access() -> Result<(), String> {
    // SAFETY: the token is closed before returning; the structures are plain
    // data that outlive the calls.
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return Err(last_error());
        }
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        let name = wide("SeSystemEnvironmentPrivilege");
        let mut granted = LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) != 0;
        if granted {
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // Succeeds even when the token lacks the privilege; the last
            // error tells the two apart.
            granted = AdjustTokenPrivileges(
                token,
                0,
                &privileges,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) != 0
                && GetLastError() != ERROR_NOT_ALL_ASSIGNED;
        }
        let error = last_error();
        CloseHandle(token);
        if granted { Ok(()) } else { Err(error) }
    }
}

/// A firmware variable, or `None` when it does not exist.
fn variable(name: &str) -> Result<Option<Vec<u8>>, String> {
    let (name, namespace) = (wide(name), wide(GLOBAL));
    let mut buffer = vec![0u8; 16 * 1024];
    // SAFETY: NUL-terminated names and a buffer of the stated size.
    let length = unsafe {
        GetFirmwareEnvironmentVariableExW(
            name.as_ptr(),
            namespace.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            std::ptr::null_mut(),
        )
    } as usize;
    if length == 0 {
        // SAFETY: reads the calling thread's last error.
        return match unsafe { GetLastError() } {
            ERROR_ENVVAR_NOT_FOUND => Ok(None),
            _ => Err(last_error()),
        };
    }
    buffer.truncate(length);
    Ok(Some(buffer))
}

/// Writes a firmware variable; empty `data` deletes it.
fn set_variable(name: &str, data: &[u8]) -> Result<(), String> {
    let (name, namespace) = (wide(name), wide(GLOBAL));
    // SAFETY: NUL-terminated names and a buffer of the stated size.
    let written = unsafe {
        SetFirmwareEnvironmentVariableExW(
            name.as_ptr(),
            namespace.as_ptr(),
            data.as_ptr().cast(),
            data.len() as u32,
            ATTRIBUTES,
        )
    };
    if written != 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// The slot holding Procmon's entry, and the first unused one.
fn slots() -> Result<(Option<u16>, Option<u16>), String> {
    let mut free = None;
    for slot in 0..SLOTS {
        match variable(&slot_name(slot))? {
            Some(option) if boot::is_ours(&option) => return Ok((Some(slot), free)),
            None if free.is_none() => free = Some(slot),
            _ => {}
        }
    }
    Ok((None, free))
}

/// Adds the boot entry, last in the boot order so Windows stays the default,
/// and asks the firmware to use it for the next start only.
fn register(partition: &boot::Partition, loader: &str) -> Result<(), String> {
    enable_firmware_access()?;
    let (ours, free) = slots()?;
    let slot = ours
        .or(free)
        .ok_or("there is no room for another boot entry")?;
    set_variable(&slot_name(slot), &boot::load_option(partition, loader))?;
    let order = variable("BootOrder")?.unwrap_or_default();
    set_variable("BootOrder", &boot::order_with(&order, slot))?;
    set_variable("BootNext", &slot.to_le_bytes())
}

fn unregister() -> Result<(), String> {
    enable_firmware_access()?;
    let (Some(slot), _) = slots()? else {
        return Ok(());
    };
    if variable("BootNext")?.as_deref() == Some(&slot.to_le_bytes()[..]) {
        set_variable("BootNext", &[])?;
    }
    if let Some(order) = variable("BootOrder")? {
        set_variable("BootOrder", &boot::order_without(&order, slot))?;
    }
    set_variable(&slot_name(slot), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole workflow against a disposable disk: shrink its volume, copy
    /// `PROCMON_LAB_IMAGE` beside it, register and remove the boot entry.
    #[test]
    #[ignore = "repartitions the disk numbered PROCMON_LAB_DISK_NUMBER"]
    fn lab_stages_and_removes_an_installer() {
        let number: u32 = std::env::var("PROCMON_LAB_DISK_NUMBER")
            .expect("PROCMON_LAB_DISK_NUMBER")
            .parse()
            .expect("a disk number");
        let path = std::env::var("PROCMON_LAB_IMAGE").expect("PROCMON_LAB_IMAGE");
        let image = crate::installer::inspect(path.as_ref(), loader()).expect("a usable image");
        let target = crate::storage::partitions::list()
            .expect("the disk layout")
            .into_iter()
            .find(|target| target.disk == number && target.is_volume())
            .expect("a volume to shrink on the test disk");
        let plan = Plan::new(&image, &target, "1").expect("a plan");
        match plan.apply(&Progress::default()) {
            Ok(_) => {}
            // Without UEFI the last step fails, and everything before it
            // must be undone.
            Err(reason) if !is_uefi() => {
                assert!(staged().unwrap().is_none(), "left behind after: {reason}");
                eprintln!("no UEFI firmware here, rolled back: {reason}");
                return;
            }
            Err(reason) => panic!("{reason}"),
        }
        let found = staged().unwrap().expect("the installer is on the disk");
        assert_eq!((found.disk, found.bytes), (number, image.footprint()));
        let (slot, _) = slots().unwrap();
        let slot = slot.expect("a boot entry");
        assert_eq!(
            variable("BootNext").unwrap().unwrap(),
            slot.to_le_bytes().to_vec()
        );
        let entry = variable(&slot_name(slot)).unwrap().unwrap();
        found.arm().expect("arming again");
        assert_eq!(variable(&slot_name(slot)).unwrap().unwrap(), entry);
        remove().expect("removal");
        assert!(staged().unwrap().is_none());
        assert_eq!(slots().unwrap().0, None);
        assert_eq!(variable("BootNext").unwrap(), None);
    }

    /// Adds and removes a real boot entry. Needs UEFI firmware and an
    /// elevated process: `cargo test -- --ignored firmware`.
    #[test]
    #[ignore = "changes firmware boot variables"]
    fn firmware_keeps_and_forgets_the_boot_entry() {
        if !is_uefi() {
            eprintln!("skipped: this computer does not start through UEFI");
            return;
        }
        enable_firmware_access().expect("firmware access");
        let before = variable("BootOrder")
            .expect("boot order")
            .unwrap_or_default();
        let partition = boot::Partition {
            number: 9,
            start: 2048,
            sectors: 4096,
            id: [7; 16],
        };
        register(&partition, loader()).expect("register");
        let (slot, _) = slots().expect("slots");
        let slot = slot.expect("the entry exists");
        assert_eq!(
            variable(&slot_name(slot)).unwrap().unwrap(),
            boot::load_option(&partition, loader())
        );
        assert_eq!(
            variable("BootOrder").unwrap().unwrap(),
            boot::order_with(&before, slot)
        );
        assert_eq!(
            variable("BootNext").unwrap().unwrap(),
            slot.to_le_bytes().to_vec()
        );
        unregister().expect("unregister");
        assert_eq!(slots().unwrap().0, None);
        assert_eq!(variable("BootNext").unwrap(), None);
        assert_eq!(variable("BootOrder").unwrap().unwrap_or_default(), before);
    }
}

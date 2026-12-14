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

use super::copy::{Blocks as _, Progress, Stage};
use super::plan::Plan;
use super::whole::{self, Chance, Release};
use super::{WriteError, boot, fat, gpt};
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

/// Procmon's boot-time program, built for the firmware of a PC.
#[cfg(target_arch = "x86_64")]
const PROGRAM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/procmon.efi"));
#[cfg(not(target_arch = "x86_64"))]
const PROGRAM: &[u8] = &[];

/// Whether the firmware only starts programs signed for Secure Boot, which
/// Procmon's boot-time program is not.
pub fn secure_boot() -> Result<bool, String> {
    enable_firmware_access()?;
    Ok(variable("SecureBoot")?.is_some_and(|state| state.first() == Some(&1)))
}

impl Plan {
    /// Makes room, copies the installer and registers it. Beside Windows it
    /// starts on the next restart; an install over the whole disk waits
    /// until it is asked for. On any failure the installer partitions are
    /// removed again; space already freed stays unallocated.
    pub fn apply(&self, progress: &Progress) -> Result<String, String> {
        progress.begin(Stage::Preparing, 0);
        let Some(release) = self.release() else {
            let (loader, media) = self.image.partition_sizes();
            let made = self.stage(loader, media, "")?;
            self.undoing(self.fill(&made, progress))?;
            return Ok("The installer is ready and starts on the next restart. In the installer, use the unallocated space on this disk. Do not let it erase the whole disk: that removes Windows.".into());
        };
        if PROGRAM.is_empty() {
            return Err("Erasing a whole disk is only built for x86-64 PCs.".into());
        }
        if secure_boot()? {
            return Err(SECURE_BOOT.into());
        }
        // Before anything on the disk changes.
        release
            .check(&self.image, progress)
            .map_err(|err| err.to_string())?;
        progress.begin(Stage::Preparing, 0);
        let (loader, media) = self.image.store_sizes();
        let made = self.stage(loader, media, "end")?;
        self.undoing(self.fill_whole(&made, release, progress))?;
        Ok(format!(
            "The installer is ready. Nothing has been erased. When your files are backed up, restart into it to erase Disk {} and install {}.",
            made.disk, release.name
        ))
    }

    /// Has Windows make room and the two partitions, sized as given and
    /// placed at the start or the "end" of the free space.
    fn stage(&self, loader: u64, media: u64, place: &str) -> Result<Made, String> {
        let mut values = self.target.identity();
        values.extend([
            ("PROCMON_OPERATION", "stage".to_string()),
            ("PROCMON_BYTES", self.bytes().to_string()),
            ("PROCMON_LOADER_BYTES", loader.to_string()),
            ("PROCMON_MEDIA_BYTES", media.to_string()),
            ("PROCMON_PLACE", place.to_string()),
        ]);
        let json = windows_shell::run(SCRIPT, &values)?;
        serde_json::from_str(&json)
            .map_err(|err| format!("Couldn't read what Windows created: {err}"))
    }

    /// Removes the installer partitions again when filling them failed.
    fn undoing(&self, filled: Result<(), String>) -> Result<(), String> {
        filled.map_err(|err| {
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
        })
    }

    fn fill(&self, made: &Made, progress: &Progress) -> Result<(), String> {
        let disk = open_disk(made.disk)?;
        let partition = super::write(
            &self.image,
            &disk,
            made.sector.max(512),
            made.id(&made.loader)?,
            made.id(&made.media)?,
            progress,
        )
        .map_err(|err| err.to_string())?;
        drop(disk);
        if progress.is_cancelled() {
            return Err(WriteError::Cancelled.to_string());
        }
        progress.begin(Stage::Registering, 0);
        register(&partition, &boot::loader_path(loader()), true)
            .map_err(|err| format!("The firmware refused the boot entry: {err}."))
    }

    /// As [`Self::fill`], for an install over the whole disk. The boot
    /// entry is added but not chosen: only the person can ask for the
    /// restart that erases the disk.
    fn fill_whole(
        &self,
        made: &Made,
        release: &Release,
        progress: &Progress,
    ) -> Result<(), String> {
        let partition = self.write_whole(made, release, progress)?;
        if progress.is_cancelled() {
            return Err(WriteError::Cancelled.to_string());
        }
        progress.begin(Stage::Registering, 0);
        register(&partition, boot::ERASER, false)
            .map_err(|err| format!("The firmware refused the boot entry: {err}."))
    }

    /// Fills the two partitions for an install over the whole disk.
    fn write_whole(
        &self,
        made: &Made,
        release: &Release,
        progress: &Progress,
    ) -> Result<boot::Partition, String> {
        let disk = open_disk(made.disk)?;
        let chance = Chance::new().map_err(|err| format!("No random numbers: {err}."))?;
        whole::write(
            &self.image,
            release,
            &disk,
            made.sector.max(512),
            made.id(&made.loader)?,
            made.id(&made.media)?,
            PROGRAM,
            &chance,
            progress,
        )
        .map_err(|err| err.to_string())
    }
}

impl Made {
    fn id(&self, text: &str) -> Result<[u8; 16], String> {
        gpt::guid_bytes(text)
            .ok_or_else(|| "Windows reported an unreadable partition identifier.".to_owned())
    }
}

/// What to do about Secure Boot, which Procmon cannot turn off.
pub const SECURE_BOOT: &str = "Secure Boot is on, and neither Procmon's boot-time program nor this installer is signed for it. Turn Secure Boot off in the firmware settings, then try again.";

/// An installer Procmon put on a disk earlier.
#[derive(Clone, Deserialize)]
pub struct Staged {
    count: u32,
    /// Disk space the installer takes.
    pub bytes: u64,
    pub disk: u32,
    sector: u64,
    /// Starting it erases the disk: it was put there for an install over
    /// the whole disk.
    #[serde(skip)]
    pub whole: bool,
}

/// The installer on this computer's disks, if there is one.
pub fn staged() -> Result<Option<Staged>, String> {
    let json = windows_shell::run(SCRIPT, &[("PROCMON_OPERATION", "staged".into())])?;
    let mut found: Staged = serde_json::from_str(&json)
        .map_err(|err| format!("Couldn't read the Windows disk layout: {err}"))?;
    if found.count == 0 {
        return Ok(None);
    }
    found.whole = found.loader()?.1;
    Ok(Some(found))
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

/// Loader partitions larger than this are not read to see what they hold.
const LOADER_LIMIT: u64 = 64 * 1024 * 1024;

impl Staged {
    /// The loader partition as the disk's table has it now, and whether
    /// Procmon's boot-time program is on it.
    fn loader(&self) -> Result<(boot::Partition, bool), String> {
        let disk = open_disk(self.disk)?;
        let sector = self.sector.max(512);
        let kind = gpt::guid_bytes(super::LOADER_TYPE);
        let entry = gpt::entries(&disk, sector)
            .map_err(|err| WriteError::Disk(err).to_string())?
            .into_iter()
            .find(|entry| Some(entry.kind) == kind)
            .ok_or("The installer's loader partition is missing.")?;
        let length = entry.sectors() * sector;
        let mut whole = false;
        if length <= LOADER_LIMIT {
            let mut contents = vec![0u8; length as usize];
            disk.read_at(entry.first * sector, &mut contents)
                .map_err(|err| WriteError::Disk(err).to_string())?;
            whole = fat::Volume::open(&contents[..])
                .is_some_and(|volume| volume.has_file(&contents[..], whole::PROGRAM));
        }
        let partition = boot::Partition {
            number: entry.number,
            start: entry.first,
            sectors: entry.sectors(),
            id: entry.id,
        };
        Ok((partition, whole))
    }

    /// Asks the firmware to start this installer on the next restart. The
    /// entry is rebuilt from the disk, so it is right even if partitions
    /// were added or removed since the installer was copied.
    pub fn arm(&self) -> Result<(), String> {
        let (partition, whole) = self.loader()?;
        if whole && secure_boot()? {
            return Err(SECURE_BOOT.into());
        }
        let path = if whole {
            boot::ERASER.to_owned()
        } else {
            boot::loader_path(loader())
        };
        register(&partition, &path, true)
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

/// Adds the boot entry for the program at `path`, last in the boot order
/// so Windows stays the default. With `next` the firmware is asked to use
/// it for the next start only; without, a choice made earlier is withdrawn.
fn register(partition: &boot::Partition, path: &str, next: bool) -> Result<(), String> {
    enable_firmware_access()?;
    let (ours, free) = slots()?;
    let slot = ours
        .or(free)
        .ok_or("there is no room for another boot entry")?;
    set_variable(&slot_name(slot), &boot::load_option(partition, path))?;
    let order = variable("BootOrder")?.unwrap_or_default();
    set_variable("BootOrder", &boot::order_with(&order, slot))?;
    if next {
        set_variable("BootNext", &slot.to_le_bytes())
    } else if variable("BootNext")?.as_deref() == Some(&slot.to_le_bytes()[..]) {
        set_variable("BootNext", &[])
    } else {
        Ok(())
    }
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

    /// An install over the whole disk, up to the restart: shrink the
    /// disposable disk's volume, put `PROCMON_LAB_IMAGE` and everything
    /// that goes with it at the end, and read it all back.
    #[test]
    #[ignore = "repartitions the disk numbered PROCMON_LAB_DISK_NUMBER"]
    fn lab_stages_a_whole_disk_install() {
        use sha2::{Digest as _, Sha256};
        let number: u32 = std::env::var("PROCMON_LAB_DISK_NUMBER")
            .expect("PROCMON_LAB_DISK_NUMBER")
            .parse()
            .expect("a disk number");
        let path = std::env::var("PROCMON_LAB_IMAGE").expect("PROCMON_LAB_IMAGE");
        let image = crate::installer::inspect(path.as_ref(), loader()).expect("a usable image");
        // The fixture stands in for a release: one that is what it says.
        let contents = std::fs::read(&path).expect("the image");
        let digest: String = Sha256::digest(&contents)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let release: &'static Release = Box::leak(Box::new(Release {
            name: "Fixture 1.0",
            label: "Test Installer",
            made: "2026120214424700",
            size: contents.len() as u64,
            digest: Box::leak(digest.into_boxed_str()),
        }));
        let target = crate::storage::partitions::list()
            .expect("the disk layout")
            .into_iter()
            .find(|target| target.disk == number && target.is_volume())
            .expect("a volume to shrink on the test disk");
        // A file-backed disk is no NVMe drive, which is all that stands
        // between it and a real plan.
        assert!(target.whole_disk().is_err());
        assert_eq!(
            target.volumes().len(),
            2,
            "one volume: {}",
            target.volumes()
        );
        let volume = target
            .identity()
            .into_iter()
            .find(|(name, _)| *name == "PROCMON_PART_GUID")
            .and_then(|(_, id)| gpt::guid_bytes(&id))
            .expect("the volume's identifier");
        let plan = Plan::over(&image, &target, release);
        let progress = Progress::default();
        release
            .check(&image, &progress)
            .expect("the published image");
        let (loader_bytes, media_bytes) = image.store_sizes();
        let made = plan
            .stage(loader_bytes, media_bytes, "end")
            .expect("the installer's partitions");
        let partition = plan
            .write_whole(&made, release, &progress)
            .unwrap_or_else(|reason| panic!("{reason}"));

        let found = staged().unwrap().expect("the installer is on the disk");
        assert!(found.whole, "an installer that erases the disk");
        assert_eq!(
            (found.disk, found.bytes),
            (number, loader_bytes + media_bytes)
        );
        let (again, whole) = found.loader().expect("the loader partition");
        assert_eq!((again, whole), (partition, true));

        // What the firmware and the installer will read from the loader
        // partition, through the raw disk.
        let disk = open_disk(number).expect("the disk");
        let sector = made.sector.max(512);
        let mut loader_image = vec![0u8; (partition.sectors * sector) as usize];
        disk.read_at(partition.start * sector, &mut loader_image)
            .expect("the loader partition");
        let fat = fat::Volume::open(&loader_image[..]).expect("a FAT file system");
        let read = |path: &[&str]| {
            fat.file(&loader_image[..], path)
                .unwrap_or_else(|| panic!("{path:?} is missing"))
        };
        assert_eq!(read(whole::PROGRAM), PROGRAM);
        assert!(PROGRAM.starts_with(b"MZ") && PROGRAM.len() > 4096);
        let list = read(whole::LIST);
        let named = super::super::erase::Plan::parse(&list).expect("a list");
        assert!(named.names(&volume), "the volume is to be removed");
        assert!(!named.names(&partition.id), "the loader is not");
        let table = gpt::read(&disk, sector).expect("the partition table");
        assert_eq!(named.disk, table.disk);
        assert_eq!(list.len(), 36 + (table.entries.len() - 2) * 16);
        let answers: serde_json::Value =
            serde_json::from_slice(&read(&["user_configuration.json"])).expect("the answers");
        let space = &answers["omarchy_install"]["free_space_plan"];
        assert_eq!(space["disk"], whole::DISK);
        assert_eq!(space["root_end_b"], partition.start * sector);
        assert_eq!(read(&["defer-provisioning"]), b"");
        // The installer partition comes right after, to the end of what
        // the volume gave up.
        let media = table
            .entries
            .iter()
            .find(|entry| Some(entry.kind) == gpt::guid_bytes(crate::installer::MEDIA_TYPE))
            .expect("the installer partition");
        assert_eq!(media.first, partition.start + partition.sectors);
        let mut head = vec![0u8; 512];
        disk.read_at(media.first * sector, &mut head)
            .expect("the installer partition");
        assert_eq!(&head[3..11], b"EXFAT   ");
        drop(disk);

        // Where the firmware can be asked: the entry is there but not
        // chosen until the restart is asked for.
        if is_uefi() && secure_boot() == Ok(false) {
            register(&partition, boot::ERASER, false).expect("the boot entry");
            let slot = slots().unwrap().0.expect("a boot entry");
            assert_eq!(
                variable(&slot_name(slot)).unwrap().unwrap(),
                boot::load_option(&partition, boot::ERASER)
            );
            assert_eq!(variable("BootNext").unwrap(), None);
            found.arm().expect("choosing it");
            assert_eq!(
                variable("BootNext").unwrap().unwrap(),
                slot.to_le_bytes().to_vec()
            );
            assert_eq!(
                variable(&slot_name(slot)).unwrap().unwrap(),
                boot::load_option(&partition, boot::ERASER)
            );
        } else {
            eprintln!(
                "no boot entry: UEFI {}, Secure Boot {:?}",
                is_uefi(),
                secure_boot()
            );
        }
        remove().expect("removal");
        assert!(staged().unwrap().is_none());
        if is_uefi() {
            assert_eq!(slots().unwrap().0, None);
            assert_eq!(variable("BootNext").unwrap(), None);
        }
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
        let path = boot::loader_path(loader());
        register(&partition, &path, true).expect("register");
        let (slot, _) = slots().expect("slots");
        let slot = slot.expect("the entry exists");
        assert_eq!(
            variable(&slot_name(slot)).unwrap().unwrap(),
            boot::load_option(&partition, &path)
        );
        assert_eq!(
            variable("BootOrder").unwrap().unwrap(),
            boot::order_with(&before, slot)
        );
        assert_eq!(
            variable("BootNext").unwrap().unwrap(),
            slot.to_le_bytes().to_vec()
        );
        // The entry for a whole-disk install is kept but not chosen.
        register(&partition, boot::ERASER, false).expect("register without choosing");
        assert_eq!(slots().unwrap().0, Some(slot));
        assert_eq!(
            variable(&slot_name(slot)).unwrap().unwrap(),
            boot::load_option(&partition, boot::ERASER)
        );
        assert_eq!(variable("BootNext").unwrap(), None);
        unregister().expect("unregister");
        assert_eq!(slots().unwrap().0, None);
        assert_eq!(variable("BootNext").unwrap(), None);
        assert_eq!(variable("BootOrder").unwrap().unwrap_or_default(), before);
    }
}

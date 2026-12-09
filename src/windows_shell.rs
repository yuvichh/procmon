//! Run a bundled script with the system copy of Windows PowerShell. User and
//! device values travel as environment variables, never as PowerShell source.
use std::os::windows::{ffi::OsStringExt, process::CommandExt};
use std::path::PathBuf;
use std::process::Command;

pub fn system_dir() -> Result<PathBuf, String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 32768];
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len == 0 || len >= buffer.len() {
        return Err("Couldn't locate the Windows system directory".into());
    }
    Ok(std::ffi::OsString::from_wide(&buffer[..len]).into())
}

pub fn run(script: &str, values: &[(&str, String)]) -> Result<String, String> {
    let output = Command::new(system_dir()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("$ErrorActionPreference='Stop'; $env:PSModulePath=[IO.Path]::Combine($PSHOME,'Modules'); [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); try {{ {script} }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"))
        .envs(values.iter().map(|(name, value)| (*name, value)))
        .output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn open_disk_management() -> Result<(), String> {
    let system = system_dir()?;
    Command::new(system.join("mmc.exe"))
        .arg(system.join("diskmgmt.msc"))
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn open_recycle_bin() -> Result<(), String> {
    let system = system_dir()?;
    let windows = system.parent().ok_or("Missing Windows directory")?;
    Command::new(windows.join("explorer.exe"))
        .arg("shell:RecycleBinFolder")
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

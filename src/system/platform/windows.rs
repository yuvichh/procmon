//! One native snapshot per sampling pass, shared by all processes.
use std::collections::HashMap;
use std::mem::{offset_of, size_of};
use std::path::PathBuf;

use ntapi::ntexapi::{
    NtQuerySystemInformation, SYSTEM_PROCESS_INFORMATION, SYSTEM_THREAD_INFORMATION,
    SystemProcessInformation,
};

use super::{TaskCounters, ThreadRunState, ThreadSample};
use crate::units::{Pid, Ratio, ThreadId};

#[derive(Default)]
pub struct ProcessProbe {
    entries: HashMap<Pid, (TaskCounters, Vec<ThreadSample>)>,
}

impl ProcessProbe {
    pub fn new() -> Self {
        let mut result = Self::default();
        let mut buffer = vec![0u64; 32768];
        let mut length = 0;
        loop {
            let capacity = size_of_val(buffer.as_slice()) as u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    buffer.as_mut_ptr().cast(),
                    capacity,
                    &mut length,
                )
            };
            if status == 0 {
                break;
            }
            if status as u32 != 0xC0000004 || capacity >= 256 << 20 {
                return result;
            }
            buffer.resize((length as usize).div_ceil(8).max(buffer.len() * 2), 0);
        }
        let base = buffer.as_ptr().cast::<u8>();
        let mut pos = 0;
        let end = (length as usize).min(size_of_val(buffer.as_slice()));
        let header = offset_of!(SYSTEM_PROCESS_INFORMATION, Threads);
        while end - pos >= header {
            // The final Threads member is a variable-length array, including
            // zero entries. Read header fields individually before the array.
            let ptr = unsafe { base.add(pos).cast::<SYSTEM_PROCESS_INFORMATION>() };
            let (next, count, pid, faults) = unsafe {
                (
                    (&raw const (*ptr).NextEntryOffset).read_unaligned() as usize,
                    (&raw const (*ptr).NumberOfThreads).read_unaligned(),
                    (&raw const (*ptr).UniqueProcessId).read_unaligned() as usize as u32,
                    (&raw const (*ptr).PageFaultCount).read_unaligned(),
                )
            };
            let span = if next == 0 { end - pos } else { next };
            if span > end - pos
                || span < header
                || count as usize > (span - header) / size_of::<SYSTEM_THREAD_INFORMATION>()
            {
                break;
            }
            let mut threads = Vec::with_capacity(count as usize);
            let mut switches = 0u64;
            for i in 0..count as usize {
                // Bounds checked against this process's record above.
                let t = unsafe {
                    base.add(pos + header + i * size_of::<SYSTEM_THREAD_INFORMATION>())
                        .cast::<SYSTEM_THREAD_INFORMATION>()
                        .read_unaligned()
                };
                let state = match t.ThreadState {
                    1 | 2 | 3 | 7 => ThreadRunState::Running,
                    4 => ThreadRunState::Halted,
                    5 if matches!(t.WaitReason, 5 | 12) => ThreadRunState::Stopped,
                    5 => ThreadRunState::Waiting,
                    _ => ThreadRunState::Unknown,
                };
                switches += u64::from(t.ContextSwitches);
                let ticks = unsafe { *t.KernelTime.QuadPart() + *t.UserTime.QuadPart() };
                threads.push(ThreadSample {
                    id: ThreadId(t.ClientId.UniqueThread as usize as u64),
                    name: None,
                    state,
                    cpu: Ratio::ZERO,
                    cpu_seconds: Some(ticks as f64 / 1e7),
                });
            }
            result.entries.insert(
                Pid(pid),
                (
                    TaskCounters {
                        page_faults: faults.into(),
                        context_switches: switches,
                        threads: count,
                        ..Default::default()
                    },
                    threads,
                ),
            );
            if next == 0 {
                break;
            }
            pos += next;
        }
        result
    }

    pub fn task_counters(&self, pid: Pid) -> Option<TaskCounters> {
        Some(self.entries.get(&pid)?.0)
    }
    pub fn threads(&mut self, pid: Pid, _: u32) -> Option<Vec<ThreadSample>> {
        Some(self.entries.remove(&pid)?.1)
    }
}

pub fn executable_path(pid: Pid) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let mut path = vec![0; 32768];
    let mut length = path.len() as u32;
    let ok = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid.0);
        if handle.is_null() {
            return None;
        }
        let ok = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut length);
        CloseHandle(handle);
        ok
    };
    (ok != 0).then(|| std::ffi::OsString::from_wide(&path[..length as usize]).into())
}

/// Non-invasive snapshots through the Windows SDK's console debugger.
fn debugger_report(pid: Pid, commands: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let tools = std::env::var_os("ProgramFiles(x86)")
        .map(PathBuf::from)
        .ok_or("Couldn't locate Windows Debugging Tools")?;
    let debugger = tools.join(r"Windows Kits\10\Debuggers\x64\cdb.exe");
    if !debugger.is_file() {
        return Err(
            "Install Debugging Tools for Windows (Windows SDK) to inspect file handles and user-mode stacks.".into(),
        );
    }
    let output = std::process::Command::new(debugger)
        .creation_flags(0x08000000)
        .args(["-pv", "-p", &pid.0.to_string(), "-c", commands])
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!(
            "{text}\n{}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

pub fn power() -> Option<String> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut p = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut p) } == 0 {
        return None;
    }
    let source = match p.ACLineStatus {
        0 => "Battery",
        1 => "AC power",
        _ => "Power source unknown",
    };
    Some(if p.BatteryLifePercent <= 100 {
        format!("{}% · {source}", p.BatteryLifePercent)
    } else {
        source.into()
    })
}

pub fn memory_details() -> Vec<(&'static str, crate::units::Bytes)> {
    use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
    let mut p = PERFORMANCE_INFORMATION::default();
    if unsafe { GetPerformanceInfo(&mut p, size_of::<PERFORMANCE_INFORMATION>() as u32) } == 0 {
        return vec![];
    }
    [
        ("System cache", p.SystemCache),
        ("Paged kernel", p.KernelPaged),
        ("Nonpaged kernel", p.KernelNonpaged),
        ("Committed", p.CommitTotal),
    ]
    .map(|(key, pages)| (key, crate::units::Bytes(pages as u64 * p.PageSize as u64)))
    .to_vec()
}

pub fn sleep_requests() -> Result<String, String> {
    crate::windows_shell::run(
        r#"& "$PSHOME\..\..\powercfg.exe" /requests; if ($LASTEXITCODE -ne 0) { throw 'Windows requires Administrator access to list power requests.' }"#,
        &[],
    )
}

pub fn stacks(pid: Pid) -> Result<String, String> {
    debugger_report(pid, "~* kb;qd")
}

pub fn open_files(pid: Pid) -> Result<String, String> {
    let endpoints = crate::windows_shell::run(
        r#"
        $owner = [uint32]$env:PROCMON_PID
        Get-NetTCPConnection -OwningProcess $owner -ErrorAction SilentlyContinue | ForEach-Object { "TCP  $($_.LocalAddress):$($_.LocalPort)  $($_.RemoteAddress):$($_.RemotePort)  $($_.State)" }
        Get-NetUDPEndpoint -OwningProcess $owner -ErrorAction SilentlyContinue | ForEach-Object { "UDP  $($_.LocalAddress):$($_.LocalPort)" }
    "#,
        &[("PROCMON_PID", pid.0.to_string())],
    )?;
    let files = debugger_report(pid, "!handle 0 4 File;qd").unwrap_or_else(|e| e);
    Ok(format!("{endpoints}\n{files}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_snapshot_contains_the_current_thread() {
        let pid = Pid(std::process::id());
        let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let mut probe = ProcessProbe::new();
        assert!(probe.task_counters(pid).unwrap().threads > 0);
        assert!(
            probe
                .threads(pid, 0)
                .unwrap()
                .iter()
                .any(|t| t.id.0 == u64::from(tid))
        );
    }
}

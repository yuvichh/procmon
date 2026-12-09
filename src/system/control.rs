//! Acting on processes: asking them to quit, or killing them.

use std::fmt;
use std::io;

use crate::units::Pid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// `SIGTERM`: ask the process to shut down cleanly.
    Terminate,
    /// `SIGKILL`: stop it immediately; unsaved work is lost.
    Kill,
    Pause,
    Resume,
}

#[derive(Debug)]
pub enum SignalError {
    /// PID 0/1 and Procmon itself are never signalled.
    Protected,
    NotPermitted,
    NoSuchProcess,
    Other(io::Error),
}

impl fmt::Display for SignalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignalError::Protected => write!(f, "this process is protected"),
            SignalError::NotPermitted => {
                write!(
                    f,
                    "permission denied — it belongs to another user or to the system"
                )
            }
            SignalError::NoSuchProcess => write!(f, "the process has already exited"),
            SignalError::Other(err) => err.fmt(f),
        }
    }
}

pub fn send(pid: Pid, signal: Signal) -> Result<(), SignalError> {
    if pid.0 <= 1 || pid.0 == std::process::id() {
        return Err(SignalError::Protected);
    }
    deliver(pid, signal)
}

#[cfg(unix)]
fn deliver(pid: Pid, signal: Signal) -> Result<(), SignalError> {
    let raw = match signal {
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
        Signal::Pause => libc::SIGSTOP,
        Signal::Resume => libc::SIGCONT,
    };
    let pid = libc::pid_t::try_from(pid.0).map_err(|_| SignalError::NoSuchProcess)?;
    // SAFETY: `kill` has no memory-safety preconditions.
    if unsafe { libc::kill(pid, raw) } == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    Err(match err.raw_os_error() {
        Some(libc::EPERM) => SignalError::NotPermitted,
        Some(libc::ESRCH) => SignalError::NoSuchProcess,
        _ => SignalError::Other(err),
    })
}

#[cfg(windows)]
fn deliver(pid: Pid, signal: Signal) -> Result<(), SignalError> {
    use ntapi::ntpsapi::{NtResumeProcess, NtSuspendProcess};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    if pid.0 <= 4 {
        return Err(SignalError::Protected);
    }
    let access = match signal {
        Signal::Terminate => 0,
        Signal::Kill => PROCESS_TERMINATE,
        Signal::Pause | Signal::Resume => PROCESS_SUSPEND_RESUME,
    };
    // Keep the process object alive during window enumeration and delivery.
    let handle = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid.0) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(5) => SignalError::NotPermitted,
            Some(87) => SignalError::NoSuchProcess,
            _ => SignalError::Other(err),
        });
    }
    let run = || {
        let mut critical = 0;
        if unsafe { IsProcessCritical(handle, &mut critical) } == 0 || critical != 0 {
            return Err(SignalError::Protected);
        }
        match signal {
            Signal::Terminate => {
                struct Request {
                    pid: u32,
                    sent: bool,
                }
                unsafe extern "system" fn close_window(hwnd: HWND, param: LPARAM) -> i32 {
                    let request = unsafe { &mut *(param as *mut Request) };
                    let mut owner = 0;
                    unsafe {
                        GetWindowThreadProcessId(hwnd, &mut owner);
                        if owner == request.pid && IsWindowVisible(hwnd) != 0 {
                            request.sent |= PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0;
                        }
                    }
                    1
                }
                let mut request = Request {
                    pid: pid.0,
                    sent: false,
                };
                unsafe {
                    EnumWindows(Some(close_window), (&raw mut request) as LPARAM);
                }
                if !request.sent {
                    return Err(SignalError::Other(io::Error::other(
                        "no application window accepted the close request",
                    )));
                }
            }
            Signal::Kill => {
                if unsafe { TerminateProcess(handle, 1) } == 0 {
                    return Err(SignalError::Other(io::Error::last_os_error()));
                }
            }
            Signal::Pause | Signal::Resume => {
                let status = unsafe {
                    if signal == Signal::Pause {
                        NtSuspendProcess(handle.cast())
                    } else {
                        NtResumeProcess(handle.cast())
                    }
                };
                if status < 0 {
                    return Err(SignalError::Other(io::Error::from_raw_os_error(unsafe {
                        ntapi::ntrtl::RtlNtStatusToDosError(status)
                    }
                        as i32)));
                }
            }
        }
        Ok(())
    };
    let result = run();
    unsafe {
        CloseHandle(handle);
    }
    result
}

#[cfg(not(any(unix, windows)))]
fn deliver(_pid: Pid, _signal: Signal) -> Result<(), SignalError> {
    Err(SignalError::Other(io::Error::new(
        io::ErrorKind::Unsupported,
        "signals are not supported on this platform",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_to_signal_init_or_itself() {
        assert!(matches!(
            send(Pid(1), Signal::Terminate),
            Err(SignalError::Protected)
        ));
        assert!(matches!(
            send(Pid(0), Signal::Kill),
            Err(SignalError::Protected)
        ));
        let me = Pid(std::process::id());
        assert!(matches!(
            send(me, Signal::Kill),
            Err(SignalError::Protected)
        ));
    }

    #[test]
    fn terminates_a_child_process() {
        let mut child = if cfg!(windows) {
            std::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
        } else {
            std::process::Command::new("sleep").arg("30").spawn()
        }
        .unwrap();
        send(
            Pid(child.id()),
            if cfg!(windows) {
                Signal::Kill
            } else {
                Signal::Terminate
            },
        )
        .unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
    }
}

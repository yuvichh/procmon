//! OS-specific probes that go beyond what `sysinfo` offers.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
pub struct ProcessProbe;

#[cfg(unix)]
impl ProcessProbe {
    pub fn new() -> Self {
        Self
    }
    pub fn task_counters(&self, pid: crate::units::Pid) -> Option<TaskCounters> {
        task_counters(pid)
    }
    pub fn threads(&mut self, pid: crate::units::Pid, hint: u32) -> Option<Vec<ThreadSample>> {
        threads(pid, hint)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn memory_breakdown() -> Option<crate::system::snapshot::MemoryBreakdown> {
    None
}

use crate::units::{Bytes, Ratio, ThreadId};

/// Cumulative kernel counters for one task. Differencing two readings gives rates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskCounters {
    pub syscalls: u64,
    pub context_switches: u64,
    pub mach_messages: u64,
    pub page_faults: u64,
    pub idle_wakeups: u64,
    pub threads: u32,
    pub footprint: Option<Bytes>,
}

/// Extra room in thread-list buffers for threads spawned between asking how
/// many threads a task has and listing them.
pub const THREAD_SLACK: u32 = 16;

#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "some thread states have no native equivalent")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThreadRunState {
    Uninterruptible,
    Stopped,
    Running,
    Waiting,
    Halted,
    Unknown,
}

impl ThreadRunState {
    pub fn label(self) -> &'static str {
        match self {
            ThreadRunState::Running => "Running",
            ThreadRunState::Waiting => "Waiting",
            ThreadRunState::Uninterruptible => "Blocked",
            ThreadRunState::Stopped => "Stopped",
            ThreadRunState::Halted => "Halted",
            ThreadRunState::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ThreadSample {
    pub id: ThreadId,
    pub name: Option<String>,
    pub state: ThreadRunState,
    /// Share of one core this thread used recently.
    pub cpu: Ratio,
    /// Cumulative CPU time on systems that report ticks instead of a recent load.
    pub cpu_seconds: Option<f64>,
}

use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

use super::{TaskCounters, ThreadRunState, ThreadSample};
use crate::units::{Pid, Ratio, ThreadId};

/// Fields after the parenthesized comm. A thread name may itself contain
/// spaces, closing parentheses, or newlines.
fn stat_fields(stat: &str) -> Option<(&str, Vec<&str>)> {
    let (identity, fields) = stat.rsplit_once(") ")?;
    Some((
        identity.split_once('(')?.1,
        fields.split_ascii_whitespace().collect(),
    ))
}

fn read_stat(path: impl AsRef<std::path::Path>) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|s| String::from_utf8_lossy(&s).into_owned())
}

pub fn task_counters(pid: Pid) -> Option<TaskCounters> {
    let stat = read_stat(format!("/proc/{}/stat", pid.0))?;
    let (_, fields) = stat_fields(&stat)?;
    let number = |i: usize| fields.get(i)?.parse::<u64>().ok();
    Some(TaskCounters {
        threads: number(17)?.try_into().ok()?,
        page_faults: number(7)?.saturating_add(number(9)?),
        ..Default::default()
    })
}

pub fn threads(pid: Pid, _: u32) -> Option<Vec<ThreadSample>> {
    static HZ: OnceLock<f64> = OnceLock::new();
    let hz = *HZ.get_or_init(|| unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64);
    let entries = fs::read_dir(format!("/proc/{}/task", pid.0)).ok()?;
    Some(
        entries
            .flatten()
            .filter_map(|entry| {
                let id = ThreadId(entry.file_name().to_str()?.parse().ok()?);
                let stat = read_stat(entry.path().join("stat"))?;
                let (name, fields) = stat_fields(&stat)?;
                let state = match *fields.first()? {
                    "R" => ThreadRunState::Running,
                    "S" | "I" => ThreadRunState::Waiting,
                    "D" => ThreadRunState::Uninterruptible,
                    "T" | "t" => ThreadRunState::Stopped,
                    "Z" | "X" => ThreadRunState::Halted,
                    _ => ThreadRunState::Unknown,
                };
                let ticks = fields
                    .get(11)?
                    .parse::<u64>()
                    .ok()?
                    .saturating_add(fields.get(12)?.parse().ok()?);
                Some(ThreadSample {
                    id,
                    name: Some(name.into()),
                    state,
                    cpu: Ratio::ZERO,
                    cpu_seconds: (hz > 0.).then(|| ticks as f64 / hz),
                })
            })
            .collect(),
    )
}

pub fn executable_path(pid: Pid) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{}/exe", pid.0)).ok()
}

pub fn stacks(pid: Pid) -> Result<String, String> {
    let mut lines = Vec::new();
    for t in fs::read_dir(format!("/proc/{}/task", pid.0))
        .map_err(|e| e.to_string())?
        .flatten()
    {
        let dir = t.path();
        let stack = fs::read_to_string(dir.join("stack"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                fs::read_to_string(dir.join("wchan"))
                    .ok()
                    .filter(|s| !matches!(s.trim(), "" | "0"))
            });
        if let Some(stack) = stack {
            lines.push(format!(
                "Thread {}\n{}",
                t.file_name().to_string_lossy(),
                stack.trim()
            ));
        }
    }
    if lines.is_empty() {
        Err("No kernel stacks or wait channels are readable for this process.".into())
    } else {
        Ok(lines.join("\n\n"))
    }
}

pub fn power() -> Option<String> {
    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let dir = entry.path();
        if fs::read_to_string(dir.join("type"))
            .ok()
            .as_deref()
            .map(str::trim)
            != Some("Battery")
        {
            continue;
        }
        let level = fs::read_to_string(dir.join("capacity")).ok()?;
        let status = fs::read_to_string(dir.join("status")).unwrap_or_default();
        return Some(format!("{}% · {}", level.trim(), status.trim()));
    }
    None
}

pub fn memory_details() -> Vec<(&'static str, crate::units::Bytes)> {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let label = match key {
                "AnonPages" => "Anonymous",
                "Cached" => "Page cache",
                "Slab" => "Kernel slab",
                "Buffers" => "Buffers",
                _ => return None,
            };
            Some((
                label,
                crate::units::Bytes(
                    value
                        .split_whitespace()
                        .next()?
                        .parse::<u64>()
                        .ok()?
                        .saturating_mul(1024),
                ),
            ))
        })
        .collect()
}

pub fn sleep_requests() -> Result<String, String> {
    let out = std::process::Command::new("/usr/bin/systemd-inhibit")
        .args(["--list", "--no-pager"])
        .output()
        .map_err(|e| format!("Could not query systemd inhibitors: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

pub fn open_files(pid: Pid) -> Result<String, String> {
    let mut files = Vec::new();
    for f in fs::read_dir(format!("/proc/{}/fd", pid.0))
        .map_err(|e| e.to_string())?
        .flatten()
    {
        if let Ok(path) = fs::read_link(f.path()) {
            files.push((
                f.file_name().to_string_lossy().parse::<u64>().unwrap_or(0),
                path,
            ));
        }
    }
    files.sort_by_key(|(fd, _)| *fd);
    let mut text = format!("{} open descriptors\n", files.len());
    for (fd, path) in files.iter().take(300) {
        text.push_str(&format!("\n{fd}   {}", path.display()));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_live_process_and_its_threads() {
        let me = Pid(std::process::id());
        assert!(task_counters(me).unwrap().threads > 0);
        assert!(!threads(me, 0).unwrap().is_empty());
        assert!(executable_path(me).is_some());
        assert_eq!(
            stat_fields("17 (worker ) thread) R 0").unwrap().0,
            "worker ) thread"
        );
    }
}

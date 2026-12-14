//! Removing the installer Procmon left on the disk after the running system
//! was installed from it, and giving its space to that system.
//!
//! Procmon for Windows keeps a whole-disk install's installer in two
//! partitions at the end of the disk, which the new system cannot use until
//! they are gone. The work is done by one shell script, run as root.

#[cfg(target_os = "linux")]
use std::io::Write as _;
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};

use crate::units::Bytes;

/// Finds the installer, and removes it. See the script for what it prints.
const SCRIPT: &str = include_str!("reclaim.sh");

/// An installer still on this computer's disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    /// Disk space it takes.
    pub bytes: u64,
    /// The disk as Linux names it: `nvme0n1`.
    pub disk: String,
    /// The system can take the space, rather than it being left unallocated.
    pub grows: bool,
    /// Growing the system needs the password its disk is locked with.
    pub locked: bool,
}

impl Leftover {
    /// Reads what the script's `find` printed.
    fn parse(output: &str) -> Option<Self> {
        let mut words = output.split_whitespace();
        let found = Self {
            bytes: words.next()?.parse().ok()?,
            disk: words.next()?.to_owned(),
            locked: words.next()? == "locked",
            grows: words.next()? == "grows",
        };
        words.next().is_none().then_some(found)
    }
}

#[cfg(target_os = "linux")]
fn script(operation: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", SCRIPT, "procmon", operation]);
    command
}

/// The installer on this computer's disks, if there is one.
#[cfg(target_os = "linux")]
pub fn find() -> Option<Leftover> {
    let output = script("find").stderr(Stdio::null()).output().ok()?;
    Leftover::parse(&String::from_utf8_lossy(&output.stdout))
}

/// What became of the space, in words, from what the script's `remove`
/// printed.
fn outcome(output: &str) -> String {
    let mut sizes = output
        .split_whitespace()
        .map(|word| word.parse::<u64>().unwrap_or(0));
    match (sizes.next(), sizes.next()) {
        (Some(_), Some(grown)) if grown > 0 => format!(
            "Removed the installer. This system has {} more room.",
            Bytes(grown).decimal()
        ),
        (Some(removed), _) => format!(
            "Removed the installer. Its {} are unallocated.",
            Bytes(removed).decimal()
        ),
        _ => "Removed the installer.".to_owned(),
    }
}

/// For when the desktop cannot ask for administrator rights.
#[cfg(target_os = "linux")]
const TERMINAL: &str = "In a terminal, `sudo procmon --remove-installer` does the same.";

/// Removes the installer as root. `password` unlocks the disk when the
/// system is to grow into the space; `None` lets the script ask for it
/// itself, on a terminal.
#[cfg(target_os = "linux")]
fn run(mut command: Command, password: Option<&str>) -> Result<String, String> {
    command.stdout(Stdio::piped());
    match password {
        // From the app: the password goes in and what went wrong comes back.
        Some(_) => command.stdin(Stdio::piped()).stderr(Stdio::piped()),
        // On a terminal the script asks and complains there itself.
        None => command.stdin(Stdio::inherit()).stderr(Stdio::inherit()),
    };
    let mut child = command
        .spawn()
        .map_err(|err| format!("Couldn't ask for administrator rights: {err}. {TERMINAL}"))?;
    if let (Some(password), Some(mut input)) = (password, child.stdin.take()) {
        // Closed at once, so nothing waits for more.
        writeln!(input, "{password}").ok();
    }
    let output = child.wait_with_output().map_err(|err| err.to_string())?;
    if output.status.success() {
        return Ok(outcome(&String::from_utf8_lossy(&output.stdout)));
    }
    let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    // What pkexec answers when nobody agreed, or nobody could be asked.
    let refused = output.status.code() == Some(126)
        || said.contains("Not authorized")
        || said.contains("authentication agent");
    Err(if refused {
        format!("Administrator rights were not given. {TERMINAL}")
    } else if said.is_empty() {
        "Removing the installer failed.".to_owned()
    } else {
        said
    })
}

/// Removes the installer from the app, which asks for administrator rights
/// through the desktop.
#[cfg(target_os = "linux")]
pub fn remove(password: &str) -> Result<String, String> {
    let mut command = Command::new("pkexec");
    command.args(["/bin/sh", "-c", SCRIPT, "procmon", "remove"]);
    run(command, Some(password))
}

/// Removes the installer from a terminal, as `procmon --remove-installer`.
/// Returns the process's exit code.
#[cfg(target_os = "linux")]
pub fn remove_from_terminal() -> i32 {
    let Some(found) = find() else {
        println!("There is no installer on this computer's disks.");
        return 0;
    };
    // SAFETY: asks the kernel for a number.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!(
            "Removing the installer needs administrator rights: sudo procmon --remove-installer"
        );
        return 1;
    }
    println!(
        "Removing the installer from {} ({}).",
        found.disk,
        Bytes(found.bytes).decimal()
    );
    match run(script("remove"), None) {
        Ok(done) => {
            println!("{done}");
            0
        }
        Err(why) => {
            eprintln!("{why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_script_found() {
        assert_eq!(
            Leftover::parse("6454509568 nvme0n1 locked grows\n"),
            Some(Leftover {
                bytes: 6_454_509_568,
                disk: "nvme0n1".into(),
                grows: true,
                locked: true,
            })
        );
        let plain = Leftover::parse("1048576 sda open stays").unwrap();
        assert!(!plain.grows && !plain.locked);
        for nothing in [
            "",
            "\n",
            "nvme0n1",
            "many nvme0n1 open grows",
            "1 sda open grows more",
        ] {
            assert_eq!(Leftover::parse(nothing), None, "{nothing:?}");
        }
    }

    #[test]
    fn says_what_became_of_the_space() {
        assert!(outcome("6454509568 7528251392\n").contains("7.53 GB more room"));
        assert!(outcome("6454509568 0\n").contains("6.45 GB are unallocated"));
        assert_eq!(outcome(""), "Removed the installer.");
    }

    /// The script is one argument of a command, which has a size limit, and
    /// must be valid for the plainest shell.
    #[test]
    fn script_is_small_and_plain() {
        assert!(SCRIPT.len() < 16 * 1024);
        assert!(SCRIPT.starts_with("#!/bin/sh\n"));
        assert!(!SCRIPT.contains("[["));
    }
}

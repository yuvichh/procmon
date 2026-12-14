//! Procmon's step between Windows and an installer that takes the whole disk.
//!
//! Windows cannot remove the partitions it is running from. When someone
//! asks Procmon to replace Windows, Procmon leaves a list of those partitions
//! on its loader partition and points its boot entry at this program. It
//! runs once the computer restarts, before any operating system: it checks
//! the list against the disk, asks one last time, clears those entries from
//! both copies of the partition table, and starts the installer's own loader.
//!
//! Without a list it only starts the installer's loader.

#![cfg_attr(target_os = "uefi", no_std, no_main)]
#![cfg_attr(not(target_os = "uefi"), allow(dead_code))]

mod plan;
mod table;

#[cfg(target_os = "uefi")]
mod firmware;
#[cfg(target_os = "uefi")]
mod start;

#[cfg(not(target_os = "uefi"))]
fn main() {
    eprintln!("This program runs from the firmware. Build it with --target x86_64-unknown-uefi.");
}

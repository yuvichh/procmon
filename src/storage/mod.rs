//! Disk usage: volume listing, directory scanning and treemap layout.

pub mod cleanup;
mod scan;
mod trash;
mod tree;
pub mod treemap;
mod volumes;

pub use scan::{ScanError, ScanProgress, scan};
pub use trash::move_to_trash;
pub use tree::{Category, FileTree, NodeId};
pub use volumes::{Volume, list_volumes};

#[cfg(any(windows, test))]
pub mod partitions;
#[cfg(any(target_os = "linux", test))]
pub mod reclaim;

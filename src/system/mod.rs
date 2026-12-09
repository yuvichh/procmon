//! Live system telemetry: sampling, platform probes and the shared [`Monitor`] model.

pub mod control;
mod monitor;
pub mod network;
mod platform;
pub mod query;
mod sampler;
pub mod snapshot;
mod trends;

pub use monitor::Monitor;
pub use platform::{ThreadRunState, ThreadSample, executable_path};

#[cfg(any(target_os = "linux", windows))]
pub use platform::{open_files, sleep_requests, stacks};

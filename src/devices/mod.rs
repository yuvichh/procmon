//! Connected hardware and loaded drivers.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod model;
#[cfg(windows)]
mod windows;

pub use model::{Device, DeviceClass, DeviceStatus, Driver, Inventory};

/// Collects the current device inventory. Slow (hundreds of milliseconds);
/// call from a background thread.
pub fn collect() -> Inventory {
    #[cfg(target_os = "macos")]
    {
        macos::collect()
    }
    #[cfg(target_os = "linux")]
    {
        linux::collect()
    }
    #[cfg(windows)]
    {
        windows::collect()
    }
}

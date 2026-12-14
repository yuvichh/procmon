//! Copying part of an image file into a partition and reading it back.

use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use super::WriteError;
use super::image::Extent;

/// A disk, read and written at byte offsets. Raw disks take whole sectors only.
pub trait Blocks: Sync {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
}

impl Blocks for File {
    #[cfg(unix)]
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, buffer, offset)
    }

    #[cfg(unix)]
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, data, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buffer.len() {
            let position = offset + done as u64;
            match std::os::windows::fs::FileExt::seek_read(self, &mut buffer[done..], position) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => done += read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut done = 0;
        while done < data.len() {
            let position = offset + done as u64;
            match std::os::windows::fs::FileExt::seek_write(self, &data[done..], position) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => done += written,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        self.sync_all()
    }
}

/// What is copied: part of the image file, or bytes prepared in memory.
pub enum Source<'a> {
    File(&'a File, Extent),
    Memory(&'a [u8]),
}

impl Source<'_> {
    fn length(&self) -> u64 {
        match self {
            Source::File(_, extent) => extent.length,
            Source::Memory(bytes) => bytes.len() as u64,
        }
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        match self {
            Source::File(file, extent) => file.read_at(extent.offset + offset, buffer),
            Source::Memory(bytes) => {
                let start = offset as usize;
                buffer.copy_from_slice(&bytes[start..start + buffer.len()]);
                Ok(())
            }
        }
    }
}

/// One partition of a disk. Reads and writes outside it are refused, so a
/// wrong offset can never reach another partition.
pub struct Region<'a> {
    disk: &'a dyn Blocks,
    start: u64,
    length: u64,
}

impl<'a> Region<'a> {
    pub fn new(disk: &'a dyn Blocks, start: u64, length: u64) -> Self {
        Self {
            disk,
            start,
            length,
        }
    }

    fn check(&self, offset: u64, length: usize) -> io::Result<u64> {
        match offset.checked_add(length as u64) {
            Some(end) if end <= self.length => Ok(self.start + offset),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outside the installer partition",
            )),
        }
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.disk.write_at(self.check(offset, data.len())?, data)
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.disk.read_at(self.check(offset, buffer.len())?, buffer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Making room and creating the partitions.
    Preparing,
    Copying,
    Checking,
    /// Adding the boot entry.
    Registering,
    /// Comparing the image with what its publisher released.
    Verifying,
}

/// Shared between the worker and the page that shows how far it is.
#[derive(Default)]
pub struct Progress {
    stage: AtomicU8,
    done: AtomicU64,
    total: AtomicU64,
    cancelled: AtomicBool,
}

impl Progress {
    pub fn begin(&self, stage: Stage, total: u64) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        self.stage.store(stage as u8, Ordering::Relaxed);
    }

    pub fn stage(&self) -> Stage {
        match self.stage.load(Ordering::Relaxed) {
            1 => Stage::Copying,
            2 => Stage::Checking,
            3 => Stage::Registering,
            4 => Stage::Verifying,
            _ => Stage::Preparing,
        }
    }

    /// Bytes handled in this stage, and how many there are.
    pub fn bytes(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub(super) fn advance(&self, bytes: u64) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

const CHUNK: usize = 4 * 1024 * 1024;
/// The start of a partition is what identifies its contents, so it is
/// written last: an interrupted copy leaves nothing that looks complete.
const HEAD: u64 = 1024 * 1024;

/// `(offset, length)` pieces covering `start..end`.
fn pieces(start: u64, end: u64) -> impl Iterator<Item = (u64, usize)> {
    (start..end)
        .step_by(CHUNK)
        .map(move |offset| (offset, (end - offset).min(CHUNK as u64) as usize))
}

pub fn copy(
    source: &Source,
    region: &Region,
    sector: u64,
    progress: &Progress,
) -> Result<(), WriteError> {
    let head = HEAD.min(source.length());
    let mut buffer = vec![0u8; CHUNK];
    for (offset, length) in pieces(head, source.length()).chain(pieces(0, head)) {
        if progress.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        // Raw disks take whole sectors: pad the last piece with zeros.
        let padded = length.next_multiple_of(sector as usize);
        buffer[length..padded].fill(0);
        source
            .read(offset, &mut buffer[..length])
            .map_err(WriteError::Image)?;
        region
            .write(offset, &buffer[..padded])
            .map_err(WriteError::Disk)?;
        progress.advance(length as u64);
    }
    Ok(())
}

pub fn verify(
    source: &Source,
    region: &Region,
    sector: u64,
    progress: &Progress,
) -> Result<(), WriteError> {
    let mut expected = vec![0u8; CHUNK];
    let mut found = vec![0u8; CHUNK];
    for (offset, length) in pieces(0, source.length()) {
        if progress.is_cancelled() {
            return Err(WriteError::Cancelled);
        }
        let padded = length.next_multiple_of(sector as usize);
        source
            .read(offset, &mut expected[..length])
            .map_err(WriteError::Image)?;
        region
            .read(offset, &mut found[..padded])
            .map_err(WriteError::Disk)?;
        if expected[..length] != found[..length] {
            return Err(WriteError::Mismatch);
        }
        progress.advance(length as u64);
    }
    Ok(())
}

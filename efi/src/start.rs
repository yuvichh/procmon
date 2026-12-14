//! The program itself: what the firmware starts.

use core::ffi::c_void;
use core::ptr::{null, null_mut};
use core::slice;

use crate::firmware::*;
use crate::plan::{self, Plan};
use crate::table;

/// The installer's own loader, on the partition this program started from.
const LOADER: &str = "\\EFI\\BOOT\\BOOTX64.EFI";
/// The partition table as it was, kept beside the list.
const BACKUP: &str = "\\EFI\\PROCMON\\TABLE.BAK";

#[unsafe(no_mangle)]
extern "efiapi" fn efi_main(image: Handle, system: *mut SystemTable) -> Status {
    let firmware = Firmware { image, system };
    // The firmware restarts a boot program it thinks has hung after five
    // minutes. Waiting for an answer is not hanging.
    unsafe { (firmware.boot().set_watchdog)(0, 0, 0, null()) };
    firmware.run()
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

struct Firmware {
    image: Handle,
    system: *mut SystemTable,
}

/// Why nothing was removed.
enum Stop {
    /// The person did not press Y.
    Declined,
    Problem(&'static str),
}

impl Firmware {
    fn run(&self) -> Status {
        let Some(loaded) = self.protocol::<LoadedImage>(self.image, &LOADED_IMAGE) else {
            return LOAD_ERROR;
        };
        let device = unsafe { (*loaded).device };

        let mut list = [0u8; 36 + plan::LIMIT * 16 + 1];
        let length = self.read(device, plan::PATH, &mut list);
        if length > 0 {
            match self.erase(device, &list[..length]) {
                Ok(0) => {}
                Ok(_) => self.say("\nDone. Starting the installer...\n"),
                Err(Stop::Declined) => {
                    self.say("\nNothing was changed. Starting Windows...\n");
                    self.pause(3);
                    return ABORTED;
                }
                Err(Stop::Problem(why)) => {
                    self.say("\nProcmon did not change this disk: ");
                    self.say(why);
                    self.say(".\nStarting Windows...\n");
                    self.pause(15);
                    return ABORTED;
                }
            }
        }

        let status = self.chain(device);
        self.say("\nThe installer's loader could not be started.\n");
        self.pause(15);
        status
    }

    /// Removes the listed partitions from the disk `device` is a partition
    /// of. Returns how many it removed: none when they are already gone.
    fn erase(&self, device: Handle, list: &[u8]) -> Result<usize, Stop> {
        let plan = Plan::parse(list).ok_or(Stop::Problem("its list of partitions is damaged"))?;
        let (whole, disk, own) = self
            .disk(device)
            .ok_or(Stop::Problem("the disk it started from was not found"))?;
        let media = unsafe { &*(*disk).media };
        let block = media.block as usize;
        if !media.present
            || media.partition
            || media.read_only
            || !block.is_power_of_two()
            || !(512..=4096).contains(&block)
        {
            return Err(Stop::Problem("the disk cannot be written"));
        }
        let read = |at: u64, into: &mut [u8]| unsafe {
            ((*disk).read)(disk, media.id, at, into.len(), into.as_mut_ptr()) == SUCCESS
        };
        let write = |at: u64, from: &[u8]| unsafe {
            ((*disk).write)(disk, media.id, at, from.len(), from.as_ptr()) == SUCCESS
        };
        let unreadable = Stop::Problem("its partition table could not be read");

        let first = self.pages(block).ok_or(Stop::Problem("out of memory"))?;
        if !read(1, first) {
            return Err(unreadable);
        }
        let primary =
            table::header(first).ok_or(Stop::Problem("it has no valid partition table"))?;
        if primary.disk != plan.disk {
            return Err(Stop::Problem("this is not the disk Procmon prepared"));
        }
        let array = primary.array();
        let entries = self
            .pages(array.next_multiple_of(block))
            .ok_or(Stop::Problem("out of memory"))?;
        if !read(primary.entries, entries) || !primary.signed(&entries[..array]) {
            return Err(unreadable);
        }
        // Never the partition this program and the installer are on.
        let doomed = |id: &[u8]| plan.names(id) && id != own;
        let count = table::count(&entries[..array], primary.entry, doomed);
        if count == 0 {
            return Ok(0);
        }

        // The copy at the end of the disk has to be sound before either is
        // changed: afterwards the two must say the same thing.
        let second = self.pages(block).ok_or(Stop::Problem("out of memory"))?;
        if primary.other <= 1 || primary.other > media.last || !read(primary.other, second) {
            return Err(unreadable);
        }
        let backup = table::header(second).ok_or(Stop::Problem(
            "the second copy of its partition table is damaged",
        ))?;
        if backup.disk != primary.disk
            || backup.count != primary.count
            || backup.entry != primary.entry
        {
            return Err(Stop::Problem(
                "the two copies of its partition table disagree",
            ));
        }

        // A partition made after Procmon wrote its list would be left in the
        // way of the new system, with Windows already gone.
        let known =
            |kind: &[u8], id: &[u8]| plan.names(id) || plan::KEPT.iter().any(|kept| kept == kind);
        if table::strangers(&entries[..array], primary.entry, known) > 0 {
            return Err(Stop::Problem(
                "its partitions have changed since Procmon prepared it. Remove the installer in Procmon and add it again",
            ));
        }

        // The installer was told where to install by the name Linux gives a
        // computer's only NVMe drive. With a second one, that name could be
        // the other drive's.
        let alone = self
            .protocol::<u8>(whole, &DEVICE_PATH)
            .is_some_and(|path| nvme(path))
            && self.nvme_drives() == Some(1);
        if !alone {
            return Err(Stop::Problem(
                "it has to be this computer's only NVMe drive",
            ));
        }

        unsafe { ((*(*self.system).output).clear)((*self.system).output) };
        self.say("Procmon\n\n");
        self.say("Windows and everything else on this disk is about to be erased\n");
        self.say("to make room for the new system. Partitions to remove: ");
        self.number(count);
        self.say("\nThis cannot be undone.\n\n");
        self.say("Press Y to erase the disk and start the installer.\n");
        self.say("Press any other key to keep everything and start Windows.\n");
        if !matches!(self.key(), 0x59 | 0x79) {
            return Err(Stop::Declined);
        }
        self.say("\nRemoving...\n");

        // Kept for someone repairing the disk by hand. The removal does not
        // depend on it, and the partitions' contents are not touched here.
        self.keep(device, first, &entries[..array]);

        let entries = &mut entries[..array.next_multiple_of(block)];
        table::remove(&mut entries[..array], primary.entry, doomed);
        let failed = Stop::Problem("writing failed part way. Its partition table may need repair");
        table::seal(second, backup.size, &entries[..array]);
        if !write(backup.entries, entries) || !write(primary.other, second) {
            return Err(failed);
        }
        table::seal(first, primary.size, &entries[..array]);
        if !write(primary.entries, entries) || !write(1, first) {
            return Err(failed);
        }
        unsafe { ((*disk).flush)(disk) };
        Ok(count)
    }

    /// How many whole NVMe drives the firmware knows of, or `None` when it
    /// would not list its drives.
    fn nvme_drives(&self) -> Option<usize> {
        let room = self.pages(DRIVES * size_of::<Handle>())?;
        let mut size = room.len();
        // Every handle that is a disk or a partition of one.
        let status = unsafe {
            (self.boot().locate_handle)(2, &BLOCK_IO, null(), &mut size, room.as_mut_ptr().cast())
        };
        if status != SUCCESS {
            return None;
        }
        let handles = unsafe {
            slice::from_raw_parts(room.as_ptr().cast::<Handle>(), size / size_of::<Handle>())
        };
        let mut drives = 0;
        for &handle in handles {
            let Some(block) = self.protocol::<BlockIo>(handle, &BLOCK_IO) else {
                continue;
            };
            let whole = unsafe { !(*(*block).media).partition };
            if whole
                && self
                    .protocol::<u8>(handle, &DEVICE_PATH)
                    .is_some_and(|path| nvme(path))
            {
                drives += 1;
            }
        }
        Some(drives)
    }

    /// The whole disk `device` is a partition of, as a handle and as a
    /// disk, and that partition's identifier as the table stores it.
    fn disk(&self, device: Handle) -> Option<(Handle, *mut BlockIo, [u8; 16])> {
        let path = self.protocol::<u8>(device, &DEVICE_PATH)?;
        let mut whole = [0u8; 512];
        let mut at = 0;
        let own = loop {
            let node = unsafe { slice::from_raw_parts(path.add(at), 4) };
            let length = usize::from(u16::from_le_bytes([node[2], node[3]]));
            if node[0] == 0x7F || length < 4 || at + length + 4 > whole.len() {
                return None;
            }
            let node = unsafe { slice::from_raw_parts(path.add(at), length) };
            // A hard drive partition, named by its identifier.
            if node[0] == 4 && node[1] == 1 && length >= 42 && node[41] == 2 {
                break <[u8; 16]>::try_from(&node[24..40]).ok()?;
            }
            whole[at..at + length].copy_from_slice(node);
            at += length;
        };
        whole[at..at + 4].copy_from_slice(&[0x7F, 0xFF, 4, 0]);

        let mut rest = whole.as_ptr();
        let mut handle = null_mut();
        let status = unsafe { (self.boot().locate_device_path)(&BLOCK_IO, &mut rest, &mut handle) };
        // Only the disk itself will do, not something further up its path.
        if status != SUCCESS || unsafe { *rest } != 0x7F {
            return None;
        }
        Some((handle, self.protocol::<BlockIo>(handle, &BLOCK_IO)?, own))
    }

    /// Starts the installer's loader from `device`. Returns only if that
    /// failed or the loader gave up.
    fn chain(&self, device: Handle) -> Status {
        let Some(path) = self.protocol::<u8>(device, &DEVICE_PATH) else {
            return LOAD_ERROR;
        };
        let mut full = [0u8; 768];
        let mut at = 0;
        loop {
            let node = unsafe { slice::from_raw_parts(path.add(at), 4) };
            let length = usize::from(u16::from_le_bytes([node[2], node[3]]));
            if node[0] == 0x7F {
                break;
            }
            if length < 4 || at + length > 512 {
                return LOAD_ERROR;
            }
            full[at..at + length]
                .copy_from_slice(unsafe { slice::from_raw_parts(path.add(at), length) });
            at += length;
        }
        let name = wide::<64>(LOADER);
        let bytes = (LOADER.len() + 1) * 2;
        full[at..at + 4].copy_from_slice(&[4, 4, (bytes + 4) as u8, 0]);
        for (index, unit) in name[..=LOADER.len()].iter().enumerate() {
            full[at + 4 + index * 2..at + 6 + index * 2].copy_from_slice(&unit.to_le_bytes());
        }
        at += 4 + bytes;
        full[at..at + 4].copy_from_slice(&[0x7F, 0xFF, 4, 0]);

        let mut next = null_mut();
        let status = unsafe {
            (self.boot().load_image)(false, self.image, full.as_ptr(), null(), 0, &mut next)
        };
        if status != SUCCESS {
            return status;
        }
        unsafe { (self.boot().start_image)(next, null_mut(), null_mut()) }
    }

    /// Reads a file from `device` into `buffer`. Returns the bytes read:
    /// none when there is no such file.
    fn read(&self, device: Handle, name: &str, buffer: &mut [u8]) -> usize {
        let Some(file) = self.open(device, name, READ) else {
            return 0;
        };
        let mut size = buffer.len();
        let status = unsafe { ((*file).read)(file, &mut size, buffer.as_mut_ptr()) };
        unsafe { ((*file).close)(file) };
        if status == SUCCESS { size } else { 0 }
    }

    /// Saves the partition table as it was. Failing to is not an error.
    fn keep(&self, device: Handle, header: &[u8], entries: &[u8]) {
        let Some(file) = self.open(device, BACKUP, READ | WRITE | CREATE) else {
            return;
        };
        for part in [header, entries] {
            let mut size = part.len();
            unsafe { ((*file).write)(file, &mut size, part.as_ptr()) };
        }
        unsafe { ((*file).close)(file) };
    }

    fn open(&self, device: Handle, name: &str, mode: u64) -> Option<*mut File> {
        let volume = self.protocol::<FileSystem>(device, &FILE_SYSTEM)?;
        let mut root = null_mut();
        if unsafe { ((*volume).open_volume)(volume, &mut root) } != SUCCESS {
            return None;
        }
        let mut file = null_mut();
        let status = unsafe { ((*root).open)(root, &mut file, wide::<64>(name).as_ptr(), mode, 0) };
        unsafe { ((*root).close)(root) };
        (status == SUCCESS).then_some(file)
    }

    fn boot(&self) -> &BootServices {
        unsafe { &*(*self.system).boot }
    }

    fn protocol<T>(&self, handle: Handle, guid: &Guid) -> Option<*mut T> {
        let mut interface: *mut c_void = null_mut();
        let status = unsafe { (self.boot().handle_protocol)(handle, guid, &mut interface) };
        (status == SUCCESS && !interface.is_null()).then_some(interface.cast())
    }

    /// Whole pages of memory, zeroed, which is aligned enough for any disk.
    fn pages(&self, bytes: usize) -> Option<&'static mut [u8]> {
        let mut address = 0u64;
        // Any address, as loader data.
        let status =
            unsafe { (self.boot().allocate_pages)(0, 2, bytes.div_ceil(4096), &mut address) };
        if status != SUCCESS || address == 0 {
            return None;
        }
        let memory = unsafe { slice::from_raw_parts_mut(address as *mut u8, bytes) };
        memory.fill(0);
        Some(memory)
    }

    fn say(&self, text: &str) {
        let output = unsafe { (*self.system).output };
        let mut line = [0u16; 96];
        let mut used = 0;
        for byte in text.bytes() {
            if byte == b'\n' {
                line[used] = u16::from(b'\r');
                used += 1;
            }
            line[used] = u16::from(byte);
            used += 1;
            if used >= line.len() - 3 {
                line[used] = 0;
                unsafe { ((*output).write)(output, line.as_ptr()) };
                used = 0;
            }
        }
        line[used] = 0;
        unsafe { ((*output).write)(output, line.as_ptr()) };
    }

    fn number(&self, mut value: usize) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.say(core::str::from_utf8(&digits[at..]).unwrap_or(""));
    }

    /// Waits for a key and returns its character: zero for keys without one.
    fn key(&self) -> u16 {
        let input = unsafe { (*self.system).input };
        // Anything typed before the question was on screen is not an answer.
        unsafe { ((*input).reset)(input, false) };
        let mut key = Key {
            scan: 0,
            character: 0,
        };
        loop {
            let (event, mut which) = (unsafe { (*input).key_ready }, 0);
            unsafe { (self.boot().wait_for_event)(1, &event, &mut which) };
            if unsafe { ((*input).read_key)(input, &mut key) } == SUCCESS {
                return key.character;
            }
        }
    }

    fn pause(&self, seconds: usize) {
        unsafe { (self.boot().stall)(seconds * 1_000_000) };
    }
}

/// More disks and partitions than a computer has.
const DRIVES: usize = 2048;

/// Whether a device path leads through an NVMe drive.
fn nvme(path: *const u8) -> bool {
    let mut at = 0;
    while at < 4096 {
        let node = unsafe { slice::from_raw_parts(path.add(at), 4) };
        let length = usize::from(u16::from_le_bytes([node[2], node[3]]));
        // The end of the path, or one that is not a path at all.
        if node[0] == 0x7F || length < 4 {
            break;
        }
        // A messaging node naming an NVMe namespace.
        if node[0] == 3 && node[1] == 0x17 {
            return true;
        }
        at += length;
    }
    false
}

/// Text as the firmware takes it: 16-bit units ending in a zero.
fn wide<const N: usize>(text: &str) -> [u16; N] {
    let mut units = [0u16; N];
    for (unit, byte) in units[..N - 1].iter_mut().zip(text.bytes()) {
        *unit = u16::from(byte);
    }
    units
}

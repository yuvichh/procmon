//! The parts of the UEFI interface this program calls, as the firmware lays
//! them out. Fields it does not call are kept only to hold their place.

use core::ffi::c_void;

pub type Handle = *mut c_void;
pub type Status = usize;

pub const SUCCESS: Status = 0;
const ERROR: Status = 1 << (usize::BITS - 1);
pub const LOAD_ERROR: Status = ERROR | 1;
pub const ABORTED: Status = ERROR | 21;

#[repr(C)]
pub struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

pub const LOADED_IMAGE: Guid = Guid(
    0x5B1B31A1,
    0x9562,
    0x11D2,
    [0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);
pub const DEVICE_PATH: Guid = Guid(
    0x09576E91,
    0x6D3F,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);
pub const BLOCK_IO: Guid = Guid(
    0x964E5B21,
    0x6459,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);
pub const FILE_SYSTEM: Guid = Guid(
    0x964E5B22,
    0x6459,
    0x11D2,
    [0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B],
);

#[repr(C)]
pub struct TableHeader {
    signature: u64,
    revision: u32,
    size: u32,
    crc: u32,
    reserved: u32,
}

#[repr(C)]
pub struct SystemTable {
    header: TableHeader,
    vendor: *const u16,
    revision: u32,
    input_handle: Handle,
    pub input: *mut TextInput,
    output_handle: Handle,
    pub output: *mut TextOutput,
    error_handle: Handle,
    error: *mut TextOutput,
    runtime: *mut c_void,
    pub boot: *mut BootServices,
}

#[repr(C)]
pub struct Key {
    pub scan: u16,
    pub character: u16,
}

#[repr(C)]
pub struct TextInput {
    pub reset: unsafe extern "efiapi" fn(*mut TextInput, bool) -> Status,
    pub read_key: unsafe extern "efiapi" fn(*mut TextInput, *mut Key) -> Status,
    pub key_ready: *mut c_void,
}

#[repr(C)]
pub struct TextOutput {
    reset: usize,
    pub write: unsafe extern "efiapi" fn(*mut TextOutput, *const u16) -> Status,
    test: usize,
    query_mode: usize,
    set_mode: usize,
    set_attribute: usize,
    pub clear: unsafe extern "efiapi" fn(*mut TextOutput) -> Status,
}

#[repr(C)]
pub struct BootServices {
    header: TableHeader,
    raise_priority: usize,
    restore_priority: usize,
    pub allocate_pages: unsafe extern "efiapi" fn(u32, u32, usize, *mut u64) -> Status,
    free_pages: usize,
    memory_map: usize,
    allocate_pool: usize,
    free_pool: usize,
    create_event: usize,
    set_timer: usize,
    pub wait_for_event: unsafe extern "efiapi" fn(usize, *const *mut c_void, *mut usize) -> Status,
    signal_event: usize,
    close_event: usize,
    check_event: usize,
    install_protocol: usize,
    reinstall_protocol: usize,
    uninstall_protocol: usize,
    pub handle_protocol: unsafe extern "efiapi" fn(Handle, *const Guid, *mut *mut c_void) -> Status,
    reserved: usize,
    register_notify: usize,
    pub locate_handle: unsafe extern "efiapi" fn(
        u32,
        *const Guid,
        *const c_void,
        *mut usize,
        *mut Handle,
    ) -> Status,
    pub locate_device_path:
        unsafe extern "efiapi" fn(*const Guid, *mut *const u8, *mut Handle) -> Status,
    install_table: usize,
    pub load_image: unsafe extern "efiapi" fn(
        bool,
        Handle,
        *const u8,
        *const c_void,
        usize,
        *mut Handle,
    ) -> Status,
    pub start_image: unsafe extern "efiapi" fn(Handle, *mut usize, *mut *mut u16) -> Status,
    exit: usize,
    unload_image: usize,
    exit_boot_services: usize,
    monotonic_count: usize,
    pub stall: unsafe extern "efiapi" fn(usize) -> Status,
    pub set_watchdog: unsafe extern "efiapi" fn(usize, u64, usize, *const u16) -> Status,
}

#[repr(C)]
pub struct LoadedImage {
    revision: u32,
    parent: Handle,
    system: *mut SystemTable,
    pub device: Handle,
}

#[repr(C)]
pub struct Media {
    pub id: u32,
    removable: bool,
    pub present: bool,
    pub partition: bool,
    pub read_only: bool,
    write_caching: bool,
    pub block: u32,
    align: u32,
    pub last: u64,
}

#[repr(C)]
pub struct BlockIo {
    revision: u64,
    pub media: *const Media,
    reset: usize,
    pub read: unsafe extern "efiapi" fn(*mut BlockIo, u32, u64, usize, *mut u8) -> Status,
    pub write: unsafe extern "efiapi" fn(*mut BlockIo, u32, u64, usize, *const u8) -> Status,
    pub flush: unsafe extern "efiapi" fn(*mut BlockIo) -> Status,
}

#[repr(C)]
pub struct FileSystem {
    revision: u64,
    pub open_volume: unsafe extern "efiapi" fn(*mut FileSystem, *mut *mut File) -> Status,
}

pub const READ: u64 = 1;
pub const WRITE: u64 = 2;
pub const CREATE: u64 = 1 << 63;

#[repr(C)]
pub struct File {
    revision: u64,
    pub open: unsafe extern "efiapi" fn(*mut File, *mut *mut File, *const u16, u64, u64) -> Status,
    pub close: unsafe extern "efiapi" fn(*mut File) -> Status,
    delete: usize,
    pub read: unsafe extern "efiapi" fn(*mut File, *mut usize, *mut u8) -> Status,
    pub write: unsafe extern "efiapi" fn(*mut File, *mut usize, *const u8) -> Status,
}

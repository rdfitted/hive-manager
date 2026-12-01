use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, FILETIME, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
};

const LOCKFILE_FAIL_IMMEDIATELY: u32 = 1;
const LOCKFILE_EXCLUSIVE_LOCK: u32 = 2;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const SYNCHRONIZE: u32 = 0x0010_0000;

// Win32 OVERLAPPED layout. Use one byte beyond the bounded owner record.
#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: RawHandle,
}

impl Overlapped {
    fn slot() -> Self {
        Self {
            internal: 0,
            internal_high: 0,
            offset: 65_536,
            offset_high: 0,
            event: std::ptr::null_mut(),
        }
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn LockFileEx(
        file: RawHandle,
        flags: u32,
        reserved: u32,
        length_low: u32,
        length_high: u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn UnlockFileEx(
        file: RawHandle,
        reserved: u32,
        length_low: u32,
        length_high: u32,
        overlapped: *mut Overlapped,
    ) -> i32;
}

pub(super) fn share_slot(options: &mut OpenOptions) {
    // Keep the locked file from being replaced by a second file at the same path.
    options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
}

pub(super) fn try_lock(file: &File) -> io::Result<bool> {
    let mut region = Overlapped::slot();
    // The file is opened synchronously and the range is valid beyond EOF.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_FAIL_IMMEDIATELY | LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut region,
        )
    };
    if locked != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Ok(false)
    } else {
        Err(error)
    }
}

pub(super) fn unlock(file: &File) {
    let mut region = Overlapped::slot();
    // Drop of the owning handle is the backstop if explicit unlock fails.
    unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut region) };
}

pub(super) fn process_identity(pid: u32) -> Option<u64> {
    // Query the PID and creation time, so stale records cannot be attributed
    // to a new process that reused a previous holder's PID.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut times: [FILETIME; 4] = unsafe { std::mem::zeroed() };
    let [creation, exit, kernel, user] = &mut times;
    let raw = handle.as_raw_handle();
    if unsafe { WaitForSingleObject(raw, 0) } != WAIT_TIMEOUT
        || unsafe { GetProcessTimes(raw, creation, exit, kernel, user) } == 0
    {
        return None;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

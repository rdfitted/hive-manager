use serde::Serialize;
use std::{io, time::{Duration, Instant}};

#[cfg(not(test))]
pub(crate) const INTERVAL: Duration = Duration::from_secs(2);
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SampleState {
    Fresh,
    Stale,
    Unknown,
}

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub(crate) available_bytes: u64,
    pub(crate) observed_at: Instant,
}

pub(crate) fn snapshot(sample: Option<Sample>, now: Instant) -> (SampleState, Option<u64>) {
    match sample {
        Some(sample) if now.saturating_duration_since(sample.observed_at) <= MAX_SAMPLE_AGE => {
            (SampleState::Fresh, Some(sample.available_bytes))
        }
        Some(_) => (SampleState::Stale, None),
        None => (SampleState::Unknown, None),
    }
}

pub(crate) struct PhysicalMemory {
    pub(crate) total_bytes: u64,
    pub(crate) available_bytes: u64,
}

#[cfg(windows)]
pub(crate) fn physical_memory() -> io::Result<PhysicalMemory> {
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
    }

    let mut buffer = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        ..MemoryStatusEx::default()
    };
    // SAFETY: the writable buffer has the ABI layout and length required by Win32.
    let succeeded = unsafe { GlobalMemoryStatusEx(&mut buffer) } != 0;
    if !succeeded {
        return Err(io::Error::last_os_error());
    }
    Ok(PhysicalMemory { total_bytes: buffer.total_phys, available_bytes: buffer.avail_phys })
}

#[cfg(not(windows))]
pub(crate) fn physical_memory() -> io::Result<PhysicalMemory> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "physical memory sampling requires Windows"))
}

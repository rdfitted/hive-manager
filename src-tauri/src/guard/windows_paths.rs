//! Expand Windows filename aliases while retaining the requested directory route.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

type NameLookup = unsafe extern "system" fn(*const u16, *mut u16, u32) -> u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLongPathNameW(path: *const u16, output: *mut u16, size: u32) -> u32;
    #[cfg(test)]
    fn GetShortPathNameW(path: *const u16, output: *mut u16, size: u32) -> u32;
}

pub(super) fn long_path(path: &Path) -> io::Result<PathBuf> {
    lookup(path, GetLongPathNameW)
}

#[cfg(test)]
pub(in crate::guard) fn short_path(path: &Path) -> io::Result<PathBuf> {
    lookup(path, GetShortPathNameW)
}

fn lookup(path: &Path, expand: NameLookup) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(crate::guard::invalid("guard path is not absolute"));
    }
    let mut input: Vec<u16> = path.as_os_str().encode_wide().collect();
    if input.contains(&0) {
        return Err(crate::guard::invalid(
            "guard path contains a null character",
        ));
    }
    input.push(0);
    if input.len() >= 260 {
        let spelling = path
            .to_str()
            .ok_or_else(|| crate::guard::invalid("non-Unicode guard path"))?;
        if !spelling.starts_with(r"\\?\") {
            let verbatim = match spelling.strip_prefix(r"\\") {
                Some(unc) => format!(r"\\?\UNC\{unc}"),
                None => format!(r"\\?\{spelling}"),
            };
            input = verbatim.encode_utf16().chain(std::iter::once(0)).collect();
        }
    }

    let mut buffer = vec![0u16; 512];
    loop {
        // Win32 reads the terminated input and writes at most the supplied buffer length.
        let length =
            unsafe { expand(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        match length {
            0 => return Err(io::Error::last_os_error()),
            length if length < buffer.len() => {
                return Ok(OsString::from_wide(&buffer[..length]).into());
            }
            length if length <= 32_768 => buffer.resize(length, 0),
            _ => {
                return Err(crate::guard::invalid(
                    "Windows guard path exceeds the size limit",
                ))
            }
        }
    }
}

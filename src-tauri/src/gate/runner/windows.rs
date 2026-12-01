//! Native console child with explicit hidden startup and a three-handle inherit list.

use super::WaitError;
use crate::transport::process::ProcessTree;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    SetHandleInformation, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::{Pipes::CreatePipe, Threading::*};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub(crate) struct Child {
    process: OwnedHandle,
    tree: ProcessTree,
}

impl Child {
    #[cfg(test)]
    pub(crate) fn fixture_pid(&self) -> u32 {
        unsafe { GetProcessId(self.process.as_raw_handle()) }
    }

    #[cfg(test)]
    pub(crate) fn fixture_tree(&self) -> &ProcessTree {
        &self.tree
    }

    #[cfg(test)]
    pub(crate) fn kill_root(&mut self) -> io::Result<()> {
        checked(unsafe { TerminateProcess(self.process.as_raw_handle(), 1) })
    }

    pub(crate) fn stop(&mut self) {
        // Explicit termination backs up the job's kill-on-close policy.
        let _ = self.tree.terminate();
    }

    pub(crate) fn wait(&mut self, deadline: Option<Instant>) -> Result<i32, WaitError> {
        let timeout = deadline.map_or(INFINITE, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u128::from(INFINITE - 1)) as u32
        });
        // The owned process handle remains open throughout the wait.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), timeout) } {
            WAIT_OBJECT_0 => {
                let mut status = 0;
                checked(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut status) })?;
                if !self.tree.is_empty().map_err(io::Error::other)? {
                    self.tree.terminate().map_err(io::Error::other)?;
                }
                Ok(status as i32)
            }
            WAIT_TIMEOUT => Err(WaitError::Deadline),
            _ => Err(io::Error::last_os_error().into()),
        }
    }

    pub(super) fn into_tree(self) -> ProcessTree {
        self.tree
    }
}

pub(super) fn spawn<'a>(
    exe: &Path,
    cwd: &Path,
    args: &[OsString],
    vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> io::Result<(Child, File, File)> {
    let tree = ProcessTree::new().map_err(io::Error::other)?;
    let (stdin, unused) = pipe(false)?;
    let (stdout, child_out) = pipe(true)?;
    let (stderr, child_err) = pipe(true)?;
    drop(unused);
    let handles = [
        stdin.as_raw_handle(),
        child_out.as_raw_handle(),
        child_err.as_raw_handle(),
    ];
    let attrs = Attributes::new(&handles)?;
    let exe_name = nul_terminated(exe.as_os_str())?;
    let cwd = nul_terminated(cwd.as_os_str())?;
    let mut line = command_line(exe.as_os_str(), args)?;
    let environment = environment_block(vars)?;

    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    startup.StartupInfo.wShowWindow = SW_HIDE as u16;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attrs.as_ptr();
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    // Names and command line are independently NUL-terminated. The environment is double-NUL
    // terminated, and the attribute storage and inherited handles are live for this call.
    unsafe {
        checked(CreateProcessW(
            exe_name.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | EXTENDED_STARTUPINFO_PRESENT,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        ))?;
        let process = OwnedHandle::from_raw_handle(info.hProcess);
        let thread = OwnedHandle::from_raw_handle(info.hThread);
        if let Err(error) = tree.assign_suspended(process.as_raw_handle()) {
            TerminateProcess(process.as_raw_handle(), 1);
            return Err(io::Error::other(error));
        }
        if ResumeThread(thread.as_raw_handle()) != 1 {
            let error = io::Error::last_os_error();
            TerminateProcess(process.as_raw_handle(), 1);
            return Err(error);
        }
        Ok((Child { process, tree }, stdout, stderr))
    }
}

fn environment_block<'a>(
    vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
) -> io::Result<Vec<u16>> {
    let mut vars: Vec<_> = vars.into_iter().collect();
    vars.sort_unstable_by_key(|(name, _)| name.to_string_lossy().to_ascii_uppercase());
    let mut block = Vec::new();
    for (name, value) in vars {
        let mut assignment = OsString::from(name);
        assignment.push("=");
        assignment.push(value);
        block.extend(nul_terminated(&assignment)?);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn pipe(parent_reads: bool) -> io::Result<(File, File)> {
    let (mut reader, mut writer) = (null_mut(), null_mut());
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    // Wrap both handles as soon as CreatePipe succeeds so every error closes them.
    unsafe {
        checked(CreatePipe(&mut reader, &mut writer, &attrs, 0))?;
        let first = File::from_raw_handle(reader);
        let second = File::from_raw_handle(writer);
        let parent = if parent_reads { &first } else { &second };
        checked(SetHandleInformation(
            parent.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            0,
        ))?;
        Ok((first, second))
    }
}

// Windows inspects the aligned allocation until CreateProcessW returns.
struct Attributes {
    raw: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}

impl Attributes {
    fn new(handles: &[RawHandle; 3]) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let raw = storage.as_mut_ptr().cast();
        unsafe {
            checked(InitializeProcThreadAttributeList(raw, 1, 0, &mut bytes))?;
        }
        let attributes = Self {
            raw,
            _storage: storage,
        };
        unsafe {
            checked(UpdateProcThreadAttribute(
                attributes.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of::<[RawHandle; 3]>(),
                null_mut(),
                null_mut(),
            ))?;
        }
        Ok(attributes)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.raw
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.as_ptr());
        }
    }
}

fn nul_terminated(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut bytes: Vec<u16> = value.encode_wide().collect();
    if bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    bytes.push(0);
    Ok(bytes)
}

fn command_line(exe: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for arg in std::iter::once(exe).chain(args.iter().map(OsString::as_os_str)) {
        if !line.is_empty() {
            line.push(b' ' as u16);
        }
        quote(&mut line, arg)?;
    }
    line.push(0);
    Ok(line)
}

fn quote(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    line.push(QUOTE);
    let mut slashes = 0;
    for ch in arg.encode_wide() {
        match ch {
            0 => return Err(io::ErrorKind::InvalidInput.into()),
            BACKSLASH => slashes += 1,
            ch => {
                let count = if ch == QUOTE {
                    2 * slashes + 1
                } else {
                    slashes
                };
                line.extend(std::iter::repeat_n(BACKSLASH, count));
                line.push(ch);
                slashes = 0;
            }
        }
    }
    line.extend(std::iter::repeat_n(BACKSLASH, 2 * slashes));
    line.push(QUOTE);
    Ok(())
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

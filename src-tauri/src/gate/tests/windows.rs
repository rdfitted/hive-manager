use super::{fixture_args, launch, output, FIXTURE, READY_TIMEOUT};
use crate::gate::{occupancy, runner};
use crate::telemetry::{
    store::{GateQuery, InstanceQuery, TelemetryStore},
    GateMetric, GatePhase, GateRow, SeatMetric, SeatSample,
};
use chrono::Utc;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, HWND, INVALID_HANDLE_VALUE, LPARAM};
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
};

const MEMORY_BYTES: usize = 192 * 1024 * 1024;

pub(super) fn assert_no_console() {
    assert!(unsafe { GetConsoleWindow() }.is_null());
}

pub(super) fn store(root: &Path) -> TelemetryStore {
    TelemetryStore::new(root.join("telemetry"))
}

pub(super) fn records_telemetry(actor: &str) -> bool {
    matches!(actor, "grandchild" | "wrapper-memory" | "windowless")
}

pub(super) fn peak(actor: &str, tree: &crate::transport::process::ProcessTree) -> Option<u64> {
    if actor == "wrapper-memory" {
        return Some(wrapper_peak().expect("wrapper-only control could not read process memory"));
    }
    if records_telemetry(actor) {
        return tree.peak_job_commit_bytes();
    }
    Some(1234)
}

pub(super) fn allocate_in_grandchild(root: &Path) {
    let executable = std::env::current_exe().unwrap();
    let args = fixture_args("gate::tests::windows::memory_grandchild_fixture");
    let env: Vec<_> = std::env::vars_os().collect();
    let (status, _) = runner::run_streaming(
        &executable,
        root,
        &args,
        env.iter().map(|(name, value)| (name.as_os_str(), value.as_os_str())),
        io::sink(),
        io::sink(),
    )
    .unwrap();
    assert_eq!(status, 0);
}

#[test]
fn memory_grandchild_fixture() {
    if std::env::var_os(FIXTURE).is_none() {
        return;
    }
    let mut memory = vec![0u8; MEMORY_BYTES];
    for byte in memory.iter_mut().step_by(4096) {
        *byte = 1;
    }
    std::hint::black_box(&memory);
}

#[test]
fn gate_t14_measures_grandchild_via_job_and_rejects_wrapper_only() {
    let actual = memory_row("grandchild");
    let mutation = memory_row("wrapper-memory");
    assert!(passes_memory_threshold(&actual), "job peak: {actual:?}");
    assert!(
        !passes_memory_threshold(&mutation),
        "wrapper-only mutation must fail the same lower bound: {mutation:?}"
    );
    println!(
        "T14: allocation={} peak_job_commit={} wrapper_only_peak={}",
        MEMORY_BYTES,
        actual.job_peak_commit_bytes.unwrap(),
        mutation.job_peak_commit_bytes.unwrap()
    );
}

fn passes_memory_threshold(row: &GateRow) -> bool {
    row.job_peak_commit_bytes.is_some_and(|bytes| bytes >= MEMORY_BYTES as u64)
}

fn memory_row(actor: &str) -> GateRow {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let result = output(launch(root, actor, "0s"), READY_TIMEOUT);
    assert_eq!(result.status, 0, "{}", String::from_utf8_lossy(&result.stderr));
    assert_eq!(occupancy(&root.join("gates")).unwrap().heavy, 0);
    let rows = store(root).gates(GateQuery::default()).unwrap().rows;
    let completion = rows.into_iter().find(|row| row.phase == GatePhase::RunCompleted).unwrap();
    assert_eq!(completion.metric, GateMetric::PeakJobMemory);
    completion
}

#[test]
fn gate_t22_windowless_fixture() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let spawned_at = Utc::now();
    let process = launch(root, "windowless", "0s");
    let owner = process.child.fixture_pid();
    assert_ne!(owner, 0);
    let ready = root.join("windowless.started");
    let start = Instant::now();
    let mut observations = 0;
    while !ready.is_file() {
        assert!(start.elapsed() < READY_TIMEOUT, "gate never became ready");
        observe(owner, None);
        observations += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    let child_pid = fs::read_to_string(&ready).unwrap().parse().unwrap();
    observe(owner, Some(child_pid));
    observations += 1;

    assert!(crate::machine::total_ram_bytes().unwrap() > 0);
    let working_set = process.child.fixture_tree().working_set_bytes().unwrap();
    assert!(working_set > 0);
    let store = store(root);
    let sample = SeatSample {
        sampled_at: Utc::now(),
        repo_key: None,
        session_id: None,
        agent_id: "windowless-fixture".into(),
        instance_id: Uuid::new_v4(),
        spawned_at,
        working_set_bytes: Some(working_set),
        metric: SeatMetric::JobWorkingSet,
    };
    store.write_seat(&sample).unwrap();
    assert_eq!(store.instances(InstanceQuery::default()).unwrap(), [sample]);
    observe(owner, Some(child_pid));
    observations += 1;

    fs::write(root.join("windowless.release"), "").unwrap();
    let result = output(process, READY_TIMEOUT);
    assert_eq!(result.status, 0, "{}", String::from_utf8_lossy(&result.stderr));
    let rows = store.gates(GateQuery::default()).unwrap().rows;
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row.slot.is_none()));
    assert!(!root.join("gates").exists());
    println!("T22: EnumWindows/IsWindowVisible observations={observations} visible=0");
}

fn observe(owner: u32, expected_child: Option<u32>) {
    let mut probe = WindowProbe {
        processes: descendants(owner).unwrap(),
        visible: Vec::new(),
    };
    if let Some(child_pid) = expected_child {
        assert!(
            probe.processes.contains(&child_pid),
            "fixture child {child_pid} was absent from the observed process tree"
        );
    }
    let data = &mut probe as *mut WindowProbe as LPARAM;
    // EnumWindows calls the callback synchronously while the probe remains alive.
    assert_ne!(unsafe { EnumWindows(Some(visible_window), data) }, 0);
    assert!(probe.visible.is_empty(), "visible fixture windows: {:?}", probe.visible);
}

struct WindowProbe {
    processes: HashSet<u32>,
    visible: Vec<u32>,
}

unsafe extern "system" fn visible_window(window: HWND, data: LPARAM) -> i32 {
    let probe = unsafe { &mut *(data as *mut WindowProbe) };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    if probe.processes.contains(&pid) && unsafe { IsWindowVisible(window) } != 0 {
        probe.visible.push(pid);
    }
    1
}

fn descendants(owner: u32) -> io::Result<HashSet<u32>> {
    const TH32CS_SNAPPROCESS: u32 = 2;
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
    entry.size = size_of::<ProcessEntry>() as u32;
    if unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut edges = Vec::new();
    loop {
        edges.push((entry.pid, entry.parent));
        if unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(error);
        }
    }

    let mut processes = HashSet::from([owner]);
    loop {
        let count = processes.len();
        for &(pid, parent) in &edges {
            if processes.contains(&parent) {
                processes.insert(pid);
            }
        }
        if count == processes.len() {
            return Ok(processes);
        }
    }
}

fn wrapper_peak() -> io::Result<u64> {
    let mut counters: MemoryCounters = unsafe { std::mem::zeroed() };
    let size = size_of::<MemoryCounters>() as u32;
    counters.size = size;
    if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(counters.peak_commit as u64)
}

// Win32 PROCESSENTRY32W and PROCESS_MEMORY_COUNTERS_EX layouts for test-only probes.
#[repr(C)]
struct ProcessEntry {
    size: u32,
    usage: u32,
    pid: u32,
    heap: usize,
    module: u32,
    threads: u32,
    parent: u32,
    priority: i32,
    flags: u32,
    executable: [u16; 260],
}

#[repr(C)]
struct MemoryCounters {
    size: u32,
    page_faults: u32,
    preceding_counters: [usize; 7],
    peak_commit: usize,
    private_usage: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
    fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
    fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry) -> i32;
}

#[link(name = "psapi")]
extern "system" {
    fn GetProcessMemoryInfo(process: RawHandle, counters: *mut MemoryCounters, size: u32) -> i32;
}

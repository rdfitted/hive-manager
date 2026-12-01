use super::{
    argv::{GateRun, USAGE},
    parse_run_args, runner, slots,
};
#[cfg(not(test))]
use crate::machine::{profile, roaming_data_root, total_ram_bytes};
use crate::telemetry::{CommandSummary, GateClass, GateMetric, GatePhase, GateRow};
use crate::transport::process::ProcessTree;
use chrono::Utc;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(super) const HELD_MARKER: &str = "HIVE_GATE_HELD";
static LOCAL_GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) struct SlotConfig {
    pub(super) root: PathBuf,
    pub(super) limit: u32,
}

#[cfg(not(test))]
pub(super) fn load_slots(class: GateClass) -> io::Result<SlotConfig> {
    let root = roaming_data_root()?;
    let path = root.join("machine-profile.toml");
    let ram = match total_ram_bytes() {
        // Use the profile's conservative slot defaults where the sampler is unavailable.
        Err(error) if error.kind() == io::ErrorKind::Unsupported => 0,
        result => result?,
    };
    let profile = profile::load_effective(Some(&path), ram);
    for rejection in &profile.rejections {
        let field = rejection.field.as_deref().unwrap_or("file");
        let field = field.replace(char::is_control, " ");
        eprintln!("machine-profile.toml: ignored {field}: {:?}", rejection.reason);
    }
    let limit = match class {
        GateClass::Heavy => profile.heavy_slots.value,
        GateClass::Medium => profile.medium_slots.value,
        GateClass::Free => return Err(io::ErrorKind::InvalidInput.into()),
    };
    Ok(SlotConfig { root: root.join("gates"), limit })
}

#[cfg(test)]
pub(super) fn load_slots(_class: GateClass) -> io::Result<SlotConfig> {
    Err(io::Error::other("unit tests require a fixture gates root"))
}

pub(super) fn run_with(
    args: &[OsString],
    config: impl FnOnce(GateClass) -> io::Result<SlotConfig>,
    mut record: impl FnMut(GateRow),
    peak: impl FnOnce(&ProcessTree) -> Option<u64>,
) -> i32 {
    if args.len() == 1 && args[0] == "--help" {
        println!("{USAGE}");
        return 0;
    }
    let Some(request) = parse_run_args(args) else {
        eprintln!("Usage: {USAGE}");
        return 2;
    };
    if std::env::var_os(HELD_MARKER).is_some() {
        eprintln!("Gate refused: nested gate run is refused.");
        return 1;
    }
    let Ok(_local_gate) = LOCAL_GATE.try_lock() else {
        eprintln!("Gate refused: this process already has a gate invocation.");
        return 1;
    };
    match execute(request, config, &mut record, peak) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("Gate refused: {error}.");
            1
        }
    }
}

fn execute(
    request: GateRun<'_, OsString>,
    config: impl FnOnce(GateClass) -> io::Result<SlotConfig>,
    record: &mut impl FnMut(GateRow),
    peak: impl FnOnce(&ProcessTree) -> Option<u64>,
) -> io::Result<i32> {
    let command = Path::new(&request.command[0]);
    let cwd = std::env::current_dir()?;
    let mut row = initial_row(request.class, command);

    let waiting_since = Instant::now();
    let acquired = resolve_executable(command, &cwd).and_then(|executable| {
        acquire(&request, &row, config).map(|lease| (executable, lease))
    });
    if request.class != GateClass::Free {
        row.wait_ms = millis(waiting_since.elapsed());
    }
    let (executable, lease) = match acquired {
        Ok(acquired) => acquired,
        Err(error) => {
            emit(record, row, GatePhase::AcquireFailed);
            return Err(error);
        }
    };
    row.slot = lease.as_ref().map(slots::Lease::index);
    row.repo_key = crate::repo_identity::repo_key(&cwd)
        .ok()
        .map(|key| key.as_str().to_owned());
    emit(record, row.clone(), GatePhase::Acquired);

    let started = Instant::now();
    let env: Vec<_> = std::env::vars_os()
        .chain([(HELD_MARKER.into(), "1".into())])
        .collect();
    let result = runner::run_streaming(
        &executable,
        &cwd,
        &request.command[1..],
        env.iter().map(|(name, value)| (name.as_os_str(), value.as_os_str())),
        io::stdout(),
        io::stderr(),
    );
    let duration_ms = millis(started.elapsed());
    let (status, peak_bytes) = match result {
        Ok((status, tree)) => (Ok(status), peak(&tree)),
        Err(error) => (Err(error), None),
    };
    emit(
        record,
        GateRow {
            duration_ms: Some(duration_ms),
            exit_code: status.as_ref().ok().copied(),
            job_peak_commit_bytes: peak_bytes,
            ..row.clone()
        },
        GatePhase::RunCompleted,
    );
    drop(lease);
    emit(record, row, GatePhase::Released);
    status
}

fn initial_row(class: GateClass, command: &Path) -> GateRow {
    let agent_token = std::env::var("HIVE_AGENT_TOKEN").ok();
    let secrets: Vec<_> = agent_token.as_deref().into_iter().collect();
    GateRow {
        run_id: Uuid::new_v4(),
        phase: GatePhase::AcquireFailed,
        recorded_at: Utc::now(),
        class,
        slot: None,
        command_summary: CommandSummary::from_executable(command, &secrets),
        repo_key: None,
        session_id: managed_id("HIVE_SESSION_ID"),
        agent_id: managed_id("HIVE_AGENT_ID"),
        wait_ms: 0,
        duration_ms: None,
        exit_code: None,
        job_peak_commit_bytes: None,
        metric: GateMetric::PeakJobMemory,
    }
}

fn managed_id(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    crate::instance::guard_id(&value).ok()?;
    Some(value)
}

fn acquire(
    request: &GateRun<'_, OsString>,
    row: &GateRow,
    config: impl FnOnce(GateClass) -> io::Result<SlotConfig>,
) -> io::Result<Option<slots::Lease>> {
    if request.class == GateClass::Free {
        return Ok(None);
    }
    let config = config(request.class)?;
    let command = match serde_json::to_value(&row.command_summary) {
        Ok(serde_json::Value::String(value)) => value.chars().take(160).collect(),
        _ => "unknown command".to_owned(),
    };
    let holder = slots::Holder::new(row.session_id.clone(), row.agent_id.clone(), command);
    slots::acquire(
        &config.root,
        request.class,
        config.limit,
        request.wait,
        holder,
        |line| eprintln!("{line}"),
    )
    .map(Some)
}

fn emit(record: &mut impl FnMut(GateRow), mut row: GateRow, phase: GatePhase) {
    row.phase = phase;
    row.recorded_at = Utc::now();
    record(row);
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn resolve_executable(command: &Path, cwd: &Path) -> io::Result<PathBuf> {
    if command.file_name().is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "expected an executable"));
    }
    let path = if command.components().count() != 1 {
        native_candidate(cwd.join(command))
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .filter(|directory| !directory.as_os_str().is_empty())
            .find_map(|directory| native_candidate(cwd.join(directory).join(command)))
    };
    path.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "gate executable was not found"))?
        .canonicalize()
}

fn native_candidate(path: PathBuf) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path);
    }
    if cfg!(windows) && path.extension().is_none() {
        let path = path.with_extension(OsStr::new("exe"));
        return path.is_file().then_some(path);
    }
    None
}

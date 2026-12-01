use super::{cli, occupancy, runner, GateOccupancy};
use crate::telemetry::{GateClass, GatePhase};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod windows;

const FIXTURE: &str = "HIVE_GATE_TEST_ROOT";
const ACTOR: &str = "HIVE_GATE_TEST_ACTOR";
const WAIT: &str = "HIVE_GATE_TEST_WAIT";
const BYTES_OUT: &[u8] = b"gate out\r\n\x00\xff";
const BYTES_ERR: &[u8] = b"gate err\r\n\xfe\x00";
const READY_TIMEOUT: Duration = Duration::from_secs(20);

#[test]
fn gate_dispatch_reaches_the_cli() {
    let args = [OsString::from("gate"), OsString::from("--help")];
    assert_eq!(crate::guard::run_cli(args), 0);
}

#[test]
fn gate_wrapper_fixture() {
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        return;
    };
    let actor = std::env::var(ACTOR).unwrap();
    #[cfg(windows)]
    if actor == "windowless" {
        windows::assert_no_console();
    }
    let wait = std::env::var_os(WAIT).unwrap();
    let free = matches!(actor.as_str(), "free" | "windowless");
    let class = if free { "free" } else { "heavy" };
    let mut args = vec!["run".into(), class.into(), "--wait".into(), wait, "--".into()];
    args.push(std::env::current_exe().unwrap().into_os_string());
    args.extend(fixture_args("gate::tests::gate_payload_fixture"));
    fs::write(root.join(format!("{actor}.wrapper")), "").unwrap();
    if actor == "recover-lock" {
        let lease = super::slots::acquire(
            &root.join("gates"),
            GateClass::Heavy,
            1,
            Duration::from_secs(15),
            super::slots::Holder::new(None, None, "recovery fixture".into()),
            |_| {},
        )
        .unwrap();
        fs::write(root.join("recover-lock.acquired"), "").unwrap();
        drop(lease);
        return;
    }

    let mut rows = Vec::new();
    #[cfg(windows)]
    let store = windows::records_telemetry(&actor).then(|| windows::store(&root));
    let status = cli::run_with(
        &args,
        |class| {
            assert_eq!(class, GateClass::Heavy);
            Ok(cli::SlotConfig {
                root: root.join("gates"),
                limit: 1,
            })
        },
        |row| {
            #[cfg(windows)]
            if let Some(store) = &store {
                store.write_gate(&row).unwrap();
            }
            rows.push(row);
        },
        |_tree| {
            #[cfg(windows)]
            return windows::peak(&actor, _tree);
            #[cfg(not(windows))]
            Some(1234)
        },
    );
    let phases: Vec<_> = rows.iter().map(|row| row.phase).collect();
    if actor == "timeout" {
        assert_eq!(phases, [GatePhase::AcquireFailed]);
    } else {
        assert_eq!(
            phases,
            [GatePhase::Acquired, GatePhase::RunCompleted, GatePhase::Released]
        );
        assert!(rows.iter().all(|row| row.run_id == rows[0].run_id));
        assert_eq!(rows[1].exit_code, Some(status));
        assert!(rows[2].exit_code.is_none());
        if free {
            assert!(rows.iter().all(|row| row.slot.is_none() && row.wait_ms == 0));
        } else {
            assert!(rows.iter().all(|row| row.slot == Some(0)));
        }
    }
    std::process::exit(status);
}

#[test]
fn gate_payload_fixture() {
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        return;
    };
    let actor = std::env::var(ACTOR).unwrap();
    #[cfg(windows)]
    if actor == "windowless" {
        windows::assert_no_console();
    }
    assert_eq!(std::env::var(cli::HELD_MARKER).as_deref(), Ok("1"));
    let marker = root.join(format!("{actor}.started"));
    let pending = marker.with_extension("pending");
    fs::write(&pending, std::process::id().to_string()).unwrap();
    fs::rename(pending, marker).unwrap();

    if matches!(actor.as_str(), "first" | "killed" | "windowless") {
        wait_for(&root.join(format!("{actor}.release")), READY_TIMEOUT);
        if actor == "first" {
            assert!(!root.join("second.started").exists());
        }
    }
    #[cfg(windows)]
    if matches!(actor.as_str(), "grandchild" | "wrapper-memory") {
        windows::allocate_in_grandchild(&root);
    }
    if actor == "second" {
        io::stdout().write_all(BYTES_OUT).unwrap();
        io::stdout().flush().unwrap();
        io::stderr().write_all(BYTES_ERR).unwrap();
        io::stderr().flush().unwrap();
        std::process::exit(37);
    }
    if actor == "free" {
        let nested = ["run", "heavy", "--", "never"];
        let args: Vec<OsString> = nested.iter().map(OsString::from).collect();
        let code = cli::run_with(
            &args,
            |_| panic!("nested gate must fail before loading slots"),
            |_| panic!("nested gate must not record an acquisition"),
            |_| panic!("nested gate must never run a child"),
        );
        assert_eq!(code, 1);
    }
    std::process::exit(0);
}

#[test]
fn gate_occupancy_does_not_create_files() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("gates");
    assert_eq!(occupancy(&root).unwrap(), GateOccupancy::default());
    assert!(!root.exists());
    fs::create_dir_all(root.join("heavy")).unwrap();
    let slot = root.join("heavy/0.lock");
    fs::write(&slot, "stale owner").unwrap();
    assert_eq!(occupancy(&root).unwrap(), GateOccupancy::default());
    assert_eq!(fs::read_to_string(slot).unwrap(), "stale owner");
}

#[test]
fn gate_serializes_times_out_and_releases_after_kill() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let gates = root.join("gates");

    let first = launch(root, "first", "0s");
    wait_for(&root.join("first.started"), READY_TIMEOUT);
    assert_eq!(occupancy(&gates).unwrap().heavy, 1);

    let timeout = output(launch(root, "timeout", "150ms"), READY_TIMEOUT);
    assert_eq!(timeout.status, 1);
    assert!(String::from_utf8_lossy(&timeout.stderr).contains("timed out waiting for heavy gate slot"));
    assert!(!root.join("timeout.started").exists());

    let second = launch(root, "second", "10s");
    wait_for(&root.join("second.wrapper"), READY_TIMEOUT);
    assert!(!root.join("second.started").exists());
    fs::write(root.join("first.release"), "").unwrap();
    assert_eq!(output(first, READY_TIMEOUT).status, 0);

    let second = output(second, READY_TIMEOUT);
    assert_eq!(second.status, 37, "{}", String::from_utf8_lossy(&second.stderr));
    assert!(second.stdout.ends_with(BYTES_OUT), "{:?}", second.stdout);
    assert_eq!(second.stderr, BYTES_ERR);
    assert_eq!(occupancy(&gates).unwrap().heavy, 0);

    let mut killed = launch(root, "killed", "0s");
    wait_for(&root.join("killed.started"), READY_TIMEOUT);
    let waiter = launch(root, "recover-lock", "15s");
    wait_for(&root.join("recover-lock.wrapper"), READY_TIMEOUT);
    assert!(!root.join("recover-lock.acquired").exists());
    let killed_at = Instant::now();
    killed.child.kill_root().unwrap();
    wait_for(&root.join("recover-lock.acquired"), Duration::from_secs(5));
    println!("T8: slot reacquired after kill in {} ms", killed_at.elapsed().as_millis());
    assert_eq!(output(waiter, READY_TIMEOUT).status, 0);
    let recovered = launch(root, "recovered", "10s");
    assert_eq!(output(recovered, READY_TIMEOUT).status, 0);
    assert!(root.join("recovered.started").exists());
    assert_eq!(occupancy(&gates).unwrap().heavy, 0);
    assert_ne!(output(killed, READY_TIMEOUT).status, 0);
}

#[test]
fn gate_free_is_immediate_and_child_cannot_nest() {
    let fixture = tempfile::tempdir().unwrap();
    let result = output(launch(fixture.path(), "free", "45m"), READY_TIMEOUT);
    assert_eq!(result.status, 0, "{}", String::from_utf8_lossy(&result.stderr));
    assert!(String::from_utf8_lossy(&result.stderr).contains("nested gate run is refused"));
    assert!(!fixture.path().join("gates").exists());
}

fn fixture_args(test: &str) -> Vec<OsString> {
    ["--exact", test, "--nocapture"].into_iter().map(OsString::from).collect()
}

fn launch(root: &Path, actor: &str, wait: &str) -> runner::Running {
    let overrides = [
        (FIXTURE.into(), root.as_os_str().to_owned()),
        (ACTOR.into(), actor.into()),
        (WAIT.into(), wait.into()),
    ];
    let env: Vec<_> = std::env::vars_os()
        .filter(|(key, _)| {
            ![FIXTURE, ACTOR, WAIT, cli::HELD_MARKER]
                .iter()
                .any(|name| key.as_os_str().eq_ignore_ascii_case(OsStr::new(name)))
        })
        .chain(overrides)
        .collect();
    runner::spawn(
        &std::env::current_exe().unwrap(),
        root,
        &fixture_args("gate::tests::gate_wrapper_fixture"),
        env.iter().map(|(name, value)| (name.as_os_str(), value.as_os_str())),
    )
    .unwrap()
}

struct FixtureOutput {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn output(mut process: runner::Running, timeout: Duration) -> FixtureOutput {
    let status = process.child.wait(Some(Instant::now() + timeout))
        .map_err(io::Error::from)
        .unwrap();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    process.stdout.read_to_end(&mut stdout).unwrap();
    process.stderr.read_to_end(&mut stderr).unwrap();
    FixtureOutput { status, stdout, stderr }
}

fn wait_for(path: &Path, timeout: Duration) {
    let start = Instant::now();
    while !path.is_file() {
        assert!(start.elapsed() < timeout, "timed out waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(20));
    }
}

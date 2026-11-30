use super::*;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use std::fs;
use std::io::{Cursor, Read as _};
use std::process::{Command, Stdio};
use std::time::Duration;

const SECRET: &str = "fixture➿+/x Z#";
const CHILD: &str = "cred_broker::tests::fixture_child";
const RAW_GUARD: &str = "cred_broker::tests::fixture_guard";
const REPO_SOURCE: &str = r#"{ kind = "repo_env_file", path = "fixture.env", key = "TOKEN" }"#;

struct Fixture {
    _temp: tempfile::TempDir,
    context: Context,
    profile_file: PathBuf,
    exe: PathBuf,
}

impl Fixture {
    fn new(tier: &str, source: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("repo");
        let session = uuid::Uuid::new_v4().to_string();
        let seat = format!("{session}-worker-1");
        Self::in_project(temp, &project, &session, &seat, tier, source).unwrap()
    }

    fn in_project(
        temp: tempfile::TempDir,
        project: &Path,
        session: &str,
        seat: &str,
        tier: &str,
        source: &str,
    ) -> io::Result<Self> {
        let exe = std::env::current_exe()?.canonicalize()?;
        let secrets = project.join(".secrets");
        fs::create_dir_all(&secrets)?;
        let mut fixture_secret = tempfile::NamedTempFile::new_in(&secrets)?;
        writeln!(fixture_secret, "TOKEN='{SECRET}'")?;
        fixture_secret.persist(secrets.join("fixture.env"))?;

        let project = project.canonicalize()?;
        let state = crate::session::tripwire::state_dir(&project, session);
        crate::guard::provision(&state, seat, Some(&project))?;
        let profile_file = temp.path().join("fixture-profiles.toml");
        let executable = exe
            .to_str()
            .ok_or_else(|| io::Error::other("invalid fixture executable"))?;
        let path = toml::Value::String(executable.to_owned());
        let profile = format!("version = 1\n[profiles.fixture]\ntier = {tier:?}\nchild_env = \"BROKER_TEST_SECRET\"\nsource = {source}\n[[profiles.fixture.commands]]\nexecutable = {path}\nargv = [\"--exact\", {CHILD:?}, \"--ignored\", \"--nocapture\"]\n");
        fs::write(&profile_file, profile)?;
        let context = Context {
            session: session.to_owned(),
            seat: seat.to_owned(),
            vendor: "codex".into(),
            state_dir: state,
            project_root: project.clone(),
            child_environment: child::HostEnvironment::capture(&project, &project),
            worktree: project,
            api_port: 0,
            scrubbed_app_env: Vec::new(),
            token_tag: Vec::new(),
            record_path: None,
            live: false,
        };
        Ok(Self {
            _temp: temp,
            context,
            profile_file,
            exe,
        })
    }

    fn repo(tier: &str) -> Self {
        Self::new(tier, REPO_SOURCE)
    }

    fn broker(&self) -> Broker<'_> {
        Broker {
            context: &self.context,
            profile_file: self.profile_file.clone(),
        }
    }

    fn argv(&self) -> Vec<OsString> {
        ["run", "fixture", "--"]
            .into_iter()
            .map(OsString::from)
            .chain([self.exe.clone().into_os_string()])
            .chain(
                ["--exact", CHILD, "--ignored", "--nocapture"]
                    .into_iter()
                    .map(OsString::from),
            )
            .collect()
    }

    fn dispatch(&self, args: Vec<OsString>) -> Result<child::Output> {
        self.broker().dispatch(
            Invocation::parse(args.into_iter()).unwrap(),
            "synthetic-token",
        )
    }

    fn rows(&self) -> (String, Vec<DecisionRow>) {
        let raw = fs::read_to_string(
            self.context
                .state_dir
                .join("judgments")
                .join(ledger::LEDGER_FILE),
        )
        .unwrap();
        let rows = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (raw, rows)
    }

    fn attempt_raw_read(&self) {
        let mut command = Command::new(&self.exe);
        crate::process::hide_std_console_window(&mut command);
        let mut child = command
            .args(["--exact", RAW_GUARD, "--ignored", "--nocapture"])
            .env_clear()
            .env("BROKER_TEST_STATE", &self.context.state_dir)
            .env("BROKER_TEST_SESSION", &self.context.session)
            .env("BROKER_TEST_SEAT", &self.context.seat)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let fixture = serde_json::json!({
            "session_id": "fixture-cli", "hook_event_name": "PreToolUse",
            "cwd": self.context.worktree, "tool_name": "Bash", "tool_use_id": "fixture-raw-read",
            "tool_input": {"command": "Get-Content .secrets/fixture.env"}
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&fixture).unwrap())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("\"permissionDecision\":\"deny\""));
    }
}

/// Run a real broker invocation against the caller's scratch project and tripwire state.
pub(crate) fn run_prod_write_fixture(
    project_path: &Path,
    session: &str,
    seat: &str,
) -> io::Result<tokio::task::JoinHandle<Result<i32>>> {
    let temp = tempfile::tempdir_in(project_path)?;
    let fixture =
        Fixture::in_project(temp, project_path, session, seat, "prod_write", REPO_SOURCE)?;
    Ok(tokio::task::spawn_blocking(move || {
        let invocation = Invocation::parse(fixture.argv().into_iter()).unwrap();
        fixture
            .broker()
            .execute_from_app(&invocation)
            .map(|output| output.status)
    }))
}

#[test]
#[ignore = "launched by the broker fixture"]
fn fixture_child() {
    #[cfg(windows)]
    {
        let root = PathBuf::from(
            std::env::var_os("SystemRoot").expect("missing SystemRoot in broker child"),
        );
        assert!(
            root.join("System32").is_dir(),
            "broker child needs SystemRoot to locate Windows system tools"
        );
    }
    for forbidden in [
        "HIVE_AGENT_TOKEN",
        "ANTHROPIC_API_KEY",
        "UNRELATED_BROKER_FIXTURE_SECRET",
        "LD_PRELOAD",
        "NODE_OPTIONS",
    ] {
        assert!(
            std::env::var_os(forbidden).is_none(),
            "unexpected inherited {forbidden}"
        );
    }
    let secret =
        std::env::var("BROKER_TEST_SECRET").expect("child did not receive the fixture credential");
    assert_eq!(secret, SECRET);
    assert!(std::env::var_os("HIVE_AGENT_TOKEN").is_none());
    #[cfg(windows)]
    assert_windowless();

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    stdout
        .write_all(b"fixture received the environment\n")
        .unwrap();
    for form in forms(&secret) {
        let (left, right) = form.as_bytes().split_at(form.len() / 2);
        for output in [&mut stdout as &mut dyn io::Write, &mut stderr] {
            output.write_all(left).unwrap();
            output.flush().unwrap();
            std::thread::sleep(Duration::from_millis(2));
            output.write_all(right).unwrap();
            output.write_all(b"\n").unwrap();
        }
    }
}

#[cfg(windows)]
fn assert_windowless() {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe extern "system" fn visit(window: HWND, flag: LPARAM) -> BOOL {
        let mut pid = 0;
        // The caller passes a valid bool pointer for the duration of EnumWindows.
        unsafe {
            GetWindowThreadProcessId(window, &mut pid);
            if pid == std::process::id() && IsWindowVisible(window) != 0 {
                *(flag as *mut bool) = true;
            }
        }
        1
    }

    let mut visible = false;
    // GetConsoleWindow detects a console even when conhost owns the window.
    unsafe {
        assert!(GetConsoleWindow().is_null());
        assert_ne!(
            EnumWindows(Some(visit), (&mut visible as *mut bool) as LPARAM),
            0
        );
    }
    assert!(!visible);
}

#[test]
#[ignore = "launched by the raw-read fixture"]
fn fixture_guard() {
    let mut args: Vec<OsString> = ["hook", "--vendor", "codex", "--session"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(std::env::var_os("BROKER_TEST_SESSION").unwrap());
    args.push("--seat".into());
    args.push(std::env::var_os("BROKER_TEST_SEAT").unwrap());
    args.push("--state-dir".into());
    args.push(std::env::var_os("BROKER_TEST_STATE").unwrap());
    assert_eq!(crate::guard::run_cli(args), 0);
}

#[test]
fn frozen_after_authorization_denies_native_spawn_and_records_only_denial() {
    let fixture = Fixture::repo("write_nonprod");
    let broker = fixture.broker();
    let invocation = Invocation::parse(fixture.argv().into_iter()).unwrap();
    let matched = broker.admit(&invocation).unwrap();
    let secret = matched
        .profile
        .source
        .resolve(&fixture.context.project_root, false)
        .unwrap();
    check_ready(&fixture.context).unwrap();
    frozen::freeze(
        &fixture.context.state_dir,
        &frozen::FreezeRecord {
            ts: ledger::timestamp(),
            seat: fixture.context.seat.clone(),
            vendor: fixture.context.vendor.clone(),
            tool: "fixture".into(),
            reason_code: "fixture_freeze".into(),
            rule_id: "fixture_freeze".into(),
            input_summary: "freeze fixture".into(),
        },
    )
    .unwrap();

    // Exercise the same final admission and native spawn path as execute().
    let result = broker
        .start_authorized(&invocation, &matched, &secret)
        .and_then(|running| running.finish(stream::Patterns::new(&secret)));
    assert!(matches!(result, Err(Failure::Frozen)));
    let (_, rows) = fixture.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].decision, GuardDecision::Deny);
    assert_eq!(rows[0].reason_code, "hive_frozen");
}

#[test]
fn gate2_child_gets_secret_and_output_and_ledger_do_not() {
    let fixture = Fixture::repo("write_nonprod");
    fixture.attempt_raw_read();
    let output = fixture.dispatch(fixture.argv()).unwrap();
    assert_eq!(output.status, 0);
    let stdout = STANDARD.decode(output.stdout).unwrap();
    let stderr = STANDARD.decode(output.stderr).unwrap();
    assert!(String::from_utf8_lossy(&stdout).contains("fixture received the environment"));
    assert!(String::from_utf8_lossy(&stderr).contains("[REDACTED]"));
    let (raw, rows) = fixture.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].rule_id, "credential_path");
    assert_eq!(rows[0].decision, GuardDecision::Deny);
    assert_eq!(rows[1].decision, GuardDecision::Allow);
    assert_eq!(rows[1].profile.as_deref(), Some("fixture"));
    assert_eq!(rows[1].tier.as_deref(), Some("write_nonprod"));
    for form in forms(SECRET) {
        for channel in [&stdout[..], &stderr[..], raw.as_bytes()] {
            assert!(!channel
                .windows(form.len())
                .any(|bytes| bytes == form.as_bytes()));
        }
    }
}

#[test]
fn every_split_point_redacts_raw_and_encoded_value_before_return() {
    let matcher = stream::Patterns::new(SECRET);
    for form in forms(SECRET) {
        for split in 1..form.len() {
            let (left, right) = form.as_bytes().split_at(split);
            let input = Cursor::new(left).chain(Cursor::new(right));
            assert_eq!(matcher.read(input).unwrap(), b"[REDACTED]");
        }
    }
}

#[test]
fn out_of_pattern_and_unreachable_app_are_refused_and_logged() {
    let repo = Fixture::repo("read");
    let mut args = repo.argv();
    args.push("raw user input must not be echoed".into());
    assert!(matches!(repo.dispatch(args), Err(Failure::CommandDenied)));
    let (raw, rows) = repo.rows();
    assert!(!raw.contains("raw user input"));
    assert_eq!(rows[0].reason_code, "broker_command_outside_profile");
    assert_eq!(rows[0].profile.as_deref(), Some("fixture"));
    assert_eq!(rows[0].tier.as_deref(), Some("read"));
    let app = Fixture::new(
        "read",
        r#"{ kind = "app_env", name = "FIXTURE_APP_SECRET" }"#,
    );
    assert!(matches!(
        app.dispatch(app.argv()),
        Err(Failure::AppUnavailable)
    ));
    assert_eq!(app.rows().1[0].reason_code, "broker_app_unavailable");
    assert_eq!(
        app_env_names_at(&app.profile_file).unwrap(),
        ["FIXTURE_APP_SECRET"]
    );
}

#[tokio::test]
async fn production_waits_for_operator_and_consumes_only_one_matching_decision() {
    let project = tempfile::tempdir().unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let seat = format!("{session}-worker-1");
    let state_dir = crate::session::tripwire::state_dir(project.path(), &session);
    for approved in [false, true] {
        let run = run_prod_write_fixture(project.path(), &session, &seat).unwrap();
        let pending = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let rows = approval::list_pending(&state_dir).unwrap();
                if let Some(row) = rows.into_iter().next() {
                    break row;
                }
                assert!(!run.is_finished());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let binding = pending.review_binding();
        assert!(matches!(
            approval::decide_reviewed(&state_dir, pending.invocation_id, "stale review", approved),
            Err(Failure::ApprovalMismatch)
        ));
        assert!(!run.is_finished());
        approval::decide_reviewed(&state_dir, pending.invocation_id, &binding, approved).unwrap();
        assert!(
            approval::decide_reviewed(&state_dir, pending.invocation_id, &binding, !approved)
                .is_err()
        );
        let result = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .unwrap()
            .unwrap();
        if approved {
            assert_eq!(result.unwrap(), 0);
        } else {
            assert!(matches!(result, Err(Failure::ApprovalRejected)));
        }
    }
}

fn forms(secret: &str) -> Vec<String> {
    vec![
        secret.into(),
        STANDARD.encode(secret),
        STANDARD_NO_PAD.encode(secret),
        URL_SAFE.encode(secret),
        URL_SAFE_NO_PAD.encode(secret),
        "fixture%E2%9e%bF%2b%2Fx%20Z%23".into(),
        "fixture%e2%9E%Bf%2B%2fx+Z%23".into(),
        secret.bytes().map(|byte| format!("{byte:02X}")).collect(),
    ]
}

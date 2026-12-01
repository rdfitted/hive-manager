use super::*;

const FIXTURE_ENV: &str = "HIVE_GATE_STREAM_FIXTURE";
const STDOUT: &[u8] = b"out\r\n\x00\xfftail";
const STDERR: &[u8] = b"err\r\n\xfe\x00tail";

#[test]
fn stream_fixture() {
    if std::env::var_os(FIXTURE_ENV).as_deref() != Some(OsStr::new("enabled")) {
        return;
    }
    io::stdout().write_all(STDOUT).unwrap();
    io::stdout().flush().unwrap();
    io::stderr().write_all(STDERR).unwrap();
    io::stderr().flush().unwrap();
    std::process::exit(37);
}

#[test]
fn streaming_keeps_binary_crlf_caller_env_and_exit_code() {
    let executable = std::env::current_exe().unwrap();
    let cwd = std::env::current_dir().unwrap();
    let args = [
        "--exact".into(),
        "gate::runner::tests::stream_fixture".into(),
        "--nocapture".into(),
    ];
    let env: Vec<_> = std::env::vars_os()
        .filter(|(name, _)| name.as_os_str() != OsStr::new(FIXTURE_ENV))
        .chain([(FIXTURE_ENV.into(), "enabled".into())])
        .collect();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let (status, _tree) = run_streaming(
        &executable,
        &cwd,
        &args,
        env.iter().map(|(name, value)| (name.as_os_str(), value.as_os_str())),
        &mut stdout,
        &mut stderr,
    )
    .unwrap();

    assert_eq!(status, 37);
    // libtest writes a header before invoking the child fixture.
    assert!(stdout.ends_with(STDOUT), "{stdout:?}");
    assert_eq!(stderr, STDERR);
}

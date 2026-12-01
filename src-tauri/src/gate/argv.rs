use crate::telemetry::GateClass;
use std::ffi::OsStr;
use std::time::Duration;

pub(super) const USAGE: &str =
    "hive-guard gate run <heavy|medium|free> [--wait <duration>] -- <command> [args]";

const DEFAULT_WAIT: Duration = Duration::from_secs(45 * 60);

pub(crate) struct GateRun<'a, T> {
    pub(super) class: GateClass,
    pub(super) wait: Duration,
    pub(crate) command: &'a [T],
}

/// Recognize argv after the gate subcommand. The guard separately verifies
/// the wrapper path and shell context before classifying the inner argv.
pub(crate) fn parse_run_args<T: AsRef<OsStr>>(args: &[T]) -> Option<GateRun<'_, T>> {
    let [run, class, rest @ ..] = args else {
        return None;
    };
    if run.as_ref() != "run" {
        return None;
    }
    let class = match class.as_ref().to_str()? {
        "heavy" => GateClass::Heavy,
        "medium" => GateClass::Medium,
        "free" => GateClass::Free,
        _ => return None,
    };
    let (wait, rest) = match rest {
        [option, duration, rest @ ..] if option.as_ref() == "--wait" => {
            (parse_duration(duration.as_ref().to_str()?)?, rest)
        }
        _ => (DEFAULT_WAIT, rest),
    };
    let (separator, command) = rest.split_first()?;
    if separator.as_ref() != "--" || command.first()?.as_ref().is_empty() {
        return None;
    }
    Some(GateRun { class, wait, command })
}

fn parse_duration(text: &str) -> Option<Duration> {
    let unit_at = text.find(|ch: char| !ch.is_ascii_digit())?;
    let value: u64 = text[..unit_at].parse().ok()?;
    let unit_ms = match &text[unit_at..] {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        _ => return None,
    };
    Some(Duration::from_millis(value.checked_mul(unit_ms)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_run_accepts_only_the_shared_argv_grammar() {
        let valid = parse_run_args(&["run", "heavy", "--wait", "20ms", "--", "tool", "--wait"]).unwrap();
        assert_eq!(valid.class, GateClass::Heavy);
        assert_eq!(valid.wait, Duration::from_millis(20));
        assert_eq!(valid.command, ["tool", "--wait"]);
        assert_eq!(
            parse_run_args(&["run", "free", "--", "tool"]).unwrap().wait,
            DEFAULT_WAIT
        );
        assert_eq!(
            parse_run_args(&["run", "medium", "--wait", "0s", "--", "tool"]).unwrap().wait,
            Duration::ZERO
        );
        for duration in ["", "1", "-1s", "+1s", "1.5m", "1M", "1s2m", "18446744073709551615h"] {
            assert!(parse_run_args(&["run", "heavy", "--wait", duration, "--", "tool"]).is_none());
        }
        assert!(parse_run_args(&["run", "heavy", "--wait=1s", "--", "tool"]).is_none());
        assert!(parse_run_args(&["run", "heavy", "--wait", "1s", "--wait", "2s", "--", "tool"]).is_none());
        assert!(parse_run_args(&["run", "heavy", "--", ""]).is_none());
    }
}

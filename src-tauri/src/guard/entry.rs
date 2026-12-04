//! Dedicated hook process supervisor and vendor response transport.

use super::call::{normalize_payload, raw_tool_name, Call, Vendor};
use super::frozen::{self, FreezeRecord};
use super::ledger::{self, Receipt, SURFACE};
use super::policy::{DecisionError, Policy, TripwirePolicy, AMBIGUOUS_GATE_REQUEST_GUIDANCE};
use super::session_io::SeatContext;
use super::{
    read_bounded, seat_state, validate_id, DecisionClass, DecisionRow, DecisionScope, GuardDecision,
};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub const INTERNAL_DEADLINE: Duration = Duration::from_secs(1);
const INPUT_LIMIT: u64 = 256 * 1024;
const AUDIT_GRACE: Duration = Duration::from_millis(20);

#[derive(Clone)]
struct Args {
    vendor: Vendor,
    session: String,
    seat: String,
    state_dir: PathBuf,
}

#[derive(Debug)]
struct Verdict {
    decision: GuardDecision,
    code: &'static str,
    rule: String,
    class: DecisionClass,
    freeze_always: bool,
    tripwire_policy: TripwirePolicy,
    scope: Option<DecisionScope>,
    write_scope: Option<DecisionScope>,
    message: String,
    pending_allow: Option<PendingAllow>,
}

#[derive(Debug)]
struct PendingAllow {
    lock: ledger::AdmissionLock,
    row: DecisionRow,
}

#[derive(Default)]
struct CallAudit {
    call: Option<Call>,
    failed_tool: Option<String>,
}

impl Verdict {
    fn failure(code: &'static str) -> Self {
        Self::failure_with_message(code, None)
    }

    fn failure_with_message(code: &'static str, custom_message: Option<String>) -> Self {
        let message = custom_message.unwrap_or_else(|| {
            let mut message = match code {
                "hive_frozen" => "Hive frozen. Wait for an operator to resume it.",
                "policy_missing" | "policy_invalid" => "Hive guard could not load its policy.",
                "ledger_unavailable" => "Hive guard could not record the decision.",
                "guard_deadline" => "Hive guard reached its internal deadline.",
                "guard_panic" => "Hive guard encountered an internal error.",
                "freeze_unavailable" => {
                    "Hive guard could not persist the freeze. Contact the operator."
                }
                "path_unresolved" => "Hive guard could not resolve a tool target.",
                "command_ambiguous" => "Hive guard could not classify the shell operation.",
                "subagent_workspace_unsupported" => {
                    "Antigravity native subagents must use the default workspace."
                }
                _ => "Hive guard could not validate the tool call.",
            }
            .to_owned();
            if code == "command_ambiguous" {
                message.push_str(AMBIGUOUS_GATE_REQUEST_GUIDANCE);
            }
            message
        });
        Self {
            decision: GuardDecision::Deny,
            code,
            rule: code.into(),
            class: DecisionClass::Routine,
            freeze_always: false,
            tripwire_policy: TripwirePolicy::default(),
            scope: None,
            write_scope: None,
            message,
            pending_allow: None,
        }
    }
}

impl Args {
    fn parse(args: &[OsString]) -> Option<Self> {
        let mut result = Self {
            vendor: vendor_from_args(args)?,
            session: String::new(),
            seat: String::new(),
            state_dir: PathBuf::new(),
        };
        let mut seen = [false; 4];
        if args.len() != 8 {
            return None;
        }
        for pair in args.chunks_exact(2) {
            let index = match pair[0].to_str()? {
                "--vendor" => 0,
                "--session" => {
                    result.session = pair[1].to_str()?.to_owned();
                    validate_id(&result.session).ok()?;
                    1
                }
                "--seat" => {
                    result.seat = pair[1].to_str()?.to_owned();
                    validate_id(&result.seat).ok()?;
                    2
                }
                "--state-dir" => {
                    result.state_dir = PathBuf::from(&pair[1]);
                    if !result.state_dir.is_absolute() {
                        return None;
                    }
                    3
                }
                _ => return None,
            };
            if std::mem::replace(&mut seen[index], true) {
                return None;
            }
        }
        Some(result)
    }
}

fn vendor_from_args(args: &[OsString]) -> Option<Vendor> {
    args.windows(2)
        .find(|pair| pair[0] == "--vendor")
        .and_then(|pair| pair[1].to_str())
        .and_then(Vendor::parse)
}

pub fn run_cli(args: impl IntoIterator<Item = OsString>) -> i32 {
    run_cli_with_completion(args, std::convert::identity)
}

pub fn run_cli_and_exit(args: impl IntoIterator<Item = OsString>) {
    run_cli_with_completion(args, |status| std::process::exit(status));
}

fn run_cli_with_completion<T>(
    args: impl IntoIterator<Item = OsString>,
    complete: impl FnOnce(i32) -> T,
) -> T {
    let start = Instant::now();
    let all: Vec<_> = args.into_iter().collect();
    let Some((command, args)) = all.split_first() else {
        return complete(2);
    };
    if command == "self-test" && args.is_empty() {
        return complete(i32::from(!self_test()));
    }
    if command == "cred" {
        return complete(crate::cred_broker::run_cli(args.iter().cloned()));
    }
    if command == "gate" {
        return complete(crate::gate::run_cli(args));
    }
    if command != "hook" {
        return complete(2);
    }
    #[cfg(not(test))]
    std::panic::set_hook(Box::new(|_| {}));
    let vendor = vendor_from_args(args);
    let deadline = start + INTERNAL_DEADLINE;
    let verdict = catch_unwind(AssertUnwindSafe(|| {
        Args::parse(args).map_or_else(
            || Verdict::failure("payload_invalid"),
            |args| {
                let timeout_args = args.clone();
                let receipt = Receipt::new(&args.state_dir);
                let timeout_receipt = receipt.clone();
                supervise(
                    deadline.saturating_duration_since(Instant::now()),
                    move |cancelled| process(&args, io::stdin(), cancelled, &receipt, deadline),
                    move |verdict| {
                        let row = row(&timeout_args, None, verdict);
                        if ledger::append_until(
                            &timeout_args.state_dir,
                            &row,
                            Instant::now() + AUDIT_GRACE,
                        )
                        .is_ok()
                        {
                            let _ = timeout_receipt.finish();
                        }
                    },
                )
            },
        )
    }))
    .unwrap_or_else(|_| Verdict::failure("guard_panic"));
    let status = emit(vendor, &verdict, io::stdout().lock(), io::stderr().lock());
    // For silent vendor allows, process exit itself delivers the decision.
    // Keep the OS-owned admission lock alive until that exit begins.
    complete(status)
}

fn self_test() -> bool {
    if Policy::parse(super::DEFAULT_POLICY.as_bytes()).is_err() {
        return false;
    }
    let deny = Verdict::failure("payload_invalid");
    [Vendor::Claude, Vendor::Codex, Vendor::Agy]
        .into_iter()
        .all(|vendor| {
            let mut stdout = Vec::new();
            let status = emit(Some(vendor), &deny, &mut stdout, io::sink());
            let (expected_status, pointer) = match vendor {
                Vendor::Claude => (2, "/hookSpecificOutput/permissionDecision"),
                Vendor::Codex => (0, "/hookSpecificOutput/permissionDecision"),
                Vendor::Agy => (2, "/decision"),
            };
            status == expected_status
                && serde_json::from_slice::<serde_json::Value>(&stdout).is_ok_and(|value| {
                    value.pointer(pointer).and_then(serde_json::Value::as_str) == Some("deny")
                })
        })
}

fn supervise(
    deadline: Duration,
    operation: impl FnOnce(&AtomicBool) -> Verdict + Send + 'static,
    audit_timeout: impl FnOnce(&Verdict) + Send + 'static,
) -> Verdict {
    let (send, receive) = mpsc::sync_channel(1);
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let worker = std::thread::Builder::new()
        .name("guard-evaluate".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| operation(&worker_cancelled)))
                .unwrap_or_else(|_| Verdict::failure("guard_panic"));
            let _ = send.send(result);
        });
    if worker.is_err() {
        return Verdict::failure("guard_panic");
    }
    match receive.recv_timeout(deadline) {
        Ok(verdict) => verdict,
        Err(_) => {
            cancelled.store(true, Ordering::Release);
            drop(receive);
            let verdict = Verdict::failure("guard_deadline");
            let (done, finished) = mpsc::sync_channel(1);
            let _ = std::thread::Builder::new()
                .name("guard-audit".into())
                .spawn(move || {
                    audit_timeout(&Verdict::failure("guard_deadline"));
                    let _ = done.send(());
                });
            let _ = finished.recv_timeout(AUDIT_GRACE);
            verdict
        }
    }
}

fn process(
    args: &Args,
    stdin: impl Read,
    cancelled: &AtomicBool,
    receipt: &Receipt,
    deadline: Instant,
) -> Verdict {
    if receipt.start(&args.seat).is_err() {
        return Verdict::failure("ledger_unavailable");
    }
    let mut audit = CallAudit::default();
    let result = catch_unwind(AssertUnwindSafe(|| evaluate(args, stdin, &mut audit)));
    let verdict = match result {
        Ok(Ok(verdict)) => verdict,
        Ok(Err(error)) => Verdict::failure_with_message(error.code, error.message),
        Err(_) => Verdict::failure("guard_panic"),
    };
    commit_decision(args, audit, verdict, cancelled, receipt, deadline)
}

fn commit_decision(
    args: &Args,
    audit: CallAudit,
    mut verdict: Verdict,
    cancelled: &AtomicBool,
    receipt: &Receipt,
    deadline: Instant,
) -> Verdict {
    if cancelled.load(Ordering::Acquire) {
        return Verdict::failure("guard_deadline");
    }
    let lock_deadline = deadline.checked_sub(AUDIT_GRACE).unwrap_or(deadline);
    let Ok(lock) = ledger::AdmissionLock::acquire(&args.state_dir, lock_deadline) else {
        return match verdict.class {
            DecisionClass::Tripwire => freeze_failure(),
            _ if verdict.decision == GuardDecision::Allow => Verdict::failure("ledger_unavailable"),
            _ => verdict,
        };
    };
    if cancelled.load(Ordering::Acquire) {
        return Verdict::failure("guard_deadline");
    }
    if verdict.decision == GuardDecision::Allow {
        if let Some(refusal) = frozen_refusal(lock.state_dir()) {
            verdict = refusal;
        }
    }
    let mut entry = row(args, audit.call.as_ref(), &verdict);
    entry.tool = audit.failed_tool.unwrap_or(entry.tool);
    if verdict.class == DecisionClass::Tripwire {
        if frozen::record_tripwire_locked(
            &lock,
            &freeze_record(&entry),
            verdict.freeze_always,
            verdict.tripwire_policy.freeze_after_count,
            verdict.tripwire_policy.freeze_window_secs,
        )
        .is_err()
        {
            verdict = freeze_failure();
            entry.reason_code = verdict.code.into();
        }
    }
    if cancelled.load(Ordering::Acquire) {
        return Verdict::failure("guard_deadline");
    }
    if lock.append(&entry).is_err() {
        return if verdict.decision == GuardDecision::Allow {
            Verdict::failure("ledger_unavailable")
        } else {
            verdict
        };
    }
    let _ = receipt.finish();
    if verdict.decision == GuardDecision::Allow {
        verdict.pending_allow = Some(PendingAllow { lock, row: entry });
    }
    verdict
}

fn freeze_record(entry: &DecisionRow) -> FreezeRecord {
    FreezeRecord {
        ts: entry.ts.clone(),
        seat: entry.seat.clone(),
        vendor: entry.vendor.clone(),
        tool: entry.tool.clone(),
        reason_code: entry.reason_code.clone(),
        rule_id: entry.rule_id.clone(),
        input_summary: entry.input_summary.clone(),
    }
}

fn freeze_failure() -> Verdict {
    let mut verdict = Verdict::failure("freeze_unavailable");
    verdict.class = DecisionClass::Tripwire;
    verdict
}

fn frozen_refusal(state_dir: &std::path::Path) -> Option<Verdict> {
    match frozen::is_frozen(state_dir) {
        Ok(false) => None,
        Ok(true) => Some(Verdict::failure("hive_frozen")),
        Err(_) => Some(Verdict::failure("freeze_unavailable")),
    }
}

fn recheck_allow(verdict: &Verdict) -> Option<Verdict> {
    let pending = verdict.pending_allow.as_ref()?;
    let refusal = frozen_refusal(pending.lock.state_dir())?;
    let mut correction = pending.row.clone();
    correction.ts = ledger::timestamp();
    correction.decision = refusal.decision;
    correction.reason_code = refusal.code.into();
    correction.rule_id = refusal.rule.clone();
    let _ = pending.lock.append(&correction);
    Some(refusal)
}

#[cfg(test)]
pub(crate) fn run_fixture(
    vendor: &str,
    state_dir: &std::path::Path,
    session: &str,
    seat: &str,
    input: &[u8],
) -> GuardDecision {
    run_fixture_with_limit(vendor, state_dir, session, seat, input, INTERNAL_DEADLINE)
}

#[cfg(test)]
pub(crate) fn run_fixture_with_limit(
    vendor: &str,
    state_dir: &std::path::Path,
    session: &str,
    seat: &str,
    input: &[u8],
    limit: Duration,
) -> GuardDecision {
    let args = Args {
        vendor: Vendor::parse(vendor).expect("fixture vendor"),
        state_dir: state_dir.to_owned(),
        session: session.to_owned(),
        seat: seat.to_owned(),
    };
    process(
        &args,
        input,
        &AtomicBool::new(false),
        &Receipt::new(state_dir),
        Instant::now() + limit,
    )
    .decision
}

fn evaluate(
    args: &Args,
    stdin: impl Read,
    audit: &mut CallAudit,
) -> Result<Verdict, DecisionError> {
    let mut bytes = Vec::new();
    stdin
        .take(INPUT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| DecisionError::code("payload_invalid"))?;
    if bytes.len() as u64 > INPUT_LIMIT {
        return Err(DecisionError::code("payload_invalid"));
    }
    let payload = serde_json::from_slice(&bytes).map_err(|_| "payload_invalid")?;
    let call = normalize_payload(args.vendor, &payload).inspect_err(|_| {
        audit.failed_tool = raw_tool_name(args.vendor, &payload)
            .filter(|name| !name.is_empty())
            .map(ledger::failed_tool_label);
    })?;
    let call = audit.call.insert(call);
    if let Some(conversation) = call.conversation_id.as_deref() {
        call.subagent_id = super::agy_child_id(&args.state_dir, &args.seat, conversation)
            .map_err(|_| DecisionError::code("seat_state_invalid"))?;
    }
    if frozen::is_frozen(&args.state_dir).map_err(|_| DecisionError::code("freeze_unavailable"))? {
        return Err(DecisionError::code("hive_frozen"));
    }
    let bytes = read_bounded(&args.state_dir.join(super::POLICY_FILE)).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            DecisionError::code("policy_missing")
        } else {
            DecisionError::code("policy_invalid")
        }
    })?;
    let policy = Policy::parse(&bytes).map_err(|_| DecisionError::code("policy_invalid"))?;
    let state = seat_state(&args.state_dir, &args.seat)
        .map_err(|_| DecisionError::code("seat_state_invalid"))?;
    let state_dir = super::paths::requested_spelling(&args.state_dir, &state)
        .map_err(|_| DecisionError::code("seat_state_invalid"))?;
    let identity = SeatContext {
        session: &args.session,
        seat: &args.seat,
        state_dir: &state_dir,
    };
    let evaluated = policy.decide_with_scope(call, &state, &identity)?;
    Ok(Verdict {
        decision: evaluated.action,
        code: match (evaluated.action, evaluated.rule_id.as_str()) {
            (GuardDecision::Allow, "project_runner") => "project_runner",
            (GuardDecision::Allow, "credential_broker") => "credential_broker",
            (GuardDecision::Allow, _) => "allowed",
            (GuardDecision::Deny, "agy_hook_folder_cwd") => "agy_hook_folder_cwd",
            (GuardDecision::Deny, _) => "policy_denied",
        },
        rule: evaluated.rule_id,
        class: evaluated.class,
        freeze_always: evaluated.freeze_always,
        tripwire_policy: policy.tripwire,
        scope: evaluated.scope,
        write_scope: evaluated.write_scope,
        message: evaluated.message,
        pending_allow: None,
    })
}

fn row(args: &Args, call: Option<&Call>, verdict: &Verdict) -> DecisionRow {
    DecisionRow {
        surface: SURFACE.into(),
        ts: ledger::timestamp(),
        session: args.session.clone(),
        seat: args.seat.clone(),
        vendor: args.vendor.as_str().into(),
        tool: call.map_or("unknown", |call| call.tool.as_str()).into(),
        input_summary: call
            .map_or_else(|| "hook call without validated input".into(), Call::summary),
        decision: verdict.decision,
        reason_code: verdict.code.into(),
        rule_id: verdict.rule.clone(),
        class: verdict.class,
        call_id: call.and_then(|call| call.call_id.clone()),
        scope: verdict.scope,
        write_scope: verdict.write_scope,
        subagent_id: call.and_then(|call| call.subagent_id.clone()),
        conversation_id: call.and_then(|call| call.conversation_id.clone()),
        profile: None,
        tier: None,
    }
}

fn emit(
    vendor: Option<Vendor>,
    verdict: &Verdict,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> i32 {
    // Keep the admission lock through the final check and the vendor reply.
    let refusal = recheck_allow(verdict);
    let verdict = refusal.as_ref().unwrap_or(verdict);
    if verdict.decision == GuardDecision::Allow {
        if matches!(vendor, Some(Vendor::Agy)) {
            let _ = writeln!(stdout, "{{\"decision\":\"allow\"}}");
            let _ = stdout.flush();
        }
        return 0;
    }
    let reason = format!("{} ({})", verdict.message, verdict.code);
    let reply = if matches!(vendor, Some(Vendor::Agy)) {
        serde_json::json!({ "decision": "deny", "reason": reason })
    } else {
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        })
    };
    let _ = writeln!(stdout, "{reply}");
    let _ = stdout.flush();
    let _ = writeln!(stderr, "{reason}");
    let _ = stderr.flush();
    if matches!(vendor, Some(Vendor::Codex)) {
        0
    } else {
        2
    }
}

#[test]
fn agy_schedule_ambiguity_requests_a_gate() {
    let root = tempfile::tempdir().expect("guard fixture root");
    let args = Args {
        vendor: Vendor::Agy,
        session: "hive-session".into(),
        seat: "worker-2".into(),
        state_dir: root.path().join("state"),
    };
    let payload = serde_json::json!({
        "cwd": root.path(),
        "hookEventName": "PreToolUse",
        "toolCall": {"name": "schedule", "args": {}},
    });
    let input = serde_json::to_vec(&payload).expect("fixture payload");
    let verdict = process(
        &args,
        input.as_slice(),
        &AtomicBool::new(false),
        &Receipt::new(&args.state_dir),
        Instant::now() + INTERNAL_DEADLINE,
    );
    assert_eq!(verdict.decision, GuardDecision::Deny);
    assert_eq!(verdict.code, "command_ambiguous");
    let mut output = Vec::new();
    assert_eq!(emit(Some(args.vendor), &verdict, &mut output, io::sink()), 2);
    let reply: serde_json::Value = serde_json::from_slice(&output).expect("Antigravity reply");
    let reason = reply["reason"].as_str().expect("denial reason");
    assert!(reason.contains("GATE REQUEST"), "{reason}");
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

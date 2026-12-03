use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use crate::delivery::{self, Confirmation, Delivery};

use super::{validate_agent_id, validate_session_id};
use crate::adapters::{AntigravityAdapter, CodexAdapter};
use crate::coordination::{InjectionError, InjectionReceipt};
use crate::http::error::ApiError;
use crate::http::state::AppState;

fn default_submit() -> bool {
    true
}

const INJECTION_EVIDENCE_SCOPE: &str = "submit_confirmed true means a nonce-matched user message was recorded in the agent transcript together with its turn start, inside a turn already running (a Codex steer), or in Antigravity history for a submit into an idle composer. null means unknown, pending, unavailable or not requested; transcript-pending-busy means a Codex prompt used the queue key during a turn or an Antigravity history row was recorded without an idle composer. false requires transcript timeout and visibly staged text. PTY screen activity is advisory and never confirms delivery. Transcript evidence does not identify who pressed Enter.";
const TRANSCRIPT_SYNC_WAIT: Duration = Duration::from_secs(8);
const TRANSCRIPT_WATCH_LIMIT: Duration = Duration::from_secs(60);
/// A queue-key retry into an idle Codex submits at once; wait this long for its transcript
/// turn so the receipt can say so instead of pending.
const CODEX_RETRY_CONFIRM_WAIT: Duration = Duration::from_secs(3);
/// Upper bound on watching a message queued behind a running Codex turn.
const CODEX_BUSY_WATCH_LIMIT: Duration = Duration::from_secs(30 * 60);
/// Poll interval once a watch has been renewed behind a long Codex turn.
const CODEX_BUSY_WATCH_POLL: Duration = Duration::from_secs(1);
const TRANSCRIPT_POLL: Duration = Duration::from_millis(250);
const INJECTION_ACTIVITY_OBSERVATION_WINDOW: Duration = Duration::from_millis(250);
const INJECTION_ACTIVITY_POLL_INTERVAL: Duration = Duration::from_millis(10);
const SUBMIT_KEYSTROKE: &[u8] = b"\r";
/// How long the sender watches the ring for delivery evidence after the Enter write (#256).
const SUBMIT_CONFIRMATION_WINDOW: Duration = Duration::from_millis(1500);
/// Minimum spread between the first and last observed ring change for the activity to
/// count as sustained rather than a single composer repaint.
const SUBMIT_CONFIRMATION_MIN_SPAN: Duration = Duration::from_millis(250);

struct PreWriteActivityBaseline {
    pty_size: Option<(u16, u16)>,
    input_fence: Option<(uuid::Uuid, u64)>,
    pty_observation_available: bool,
    change_offsets: Vec<Duration>,
    observation_elapsed_ms: u64,
}

impl PreWriteActivityBaseline {
    /// The initial submit is the only admission allowed after this fence.
    fn submitted_input_revision(&self, instance: uuid::Uuid) -> Option<u64> {
        self.input_fence.filter(|(current, _)| *current == instance)
            .and_then(|(_, revision)| revision.checked_add(1))
    }

    fn receiver_busy(&self) -> Option<bool> {
        self.pty_observation_available
            .then_some(pre_write_activity_is_sustained(&self.change_offsets))
    }
}

struct InjectionObservation {
    pty_observation_available: bool,
    pty_output_bytes_after: Option<usize>,
    pty_activity_observed: Option<bool>,
    observation_window_ms: u64,
    observation_elapsed_ms: u64,
    submit_confirmed: Option<bool>,
    submit_confirmation_basis: &'static str,
    submit_confirmation_window_ms: u64,
    submit_confirmation_elapsed_ms: u64,
}

struct InjectionMeasurement {
    delivery: Delivery,
    delivery_elapsed_ms: u64,
    pre_write_baseline: PreWriteActivityBaseline,
    observation: InjectionObservation,
    submit_attempts: usize,
    submit_bytes_written: usize,
    submit_retry_failure: Option<String>,
    submit_retry_keystroke: Option<&'static str>,
    receiver_turn_running: Option<bool>,
}

type InjectionTransactionMutex = tokio::sync::Mutex<()>;
type InjectionTransactionLockMap = HashMap<(usize, String), Weak<InjectionTransactionMutex>>;

/// Serialize the complete write -> observe -> optional retry transaction per runtime/agent.
///
/// The map holds only weak references, so completed transactions do not retain one mutex per
/// historical agent. Including the AppState identity keeps independent runtimes (and tests) from
/// blocking each other when they happen to use the same agent id.
fn injection_transaction_lock(state: &AppState, agent_id: &str) -> Arc<InjectionTransactionMutex> {
    static LOCKS: OnceLock<parking_lot::Mutex<InjectionTransactionLockMap>> = OnceLock::new();

    let key = (state as *const AppState as usize, agent_id.to_string());
    let mut locks = LOCKS
        .get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
        .lock();
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }

    let lock = Arc::new(InjectionTransactionMutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// Tests can close the initial observation window after one completed read.
/// No timer races an in-flight read, so absence (rather than unknown I/O) drives
/// the real retry gate. Runtime windows and timeout handling remain unchanged.
#[cfg(all(test, windows))]
fn single_read_windows() -> &'static parking_lot::Mutex<std::collections::HashSet<usize>> {
    static WINDOWS: OnceLock<parking_lot::Mutex<std::collections::HashSet<usize>>> = OnceLock::new();
    WINDOWS.get_or_init(Default::default)
}

#[cfg(all(test, windows))]
fn install_single_read_window(state: &AppState) {
    assert!(single_read_windows().lock().insert(state as *const AppState as usize));
}

#[cfg(all(test, windows))]
type BeforeSubmitRetryHook =
    std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;

#[cfg(all(test, windows))]
fn before_submit_retry_hooks() -> &'static parking_lot::Mutex<HashMap<usize, BeforeSubmitRetryHook>>
{
    static HOOKS: OnceLock<parking_lot::Mutex<HashMap<usize, BeforeSubmitRetryHook>>> =
        OnceLock::new();
    HOOKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

#[cfg(all(test, windows))]
fn install_before_submit_retry_hook<F>(state: &AppState, hook: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    before_submit_retry_hooks()
        .lock()
        .insert(state as *const AppState as usize, Box::pin(hook));
}

#[cfg(all(test, windows))]
async fn run_before_submit_retry_hook(state: &AppState) {
    let hook = before_submit_retry_hooks()
        .lock()
        .remove(&(state as *const AppState as usize));
    if let Some(hook) = hook {
        hook.await;
    }
}

impl InjectionObservation {
    fn unobserved(
        pty_observation_available: bool,
        pty_output_bytes_after: Option<usize>,
        submit_confirmation_basis: &'static str,
    ) -> Self {
        Self {
            pty_observation_available,
            pty_output_bytes_after,
            pty_activity_observed: None,
            observation_window_ms: 0,
            observation_elapsed_ms: 0,
            submit_confirmed: None,
            submit_confirmation_basis,
            submit_confirmation_window_ms: 0,
            submit_confirmation_elapsed_ms: 0,
        }
    }
}

/// Classify post-Enter ring behaviour into the tri-state delivery signal (#256, #260).
///
/// `post_submit_change_offsets` holds the elapsed time of every poll at which the ring content
/// differed from the previous poll. Changes spread over at least
/// [`SUBMIT_CONFIRMATION_MIN_SPAN`] are the signature of a composer that accepted Enter
/// and started a turn. A short isolated burst is ambiguous — a swallowed Enter also
/// repaints the composer once. Zero changes mean the Enter provably produced no visible
/// reaction, which a live TUI never does for an accepted submit. Changes spanning at least
/// half the fixed pre-write baseline identify an already-streaming receiver; only a
/// would-be positive is downgraded because that output cannot be attributed to Enter.
fn classify_screen_activity(
    post_submit_change_offsets: &[Duration],
    pre_write_change_offsets: &[Duration],
) -> (Option<bool>, &'static str) {
    let classification = match post_submit_change_offsets {
        [] => (Some(false), "no-post-submit-activity"),
        [first, .., last] if last.saturating_sub(*first) >= SUBMIT_CONFIRMATION_MIN_SPAN => {
            (Some(true), "sustained-post-submit-activity")
        }
        _ => (None, "ambiguous-post-submit-activity"),
    };

    if classification.0 == Some(true) && pre_write_activity_is_sustained(pre_write_change_offsets) {
        (None, "busy-receiver-indeterminate")
    } else {
        classification
    }
}

fn pre_write_activity_is_sustained(change_offsets: &[Duration]) -> bool {
    // Half the bounded window separates a clustered repaint burst from activity that persists
    // across a meaningful portion of the baseline, while leaving ample polling-jitter headroom.
    let minimum_busy_span = INJECTION_ACTIVITY_OBSERVATION_WINDOW / 2;
    matches!(
        change_offsets,
        [first, .., last] if last.saturating_sub(*first) >= minimum_busy_span
    )
}

fn post_submit_activity_is_sustained(change_offsets: &[Duration]) -> bool {
    matches!(
        change_offsets,
        [first, .., last]
            if last.saturating_sub(*first) >= SUBMIT_CONFIRMATION_MIN_SPAN
    )
}

async fn observe_pre_write_activity(state: &AppState, agent_id: &str) -> PreWriteActivityBaseline {
    let observation_started = Instant::now();
    let observation_deadline = observation_started + INJECTION_ACTIVITY_OBSERVATION_WINDOW;
    let Some(mut previous) = state.pty_manager.read().recent_output(agent_id) else {
        return PreWriteActivityBaseline {
            pty_size: None,
            input_fence: None,
            pty_observation_available: false,
            change_offsets: Vec::new(),
            observation_elapsed_ms: 0,
        };
    };
    let mut change_offsets = Vec::new();
    let mut pty_observation_available = true;

    loop {
        let remaining = observation_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(INJECTION_ACTIVITY_POLL_INTERVAL.min(remaining)).await;
        let Some(current) = state.pty_manager.read().recent_output(agent_id) else {
            pty_observation_available = false;
            break;
        };
        if current != previous {
            change_offsets.push(observation_started.elapsed());
            previous = current;
        }
    }

    let manager = state.pty_manager.read();
    PreWriteActivityBaseline {
        pty_size: manager.pty_size(agent_id),
        input_fence: manager.input_fence(agent_id),
        pty_observation_available,
        change_offsets,
        observation_elapsed_ms: observation_started.elapsed().as_millis() as u64,
    }
}

async fn observe_submit(
    state: &AppState,
    agent_id: &str,
    submit_keystroke_issued: bool,
    pty_output_after_write: Option<&str>,
    pre_write_change_offsets: &[Duration],
) -> InjectionObservation {
    if !submit_keystroke_issued {
        return InjectionObservation::unobserved(
            pty_output_after_write.is_some(),
            pty_output_after_write.map(str::len),
            "not-submitted",
        );
    }

    let Some(baseline) = pty_output_after_write else {
        return InjectionObservation::unobserved(false, None, "pty-unobservable");
    };

    let observation_started = Instant::now();
    let confirmation_deadline = observation_started + SUBMIT_CONFIRMATION_WINDOW;
    let mut previous = baseline.to_owned();
    let mut output_after = Some(baseline.to_owned());
    let mut first_activity_elapsed: Option<Duration> = None;
    let mut change_offsets: Vec<Duration> = Vec::new();
    let mut ring_lost = false;

    loop {
        let remaining = confirmation_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(INJECTION_ACTIVITY_POLL_INTERVAL.min(remaining)).await;
        let current = state.pty_manager.read().recent_output(agent_id);
        let Some(current) = current else {
            output_after = None;
            ring_lost = true;
            break;
        };
        let elapsed = observation_started.elapsed();
        if current != previous {
            change_offsets.push(elapsed);
            if first_activity_elapsed.is_none() {
                first_activity_elapsed = Some(elapsed);
            }
            previous = current.clone();
        }
        output_after = Some(current);
        // Once the sustained-activity criterion is met, the verdict cannot change.
        if post_submit_activity_is_sustained(&change_offsets) {
            break;
        }
    }

    let (submit_confirmed, submit_confirmation_basis) = if ring_lost {
        (None, "pty-unobservable")
    } else {
        classify_screen_activity(&change_offsets, pre_write_change_offsets)
    };

    // The legacy activity fields keep their pre-#256 meaning: did the ring change within
    // the first 250 ms, and when was that change first seen.
    let activity_within_window = first_activity_elapsed
        .is_some_and(|elapsed| elapsed <= INJECTION_ACTIVITY_OBSERVATION_WINDOW);
    let observation_elapsed = match first_activity_elapsed {
        Some(elapsed) if activity_within_window => elapsed,
        _ => INJECTION_ACTIVITY_OBSERVATION_WINDOW.min(observation_started.elapsed()),
    };
    let observation_available = output_after.is_some();
    InjectionObservation {
        pty_observation_available: observation_available,
        pty_output_bytes_after: output_after.as_ref().map(String::len),
        pty_activity_observed: observation_available.then_some(activity_within_window),
        observation_window_ms: INJECTION_ACTIVITY_OBSERVATION_WINDOW.as_millis() as u64,
        observation_elapsed_ms: observation_elapsed.as_millis() as u64,
        submit_confirmed,
        submit_confirmation_basis,
        submit_confirmation_window_ms: SUBMIT_CONFIRMATION_WINDOW.as_millis() as u64,
        submit_confirmation_elapsed_ms: observation_started.elapsed().as_millis() as u64,
    }
}

/// An active composer prompt and exact trailing marker are necessary. Raw echo
/// or unrelated activity elsewhere in the terminal cannot justify another Enter.
fn staged_text_visible(output: Option<&str>, nonce: &str) -> bool {
    let Some(output) = output else { return false };
    if nonce.is_empty() { return false; }
    let prompt = output.lines().enumerate().filter_map(|(index, line)| {
        let line = line.trim_start();
        (line.starts_with('\u{203a}') || line.starts_with('\u{276f}') || line.starts_with("> "))
            .then_some(index)
    }).last();
    let Some(prompt) = prompt else { return false };
    output.lines().skip(prompt).collect::<Vec<_>>().join("\n").trim_end().ends_with(nonce)
}

fn staged_text_in_pty(
    state: &AppState, agent_id: &str, instance: uuid::Uuid, nonce: &str, agy: bool,
) -> bool {
    let manager = state.pty_manager.read();
    if !agy {
        return staged_text_visible(manager.recent_output(agent_id).as_deref(), nonce);
    }
    agy_staged_text(&manager, agent_id, instance, nonce)
}

fn agy_staged_text(manager: &crate::pty::PtyManager, agent_id: &str, instance: uuid::Uuid, nonce: &str) -> bool {
    let Some(size) = manager.pty_size(agent_id) else { return false };
    let Some(output) = manager.output_since(agent_id, instance, 0) else { return false };
    AntigravityAdapter::composer_has_staged_text(&output.data, size, nonce)
}

fn confirmation_cwd(session: &crate::session::Session, agent: &crate::session::AgentInfo) -> std::path::PathBuf {
    use crate::pty::AgentRole;
    use crate::domain::WorkspaceStrategy;
    if session.no_git { return session.project_path.clone(); }
    if session.execution_policy.workspace_strategy == WorkspaceStrategy::SharedCell
        && matches!(agent.role, AgentRole::Queen | AgentRole::Worker { .. }) {
        return session.worktree_path.as_ref().map(std::path::PathBuf::from)
            .unwrap_or_else(|| session.project_path.clone());
    }
    let worktrees = session.project_path.join(".hive-manager/worktrees").join(&session.id);
    match &agent.role {
        AgentRole::Worker { index, .. } => worktrees.join(format!("worker-{index}")),
        AgentRole::Queen if matches!(session.session_type, crate::session::SessionType::Hive { .. }) => worktrees.join("queen"),
        _ => session.worktree_path.as_ref().map(std::path::PathBuf::from)
            .unwrap_or_else(|| session.project_path.clone()),
    }
}

fn confirmation_reader(
    state: &AppState, session_id: &str, agent_id: &str,
    submitted: Option<(&InjectionReceipt, &PreWriteActivityBaseline)>,
) -> Confirmation {
    let Some(session) = state.session_controller.read().get_session(session_id) else {
        return Confirmation::Unavailable;
    };
    let Some(agent) = session.agents.iter().find(|agent| agent.id == agent_id) else {
        return Confirmation::Unavailable;
    };
    let cwd = confirmation_cwd(&session, agent);
    #[cfg(not(test))]
    let root = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from);
    #[cfg(test)]
    let root = Some(state.storage.base_dir().join("transcript-test-home"));
    let Some(root) = root else { return Confirmation::Unavailable };
    let spawned_at = SystemTime::from(agent.transcript_spawned_at.unwrap_or(session.created_at));
    let mut confirmation = Confirmation::new(
        &agent.config.cli, agent.transcript_session_id.as_deref(), &cwd, spawned_at,
        root.join(".codex/sessions"), root.join(".claude/projects"), root.join(".gemini/antigravity-cli"),
    );
    if let (Confirmation::Agy { idle_at_submit, .. }, Some((receipt, baseline))) =
        (&mut confirmation, submitted)
    {
        // A flush inherits an older nonce. Its current footer says nothing about that submit.
        let manager = state.pty_manager.read();
        *idle_at_submit = baseline.receiver_busy() == Some(false)
            && receipt.confirmation_since == Some(receipt.write_started_at)
            && manager.instance_id(agent_id) == Some(receipt.instance_id)
            && manager.pty_size(agent_id) == baseline.pty_size
            && receipt.pty_output_before.as_deref().zip(baseline.pty_size)
                .is_some_and(|(output, size)| AntigravityAdapter::composer_is_idle(output.as_bytes(), size));
    }
    confirmation
}

fn agent_cli(state: &AppState, session_id: &str, agent_id: &str) -> Option<String> {
    state.session_controller.read().get_session(session_id)?
        .agents.into_iter().find(|agent| agent.id == agent_id)
        .map(|agent| agent.config.cli)
}

#[derive(Clone)]
struct PendingNonce {
    nonce: String,
    since: chrono::DateTime<chrono::Utc>,
    submitted_at: chrono::DateTime<chrono::Utc>,
    expires: Instant,
    state: Weak<AppState>,
}

type PendingNonceKey = (usize, String, String, uuid::Uuid);
fn pending_nonces() -> &'static parking_lot::Mutex<HashMap<PendingNonceKey, PendingNonce>> {
    static PENDING: OnceLock<parking_lot::Mutex<HashMap<PendingNonceKey, PendingNonce>>> = OnceLock::new();
    PENDING.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn pending_nonce_key(state: &AppState, session_id: &str, agent_id: &str, instance: uuid::Uuid) -> PendingNonceKey {
    (state as *const AppState as usize, session_id.to_owned(), agent_id.to_owned(), instance)
}

/// Empty flushes carry no marker. Reuse evidence only from an unexpired watch in
/// this runtime/session/agent, never another agent with the same workspace.
fn inherit_pending_nonce(state: &Arc<AppState>, session_id: &str, agent_id: &str, receipt: &mut InjectionReceipt) {
    if receipt.nonce.is_some() || !receipt.submit_keystroke_issued { return; }
    let mut pending = pending_nonces().lock();
    pending.retain(|_, value| value.expires > Instant::now() && value.state.strong_count() > 0);
    if let Some(previous) = pending.get(&pending_nonce_key(state, session_id, agent_id, receipt.instance_id)) {
        let still_pending = state.session_controller.read().get_session(session_id)
            .and_then(|session| session.agents.into_iter().find(|agent| agent.id == agent_id))
            .is_some_and(|agent| matches!(agent.status, crate::pty::AgentStatus::WaitingForInput(reason)
                if reason == format!("awaiting_injected_turn:{}", previous.submitted_at.to_rfc3339())));
        if still_pending {
            receipt.nonce = Some(previous.nonce.clone());
            receipt.confirmation_since = Some(previous.since);
            receipt.confirmation_expires = Some(previous.expires);
        }
    }
}

type SharedConfirmation = Arc<parking_lot::Mutex<Confirmation>>;

async fn poll_transcript(reader: &SharedConfirmation, nonce: &str, since: SystemTime) -> (Delivery, bool) {
    let reader = Arc::clone(reader);
    let nonce = nonce.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut reader = reader.lock();
        let result = delivery::confirm(&mut reader, &nonce, since);
        let recorded = reader.may_have_recorded_message(&nonce);
        (result, recorded)
    }).await.unwrap_or_else(|_| (Delivery::unavailable(), false))
}

async fn wait_for_transcript(reader: &SharedConfirmation, nonce: &str, since: SystemTime,
    deadline: Instant) -> (Delivery, bool) {
    let mut last = (Delivery::pending(), false);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return last; }
        last = match tokio::time::timeout(remaining, poll_transcript(reader, nonce, since)).await {
            Ok(result) => result,
            // Unknown in-flight I/O suppresses retry; ordinary polling expiry below
            // preserves the actual last observed absent/recorded verdict instead.
            Err(_) => return (Delivery::pending(), true),
        };
        if last.0.confirmed == Some(true) || last.0.basis == delivery::TRANSCRIPT_UNAVAILABLE
            || last.0.basis == delivery::TRANSCRIPT_PENDING_BUSY
            || Instant::now() >= deadline { return last; }
        tokio::time::sleep(TRANSCRIPT_POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

pub(super) fn record_delivery(state: &AppState, session_id: &str, agent_id: &str,
    receipt: &InjectionReceipt, delivery: &Delivery) {
    if !delivery.is_pending() {
        let key = pending_nonce_key(state, session_id, agent_id, receipt.instance_id);
        let mut pending = pending_nonces().lock();
        if pending.get(&key).is_some_and(|value| value.submitted_at == receipt.submitted_at) {
            pending.remove(&key);
        }
    }
    if let Err(error) = state.session_controller.read().record_instance_injection_delivery(
        session_id, agent_id, receipt.instance_id, receipt.submitted_at, delivery) {
        tracing::debug!("Delivery watch stopped for {session_id}/{agent_id}: {error}");
    }
}

/// With `extend_while_busy`, an expiring watch is renewed while Codex's title still shows its
/// running-turn spinner (up to [`CODEX_BUSY_WATCH_LIMIT`], then polling every
/// [`CODEX_BUSY_WATCH_POLL`]): a message queued behind that turn can only reach the transcript
/// once the turn ends.
fn watch_pending_delivery(state: &Arc<AppState>, session_id: &str, agent_id: &str,
    receipt: &InjectionReceipt, reader: SharedConfirmation, watch_limit: Duration,
    extend_while_busy: bool) {
    let agy = matches!(agent_cli(state, session_id, agent_id).as_deref(), Some("antigravity" | "agy"));
    let weak = Arc::downgrade(state);
    let session_id = session_id.to_owned();
    let agent_id = agent_id.to_owned();
    let receipt = receipt.clone();
    let nonce = receipt.nonce.clone().expect("submitted nonce");
    let since = SystemTime::from(receipt.confirmation_since.unwrap_or(receipt.write_started_at));
    tokio::spawn(async move {
        let started = Instant::now();
        let busy_deadline = started + CODEX_BUSY_WATCH_LIMIT.max(watch_limit);
        let mut deadline = started + watch_limit;
        let mut poll_interval = TRANSCRIPT_POLL;
        let mut message_recorded = false;
        loop {
            let Some(state) = weak.upgrade() else { return };
            if state.pty_manager.read().instance_id(&agent_id) != Some(receipt.instance_id)
                || !state.pty_manager.read().is_alive(&agent_id)
                || !state.session_controller.read().get_session(&session_id)
                    .is_some_and(|session| session.agents.iter().any(|agent| agent.id == agent_id
                        && matches!(&agent.status, crate::pty::AgentStatus::WaitingForInput(reason)
                            if reason == &format!("awaiting_injected_turn:{}", receipt.submitted_at.to_rfc3339())))) {
                return;
            }
            if Instant::now() >= deadline {
                let output = state.pty_manager.read().recent_output(&agent_id);
                if extend_while_busy && Instant::now() < busy_deadline
                    && output.as_deref().and_then(CodexAdapter::turn_running) == Some(true) {
                    deadline = (Instant::now() + TRANSCRIPT_WATCH_LIMIT).min(busy_deadline);
                    poll_interval = CODEX_BUSY_WATCH_POLL;
                } else {
                    let result = Delivery::timeout(!message_recorded
                        && staged_text_in_pty(&state, &agent_id, receipt.instance_id, &nonce, agy));
                    record_delivery(&state, &session_id, &agent_id, &receipt, &result);
                    return;
                }
            }
            // At least one poll interval, so a watch renewed at its deadline still reads once.
            let remaining = deadline.saturating_duration_since(Instant::now()).max(poll_interval);
            let polled = tokio::time::timeout(remaining, poll_transcript(&reader, &nonce, since)).await;
            let (result, recorded) = match polled {
                Ok(result) => result,
                Err(_) => {
                    // A blocking filesystem read cannot be cancelled. End this watch
                    // instead of piling more tasks onto the same reader mutex.
                    record_delivery(&state, &session_id, &agent_id, &receipt, &Delivery::unavailable());
                    return;
                }
            };
            message_recorded |= recorded;
            if result.confirmed == Some(true)
                || matches!(result.basis.as_str(), delivery::TRANSCRIPT_UNAVAILABLE | delivery::TRANSCRIPT_PENDING_BUSY)
            {
                record_delivery(&state, &session_id, &agent_id, &receipt, &result);
                return;
            }
            drop(state);
            tokio::time::sleep(poll_interval).await;
        }
    });
}

/// Agy can accept the original Enter while a retry is waiting for a blocking
/// worker. Recheck history and the current composer before issuing another Enter.
async fn write_submit_retry(
    state: &Arc<AppState>, agent_id: &str, instance: uuid::Uuid, keystroke: &'static [u8],
    agy: Option<(&SharedConfirmation, &str, SystemTime, u64)>, operator_while_frozen: bool,
) -> Result<Option<Delivery>, String> {
    let manager = Arc::clone(&state.pty_manager);
    let target = agent_id.to_owned();
    let deadline = Instant::now() + TRANSCRIPT_POLL;
    let written = if let Some((reader, nonce, since, revision)) = agy {
        let reader = Arc::clone(reader);
        let nonce = nonce.to_owned();
        // The writer and timeout race for this one permit. Once claimed, the
        // request joins the write so its receipt includes the actual attempt.
        let permit = Arc::new(AtomicBool::new(true));
        let writer_permit = Arc::clone(&permit);
        let mut write = tokio::task::spawn_blocking(move || {
            let delivery = {
                let mut reader = reader.lock();
                let delivery = delivery::confirm(&mut reader, &nonce, since);
                if !delivery.is_pending() || reader.may_have_recorded_message(&nonce) {
                    return Ok(Some(delivery));
                }
                delivery
            };
            let manager = manager.read();
            let wrote = manager.retry_staged_submit(
                &target, (instance, revision),
                || agy_staged_text(&manager, &target, instance, &nonce),
                || Instant::now() < deadline && writer_permit.swap(false, Ordering::AcqRel),
                operator_while_frozen,
            )?;
            Ok((!wrote).then_some(delivery))
        });
        match tokio::time::timeout_at(deadline.into(), &mut write).await {
            Ok(result) => result,
            Err(_) if permit.swap(false, Ordering::AcqRel) => return Ok(Some(Delivery::pending())),
            Err(_) => write.await,
        }
    } else {
        tokio::task::spawn_blocking(move || {
            let manager = manager.read();
            if operator_while_frozen {
                manager.write_instance_as_operator(&target, instance, keystroke)
            } else {
                manager.write_instance(&target, instance, keystroke)
            }
            .map(|()| None)
        }).await
    };
    match written {
        Ok(Ok(result)) => Ok(result),
        other => Err(format!("Submit retry failed: {other:?}")),
    }
}

async fn observe_injection_with_retry(
    state: &Arc<AppState>, session_id: &str, agent_id: &str,
    receipt: &InjectionReceipt, pre_write_baseline: PreWriteActivityBaseline,
) -> InjectionMeasurement {
    if let Some(delivery)=&receipt.protocol_delivery {
        record_delivery(state,session_id,agent_id,receipt,delivery);
        return InjectionMeasurement {
            delivery:delivery.clone(),delivery_elapsed_ms:receipt.observation_elapsed_ms,pre_write_baseline,
            observation:InjectionObservation {pty_observation_available:false,pty_output_bytes_after:None,pty_activity_observed:None,
                observation_window_ms:0,observation_elapsed_ms:0,submit_confirmed:None,submit_confirmation_basis:"unavailable",
                submit_confirmation_window_ms:0,submit_confirmation_elapsed_ms:0},
            submit_attempts:0,submit_bytes_written:0,submit_retry_failure:None,submit_retry_keystroke:None,receiver_turn_running:None,
        };
    }
    let started = Instant::now();
    let since = SystemTime::from(receipt.confirmation_since.unwrap_or(receipt.write_started_at));
    let reader = Arc::new(parking_lot::Mutex::new(if receipt.nonce.is_some() {
        confirmation_reader(state, session_id, agent_id, Some((receipt, &pre_write_baseline)))
    } else { Confirmation::Unavailable }));
    let nonce = receipt.nonce.as_deref().unwrap_or("");
    // A busy Codex drains input late, so its paste-burst check can turn the sender's Enter into
    // a newline and strand the message in the composer. That composer is drawn as cell diffs
    // under a spinner-driven title stream, so the raw PTY tail cannot show staged text. Codex
    // therefore retries on transcript evidence alone, with its queue key, which does nothing
    // on an empty composer (see `CodexAdapter::QUEUE_KEY`).
    let cli = agent_cli(state, session_id, agent_id);
    let codex = cli.as_deref() == Some("codex");
    let agy = matches!(cli.as_deref(), Some("antigravity" | "agy"));
    let agy_revision = agy.then(|| pre_write_baseline.submitted_input_revision(receipt.instance_id)).flatten();
    let retry_gate = || codex || ((!agy || agy_revision.is_some())
        && staged_text_in_pty(state, agent_id, receipt.instance_id, nonce, agy));
    let retry_keystroke = if codex { CodexAdapter::QUEUE_KEY } else { SUBMIT_KEYSTROKE };
    let screen = observe_submit(state, agent_id, receipt.submit_keystroke_issued,
        receipt.pty_output_after_write.as_deref(), &pre_write_baseline.change_offsets);
    let transcript = async {
        if receipt.submit_keystroke_issued {
            #[cfg(all(test, windows))]
            {
                let single_read = single_read_windows().lock()
                    .remove(&(state.as_ref() as *const AppState as usize));
                if single_read {
                    return poll_transcript(&reader, nonce, since).await;
                }
            }
            let deadline = receipt.confirmation_expires.map(|expires| expires.min(started + TRANSCRIPT_SYNC_WAIT))
                .unwrap_or(started + TRANSCRIPT_SYNC_WAIT);
            wait_for_transcript(&reader, nonce, since, deadline).await
        } else { (Delivery::unavailable(), false) }
    };
    let (observation, (mut verdict, recorded)) = tokio::join!(screen, transcript);
    let mut submit_attempts = usize::from(receipt.submit_keystroke_issued);
    let mut submit_bytes_written = receipt.submit_bytes_written;
    let mut submit_retry_failure = None;
    let mut submit_retry_keystroke = None;
    let mut receiver_turn_running = None;
    if receipt.submit_keystroke_issued && verdict.is_pending()
        && !recorded && retry_gate() {
        let latest = poll_transcript(&reader, nonce, since).await;
        verdict = latest.0;
        if verdict.is_pending() && !latest.1 && retry_gate() {
            #[cfg(all(test, windows))]
            run_before_submit_retry_hook(state).await;
            if codex {
                receiver_turn_running = state.pty_manager.read().recent_output(agent_id)
                    .as_deref().and_then(CodexAdapter::turn_running);
            }
            let result = write_submit_retry(
                state, agent_id, receipt.instance_id, retry_keystroke,
                agy_revision.map(|revision| (&reader, nonce, since, revision)),
                receipt.operator_while_frozen,
            ).await;
            match result {
                Ok(Some(rechecked)) => verdict = rechecked,
                Ok(None) => {
                    submit_attempts += 1;
                    submit_bytes_written += retry_keystroke.len();
                    submit_retry_keystroke = Some(if codex { "tab" } else { "enter" });
                    if codex && receiver_turn_running == Some(true) {
                        // Queued behind the running turn: nothing can confirm before it ends.
                        verdict = Delivery::pending_busy();
                    } else if codex {
                        let deadline = Instant::now() + CODEX_RETRY_CONFIRM_WAIT;
                        let deadline = receipt.confirmation_expires.map_or(deadline, |expires| expires.min(deadline));
                        verdict = wait_for_transcript(&reader, nonce, since, deadline).await.0;
                        // A turn that started between the spinner read and the Tab queued it.
                        if verdict.basis == delivery::TRANSCRIPT_PENDING && state.pty_manager.read()
                            .recent_output(agent_id).as_deref().and_then(CodexAdapter::turn_running) == Some(true) {
                            verdict = Delivery::pending_busy();
                        }
                    }
                }
                Err(error) => submit_retry_failure = Some(error),
            }
        }
    }
    if verdict.basis == delivery::TRANSCRIPT_PENDING
        && receipt.confirmation_expires.is_some_and(|expires| expires <= Instant::now()) {
        verdict = Delivery::timeout(false);
    }
    let busy = verdict.basis == delivery::TRANSCRIPT_PENDING_BUSY;
    if receipt.submit_keystroke_issued {
        let key = pending_nonce_key(state, session_id, agent_id, receipt.instance_id);
        let mut pending = pending_nonces().lock();
        pending.retain(|_, value| value.expires > Instant::now() && value.state.strong_count() > 0);
        pending.remove(&key);
        if verdict.is_pending() {
            let watch_limit = if busy && codex { CODEX_BUSY_WATCH_LIMIT } else { TRANSCRIPT_WATCH_LIMIT };
            pending.insert(key, PendingNonce {
                nonce: nonce.to_owned(), since: receipt.confirmation_since.unwrap_or(receipt.write_started_at),
                submitted_at: receipt.submitted_at,
                expires: receipt.confirmation_expires.unwrap_or_else(|| Instant::now() + watch_limit),
                state: Arc::downgrade(state),
            });
        }
    }
    if receipt.submit_keystroke_issued {
        record_delivery(state, session_id, agent_id, receipt, &verdict);
        // Agy's recorded queue entry does not gain turn evidence in another poll.
        if verdict.is_pending() && !(agy && busy) {
            let limit = receipt.confirmation_expires.map(|expires| expires.saturating_duration_since(Instant::now()))
                .unwrap_or(TRANSCRIPT_WATCH_LIMIT);
            // Any Codex watch may renew while the spinner shows: a single spinner read before
            // the Tab can miss a turn that queued the message.
            watch_pending_delivery(state, session_id, agent_id, receipt, reader, limit, codex);
        }
    }
    InjectionMeasurement {
        delivery: verdict, delivery_elapsed_ms: started.elapsed().as_millis() as u64,
        pre_write_baseline, observation, submit_attempts, submit_bytes_written, submit_retry_failure,
        submit_retry_keystroke, receiver_turn_running,
    }
}

pub(super) fn record_injection_submission(
    state: &AppState,
    session_id: &str,
    agent_id: &str,
    receipt: &InjectionReceipt,
) {
    if receipt.submit_keystroke_issued
        || (receipt.protocol_submission_requested && receipt.payload_bytes_written > 0) {
        state.session_controller.read().record_input_time_for_instance(session_id, agent_id, receipt.instance_id, receipt.submitted_at);
    }
    // A queued protocol receipt has no exact delayed-delivery watcher. Leave the
    // current status alone rather than creating an awaiting marker that cannot
    // be reconciled. Confirmed/failed protocol receipts and PTY keep their path.
    if receipt.protocol_delivery.as_ref().is_some_and(Delivery::is_pending) {
        return;
    }
    if let Err(error) = state.session_controller.read().record_instance_injection_submission(
        session_id,
        agent_id,
        receipt.instance_id,
        receipt.submitted_at,
        receipt.submit_keystroke_issued || (receipt.protocol_submission_requested && receipt.payload_bytes_written > 0),
    ) {
        tracing::warn!(
            "Injection succeeded but its awaiting-turn observation was not recorded for {session_id}/{agent_id}: {error}"
        );
    }
}

fn measured_response(
    message: String,
    receipt: &InjectionReceipt,
    measurement: &InjectionMeasurement,
) -> Value {
    let pre_write_baseline = &measurement.pre_write_baseline;
    let observation = &measurement.observation;
    json!({
        "status": "success",
        "message": message,
        "write_started_at": receipt.write_started_at,
        "submitted_at": receipt.submitted_at,
        "payload_bytes_written": receipt.payload_bytes_written,
        "submit_attempted": receipt.submit_keystroke_issued,
        "submit_keystroke_issued": receipt.submit_keystroke_issued,
        "submit_bytes_written": measurement.submit_bytes_written,
        "submit_attempts": measurement.submit_attempts,
        "submit_retry_failed": measurement.submit_retry_failure.is_some(),
        "submit_retry_failure": measurement.submit_retry_failure,
        "submit_retry_keystroke": measurement.submit_retry_keystroke,
        "receiver_turn_running": measurement.receiver_turn_running,
        "pre_write_pty_observation_available": pre_write_baseline.pty_observation_available,
        "pre_write_activity_change_count": pre_write_baseline.change_offsets.len(),
        "receiver_busy_before_write": pre_write_baseline.receiver_busy(),
        "pre_write_observation_window_ms": INJECTION_ACTIVITY_OBSERVATION_WINDOW.as_millis() as u64,
        "pre_write_observation_elapsed_ms": pre_write_baseline.observation_elapsed_ms,
        "pty_observation_available": observation.pty_observation_available,
        "pty_output_bytes_before": receipt.pty_output_before.as_ref().map(String::len),
        "pty_output_bytes_after_write": receipt.pty_output_after_write.as_ref().map(String::len),
        "pty_output_bytes_after": observation.pty_output_bytes_after,
        "pty_activity_observed": observation.pty_activity_observed,
        "observation_window_ms": observation.observation_window_ms,
        "observation_elapsed_ms": observation.observation_elapsed_ms,
        "submit_confirmed": measurement.delivery.confirmed,
        "submit_confirmation_source": measurement.delivery.source,
        "turn_id": measurement.delivery.turn_id,
        "submit_screen_activity": observation.submit_confirmed,
        "submit_screen_activity_basis": observation.submit_confirmation_basis,
        "submit_screen_activity_window_ms": observation.submit_confirmation_window_ms,
        "submit_screen_activity_elapsed_ms": observation.submit_confirmation_elapsed_ms,
        "submit_confirmation_basis": measurement.delivery.basis,
        "submit_confirmation_window_ms": if receipt.protocol_delivery.is_some() {3000} else {TRANSCRIPT_SYNC_WAIT.as_millis() as u64},
        "submit_confirmation_elapsed_ms": measurement.delivery_elapsed_ms,
        "evidence_scope": if receipt.protocol_delivery.is_some() {"submit_confirmed true means the held session and expected input/turn matched protocol acceptance and turn-start evidence. It confirms runtime acceptance, not successful completion. Pending and staged inputs remain unknown. No terminal keystrokes are written."} else {INJECTION_EVIDENCE_SCOPE},
    })
}

#[derive(Deserialize)]
pub struct OperatorInjectRequest {
    pub target_agent_id: String,
    pub message: String,
    #[serde(default = "default_submit")]
    pub submit: bool,
}

#[derive(Deserialize)]
pub struct QueenInjectRequest {
    pub queen_id: String,
    pub target_worker_id: String,
    pub message: String,
    #[serde(default = "default_submit")]
    pub submit: bool,
}

#[derive(Deserialize)]
pub struct EvaluatorInjectRequest {
    pub evaluator_id: String,
    pub target_agent_id: String,
    pub message: String,
    #[serde(default = "default_submit")]
    pub submit: bool,
}

fn queued_frozen_response(message: impl Into<String>) -> (axum::http::StatusCode, Json<Value>) {
    (
        axum::http::StatusCode::ACCEPTED,
        Json(json!({
            "status": "queued",
            "queued": true,
            "reason_code": "hive_frozen",
            "message": message.into(),
        })),
    )
}

fn validate_same_session_inject_target(
    state: &AppState,
    session_id: &str,
    target_agent_id: &str,
) -> Result<(), ApiError> {
    let pty = state.pty_manager.read();
    let live_target =
        pty.is_alive(target_agent_id) || pty.protocol_agent(target_agent_id).is_some();
    drop(pty);
    if live_target {
        return Ok(());
    }
    let in_roster = state
        .session_controller
        .read()
        .get_session(session_id)
        .is_some_and(|session| session.agents.iter().any(|agent| agent.id == target_agent_id));
    if in_roster {
        return Ok(());
    }
    Err(ApiError::not_found(format!(
        "Agent {target_agent_id} not found in session {session_id}"
    )))
}

/// Runs a queued injection through the exact same per-target transaction lock,
/// pre-write baseline, nonce inheritance, and post-write observe-and-retry path
/// as a live injection (#522 F4).
pub(super) async fn execute_queued_injection(
    state: &Arc<AppState>,
    session_id: &str,
    generation: u64,
    item: &crate::http::state::QueuedFrozenDelivery,
) -> Result<bool, String> {
    use crate::http::state::QueuedFrozenDelivery;
    let target_agent_id = match item {
        QueuedFrozenDelivery::OperatorInject {
            target_agent_id, ..
        }
        | QueuedFrozenDelivery::EvaluatorInject {
            target_agent_id, ..
        } => target_agent_id.clone(),
        QueuedFrozenDelivery::QueenInject {
            target_worker_id, ..
        } => target_worker_id.clone(),
        QueuedFrozenDelivery::Conversation { .. } => {
            return Err("Conversation items must be delivered via conversation storage".into());
        }
    };

    let transaction_lock = injection_transaction_lock(state, &target_agent_id);
    let _transaction_guard = transaction_lock.lock().await;
    let pre_write_baseline = observe_pre_write_activity(state, &target_agent_id).await;

    let manager = Arc::clone(&state.injection_manager);
    let observed_state = Arc::clone(state);
    let owned_session_id = session_id.to_owned();
    let owned_item = item.clone();
    let gate_state = Arc::clone(state);
    // #522 F4 fix-confirm: the PTY write runs under the queue lock after a final
    // frozen/stopped/discarded check, so Abort or Clear can never be followed by
    // this write. `Ok(false)` means nothing was written.
    let gated = tokio::task::spawn_blocking(move || {
        let gate_session_id = owned_session_id.clone();
        gate_state.with_frozen_delivery_gate(&gate_session_id, generation, move || match owned_item {
        QueuedFrozenDelivery::OperatorInject {
            target_agent_id,
            message,
            submit,
        } => manager
            .read()
            .operator_inject(&owned_session_id, &target_agent_id, &message, submit)
            .map_err(|error| error.to_string()),
        QueuedFrozenDelivery::QueenInject {
            queen_id,
            target_worker_id,
            message,
            submit,
        } => {
            let receipt = manager
                .read()
                .queen_inject(
                    &owned_session_id,
                    &queen_id,
                    &target_worker_id,
                    &message,
                    submit,
                )
                .map_err(|error| error.to_string())?;
            crate::coordination::role_contract::observe_from_state(
                &observed_state,
                &owned_session_id,
                &queen_id,
                crate::coordination::role_contract::Channel::QueenInject,
                &message,
                false,
            );
            Ok(receipt)
        }
        QueuedFrozenDelivery::EvaluatorInject {
            evaluator_id,
            target_agent_id,
            message,
            submit,
        } => {
            let receipt = manager
                .read()
                .evaluator_inject(
                    &owned_session_id,
                    &evaluator_id,
                    &target_agent_id,
                    &message,
                    submit,
                )
                .map_err(|error| error.to_string())?;
            crate::coordination::role_contract::observe_from_state(
                &observed_state,
                &owned_session_id,
                &evaluator_id,
                crate::coordination::role_contract::Channel::EvaluatorInject,
                &message,
                false,
            );
            Ok(receipt)
        }
        QueuedFrozenDelivery::Conversation { .. } => {
            Err("Unexpected conversation item in queued injection".into())
        }
    })
    })
    .await
    .map_err(|error| format!("Queued injection task failed: {error}"))?;
    let Some(write_result) = gated else {
        return Ok(false);
    };
    let mut receipt = write_result?;

    inherit_pending_nonce(state, session_id, &target_agent_id, &mut receipt);
    record_injection_submission(state, session_id, &target_agent_id, &receipt);
    let _measurement = observe_injection_with_retry(
        state,
        session_id,
        &target_agent_id,
        &receipt,
        pre_write_baseline,
    )
    .await;
    Ok(true)
}

pub async fn operator_inject(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(payload): Json<OperatorInjectRequest>,
) -> Result<(axum::http::StatusCode, Json<Value>), ApiError> {
    // #499: only a request carrying the operator token reaches a frozen hive immediately.
    // Non-operator injects for the frozen session are queued and delivered in order on resume (#522).
    let verified = crate::operator_auth::verify(&headers);
    validate_session_id(&id)?;
    validate_agent_id(&payload.target_agent_id)?;

    let target_agent_id = payload.target_agent_id.clone();
    let message_text = payload.message.clone();
    let submit = payload.submit;
    let transaction_lock = injection_transaction_lock(&state, &target_agent_id);
    let _transaction_guard = transaction_lock.lock().await;
    for attempt in 0..2 {
        let pre_write_baseline = observe_pre_write_activity(&state, &target_agent_id).await;
        let injection_target_agent_id = target_agent_id.clone();
        let manager = Arc::clone(&state.injection_manager);
        let injection_session_id = id.clone();
        let message_for_call = message_text.clone();
        let injection_result = tokio::task::spawn_blocking(move || {
            let manager = manager.read();
            let inject = if verified {
                crate::coordination::InjectionManager::operator_inject_verified
            } else {
                crate::coordination::InjectionManager::operator_inject
            };
            inject(
                &manager,
                &injection_session_id,
                &injection_target_agent_id,
                &message_for_call,
                submit,
            )
        })
        .await
        .map_err(|error| ApiError::internal(format!("Injection task failed: {error}")))?;
        let mut receipt = match injection_result {
            Ok(receipt) => receipt,
            Err(InjectionError::HiveFrozen)
                if !verified
                    && crate::session::tripwire::managed_session_id(&target_agent_id)
                        == Some(id.as_str()) =>
            {
                validate_same_session_inject_target(&state, &id, &target_agent_id)?;
                match state.try_enqueue_if_frozen(
                    &id,
                    crate::http::state::QueuedFrozenDelivery::OperatorInject {
                        target_agent_id: target_agent_id.clone(),
                        message: message_text.clone(),
                        submit,
                    },
                ) {
                    crate::http::state::FrozenEnqueueOutcome::Queued => {
                        return Ok(queued_frozen_response(format!(
                            "Hive is frozen; injection queued for session {id} and will deliver on resume"
                        )));
                    }
                    crate::http::state::FrozenEnqueueOutcome::QueueFull => {
                        return Err(frozen_queue_full_error());
                    }
                    crate::http::state::FrozenEnqueueOutcome::SessionStopped => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                    crate::http::state::FrozenEnqueueOutcome::Unavailable(message) => {
                        return Err(ApiError::internal(message));
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen if attempt == 0 => {
                        continue;
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                }
            }
            Err(InjectionError::HiveFrozen) => {
                return Err(map_injection_error(InjectionError::HiveFrozen))
            }
            Err(other) => return Err(ApiError::internal(other.to_string())),
        };
        inherit_pending_nonce(&state, &id, &target_agent_id, &mut receipt);
        record_injection_submission(&state, &id, &target_agent_id, &receipt);
        let measurement =
            observe_injection_with_retry(&state, &id, &target_agent_id, &receipt, pre_write_baseline)
                .await;

        return Ok((
            axum::http::StatusCode::OK,
            Json(measured_response(
                format!("Operator injection sent to session {}", id),
                &receipt,
                &measurement,
            )),
        ));
    }
    Err(map_injection_error(InjectionError::HiveFrozen))
}

pub async fn queen_inject(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(payload): Json<QueenInjectRequest>,
) -> Result<(axum::http::StatusCode, Json<Value>), ApiError> {
    validate_session_id(&id)?;
    validate_agent_id(&payload.queen_id)?;
    validate_agent_id(&payload.target_worker_id)?;
    let queen_id = payload.queen_id.clone();
    let target_worker_id = payload.target_worker_id.clone();
    let message_text = payload.message.clone();
    let submit = payload.submit;
    let transaction_lock = injection_transaction_lock(&state, &target_worker_id);
    let _transaction_guard = transaction_lock.lock().await;
    for attempt in 0..2 {
        let pre_write_baseline = observe_pre_write_activity(&state, &target_worker_id).await;
        let injection_target_worker_id = target_worker_id.clone();
        let manager = Arc::clone(&state.injection_manager);
        let observed_state = Arc::clone(&state);
        let injection_session_id = id.clone();
        let queen_for_call = queen_id.clone();
        let message_for_call = message_text.clone();
        let injection_result = tokio::task::spawn_blocking(move || {
            let receipt = manager.read().queen_inject(
                &injection_session_id,
                &queen_for_call,
                &injection_target_worker_id,
                &message_for_call,
                submit,
            )?;
            crate::coordination::role_contract::observe_from_state(
                &observed_state,
                &injection_session_id,
                &queen_for_call,
                crate::coordination::role_contract::Channel::QueenInject,
                &message_for_call,
                false,
            );
            Ok(receipt)
        })
        .await
        .map_err(|error| ApiError::internal(format!("Injection task failed: {error}")))?;
        let mut receipt = match injection_result {
            Ok(receipt) => receipt,
            Err(InjectionError::HiveFrozen)
                if crate::session::tripwire::managed_session_id(&target_worker_id)
                    == Some(id.as_str()) =>
            {
                validate_same_session_inject_target(&state, &id, &target_worker_id)?;
                match state.try_enqueue_if_frozen(
                    &id,
                    crate::http::state::QueuedFrozenDelivery::QueenInject {
                        queen_id: queen_id.clone(),
                        target_worker_id: target_worker_id.clone(),
                        message: message_text.clone(),
                        submit,
                    },
                ) {
                    crate::http::state::FrozenEnqueueOutcome::Queued => {
                        return Ok(queued_frozen_response(format!(
                            "Hive is frozen; Queen injection queued for session {id} and will deliver on resume"
                        )));
                    }
                    crate::http::state::FrozenEnqueueOutcome::QueueFull => {
                        return Err(frozen_queue_full_error());
                    }
                    crate::http::state::FrozenEnqueueOutcome::SessionStopped => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                    crate::http::state::FrozenEnqueueOutcome::Unavailable(message) => {
                        return Err(ApiError::internal(message));
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen if attempt == 0 => {
                        continue;
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                }
            }
            Err(error) => return Err(map_injection_error(error)),
        };
        inherit_pending_nonce(&state, &id, &target_worker_id, &mut receipt);
        record_injection_submission(&state, &id, &target_worker_id, &receipt);
        let measurement = observe_injection_with_retry(
            &state,
            &id,
            &target_worker_id,
            &receipt,
            pre_write_baseline,
        )
        .await;

        return Ok((
            axum::http::StatusCode::OK,
            Json(measured_response(
                format!("Queen injection sent to session {}", id),
                &receipt,
                &measurement,
            )),
        ));
    }
    Err(map_injection_error(InjectionError::HiveFrozen))
}

pub async fn evaluator_inject(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(payload): Json<EvaluatorInjectRequest>,
) -> Result<(axum::http::StatusCode, Json<Value>), ApiError> {
    validate_session_id(&id)?;
    validate_agent_id(&payload.evaluator_id)?;
    validate_agent_id(&payload.target_agent_id)?;
    let evaluator_id = payload.evaluator_id.clone();
    let target_agent_id = payload.target_agent_id.clone();
    let message_text = payload.message.clone();
    let submit = payload.submit;
    let transaction_lock = injection_transaction_lock(&state, &target_agent_id);
    let _transaction_guard = transaction_lock.lock().await;
    for attempt in 0..2 {
        let pre_write_baseline = observe_pre_write_activity(&state, &target_agent_id).await;
        let injection_target_agent_id = target_agent_id.clone();
        let manager = Arc::clone(&state.injection_manager);
        let observed_state = Arc::clone(&state);
        let injection_session_id = id.clone();
        let evaluator_for_call = evaluator_id.clone();
        let message_for_call = message_text.clone();
        let injection_result = tokio::task::spawn_blocking(move || {
            let receipt = manager.read().evaluator_inject(
                &injection_session_id,
                &evaluator_for_call,
                &injection_target_agent_id,
                &message_for_call,
                submit,
            )?;
            crate::coordination::role_contract::observe_from_state(
                &observed_state,
                &injection_session_id,
                &evaluator_for_call,
                crate::coordination::role_contract::Channel::EvaluatorInject,
                &message_for_call,
                false,
            );
            Ok(receipt)
        })
        .await
        .map_err(|error| ApiError::internal(format!("Injection task failed: {error}")))?;
        let mut receipt = match injection_result {
            Ok(receipt) => receipt,
            Err(InjectionError::HiveFrozen)
                if crate::session::tripwire::managed_session_id(&target_agent_id)
                    == Some(id.as_str()) =>
            {
                validate_same_session_inject_target(&state, &id, &target_agent_id)?;
                match state.try_enqueue_if_frozen(
                    &id,
                    crate::http::state::QueuedFrozenDelivery::EvaluatorInject {
                        evaluator_id: evaluator_id.clone(),
                        target_agent_id: target_agent_id.clone(),
                        message: message_text.clone(),
                        submit,
                    },
                ) {
                    crate::http::state::FrozenEnqueueOutcome::Queued => {
                        return Ok(queued_frozen_response(format!(
                            "Hive is frozen; Evaluator injection queued for session {id} and will deliver on resume"
                        )));
                    }
                    crate::http::state::FrozenEnqueueOutcome::QueueFull => {
                        return Err(frozen_queue_full_error());
                    }
                    crate::http::state::FrozenEnqueueOutcome::SessionStopped => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                    crate::http::state::FrozenEnqueueOutcome::Unavailable(message) => {
                        return Err(ApiError::internal(message));
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen if attempt == 0 => {
                        continue;
                    }
                    crate::http::state::FrozenEnqueueOutcome::NotFrozen => {
                        return Err(map_injection_error(InjectionError::HiveFrozen));
                    }
                }
            }
            Err(error) => return Err(map_injection_error(error)),
        };
        inherit_pending_nonce(&state, &id, &target_agent_id, &mut receipt);
        record_injection_submission(&state, &id, &target_agent_id, &receipt);
        let measurement = observe_injection_with_retry(
            &state,
            &id,
            &target_agent_id,
            &receipt,
            pre_write_baseline,
        )
        .await;

        return Ok((
            axum::http::StatusCode::OK,
            Json(measured_response(
                format!("Evaluator injection sent to session {}", id),
                &receipt,
                &measurement,
            )),
        ));
    }
    Err(map_injection_error(InjectionError::HiveFrozen))
}

fn map_injection_error(error: InjectionError) -> ApiError {
    match error {
        InjectionError::HiveFrozen => frozen_injection_error(),
        InjectionError::NotAuthorized(message) => {
            ApiError::new(axum::http::StatusCode::FORBIDDEN, message)
        }
        InjectionError::AgentNotFound(message) | InjectionError::SessionNotFound(message) => {
            ApiError::not_found(message)
        }
        other => ApiError::internal(other.to_string()),
    }
}

pub(super) fn frozen_injection_error() -> ApiError {
    ApiError::conflict_with_details(
        InjectionError::HiveFrozen.to_string(),
        std::collections::HashMap::from([("reason_code".into(), serde_json::json!("hive_frozen"))]),
    )
}

pub(super) fn frozen_queue_full_error() -> ApiError {
    ApiError::service_unavailable_with_details(
        "Hive frozen message queue is full; resume or abort the frozen session to free capacity",
        std::collections::HashMap::from([(
            "reason_code".into(),
            serde_json::json!("hive_frozen_queue_full"),
        )]),
    )
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::coordination::{InjectionManager, QueueManager};
    use crate::domain::HiveExecutionPolicy;
    use crate::events::EventBus;
    use crate::pty::{AgentConfig, AgentRole, AgentStatus, PtyManager};
    use crate::session::{
        AgentInfo, AuthStrategy, Session, SessionController, SessionState, SessionType,
    };
    use crate::storage::{ApplicationStateDb, QueueRepo, SessionStorage};
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        routing::{delete, post},
        Router,
    };
    use chrono::{Duration as ChronoDuration, Utc};
    use parking_lot::RwLock;
    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tower::ServiceExt;

    const SESSION_ID: &str = "inject-test";
    const AGENT_ID: &str = "inject-test-worker-1";
    const QUEEN_ID: &str = "inject-test-queen";
    const QA_WORKER_ID: &str = "inject-test-qa-worker-1";

    fn agent(id: &str, role: AgentRole) -> AgentInfo {
        AgentInfo {
            work_state: None,
            id: id.to_string(),
            role,
            status: AgentStatus::Running,
            config: AgentConfig::default(),
            parent_id: None,
            role_definition_id: None,
            role_definition_version: None,
            commit_sha: None,
            base_commit_sha: None,
            transcript_spawned_at: None,
            provider_session_id: None,
            transcript_session_id: None,
        }
    }

    fn running_test_session(project_path: std::path::PathBuf) -> Session {
        let now = Utc::now();
        Session {
            id: SESSION_ID.to_string(),
            name: None,
            color: None,
            session_type: SessionType::Hive { worker_count: 1 },
            project_path,
            state: SessionState::Running,
            created_at: now,
            last_activity_at: now,
            agents: vec![
                agent(
                    AGENT_ID,
                    AgentRole::Worker {
                        index: 1,
                        parent: None,
                    },
                ),
                agent(QUEEN_ID, AgentRole::Queen),
                agent(
                    QA_WORKER_ID,
                    AgentRole::QaWorker {
                        index: 1,
                        parent: Some("inject-test-evaluator".to_string()),
                    },
                ),
            ],
            default_cli: "claude".to_string(),
            default_model: None,
            default_principal_cli: None,
            default_principal_model: None,
            default_principal_flags: Vec::new(),
            execution_policy: HiveExecutionPolicy::default(),
            qa_workers: Vec::new(),
            max_qa_iterations: 3,
            qa_timeout_secs: 300,
            qa_inconclusive_at: None,
            auth_strategy: AuthStrategy::default(),
            worktree_path: None,
            worktree_branch: None,
            no_git: true,
            agent_resume_report: Vec::new(),
            resume_report: None,
        }
    }

    fn setup_test_app() -> (TempDir, Router, Arc<AppState>) {
        let temp_dir = TempDir::new().unwrap();
        let storage =
            Arc::new(SessionStorage::new_with_base(temp_dir.path().to_path_buf()).unwrap());
        storage.create_session_dir(SESSION_ID).unwrap();
        let config = Arc::new(tokio::sync::RwLock::new(storage.load_config().unwrap()));
        let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
        pty_manager
            .write()
            .create_session(
                AGENT_ID.to_string(),
                AgentRole::Worker {
                    index: 1,
                    parent: None,
                },
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        pty_manager
            .write()
            .create_session(
                QUEEN_ID.to_string(),
                AgentRole::Queen,
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        pty_manager
            .write()
            .create_session(
                QA_WORKER_ID.to_string(),
                AgentRole::QaWorker {
                    index: 1,
                    parent: Some("inject-test-evaluator".to_string()),
                },
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        let session_controller = Arc::new(RwLock::new(SessionController::new(pty_manager.clone())));
        session_controller.write().set_storage(storage.clone());
        session_controller
            .read()
            .insert_test_session(running_test_session(temp_dir.path().to_path_buf()));
        session_controller
            .read()
            .update_session_metadata(SESSION_ID, None, None)
            .unwrap();
        let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
            pty_manager.clone(),
            SessionStorage::new_with_base(temp_dir.path().to_path_buf()).unwrap(),
        )));
        let event_bus = EventBus::new(storage.base_dir().clone());
        let app_state_db = Arc::new(ApplicationStateDb::open_in_memory().unwrap());
        let queue_repo = Arc::new(QueueRepo::new(app_state_db.clone()));
        queue_repo.ensure_schema().unwrap();
        let queue_manager = Arc::new(QueueManager::new(queue_repo, event_bus.clone()));
        let state = Arc::new(AppState::new(
            config,
            pty_manager,
            session_controller,
            injection_manager,
            storage,
            event_bus,
            app_state_db,
            queue_manager,
            None,
        ));
        let app = Router::new()
            .route("/api/sessions/{id}/agents/{agent}", delete(super::super::agents::stop_agent))
            .route("/api/sessions/{id}/agents/{agent}/input", post(super::super::agents::send_agent_input))
            .route("/api/sessions/{id}/inject", post(operator_inject))
            .route(
                "/api/sessions/{id}/tripwire/resume",
                post(crate::http::handlers::tripwire_operator::resume_tripwire),
            )
            .route("/api/sessions/{id}/inject/queen", post(queen_inject))
            .route(
                "/api/sessions/{id}/inject/evaluator",
                post(evaluator_inject),
            )
            .with_state(state.clone());

        (temp_dir, app, state)
    }

    async fn assert_terminal_rearms_finished_work(action: &str) {
        use crate::actions::{build_registry, ActionContext, Caller};
        use crate::session::work_state::WorkState;
        let (_temp, _app, state) = setup_test_app();
        state.session_controller.read().update_heartbeat(
            SESSION_ID, QUEEN_ID, "completed", None).unwrap();
        let work_state = || state.session_controller.read().get_session(SESSION_ID).unwrap()
            .agents.into_iter().find(|agent| agent.id == QUEEN_ID).unwrap().work_state;
        assert_eq!(work_state(), Some(WorkState::Finished), "fixture starts finished");
        let ctx = ActionContext::new(Caller::Frontend, state.clone());
        build_registry().dispatch(action, &ctx, json!({"id": QUEEN_ID, "data": "follow up"}))
            .await.unwrap();
        assert_eq!(work_state(), Some(WorkState::Working), "{action} re-arms controller work state");
        assert!(state.pty_manager.read().is_alive(QUEEN_ID), "no retirement involved");
    }

    #[tokio::test]
    async fn g45_terminal_write_rearms_controller_finished_work() {
        assert_terminal_rearms_finished_work("pty.write").await;
    }

    #[tokio::test]
    async fn g45_terminal_paste_rearms_controller_finished_work() {
        assert_terminal_rearms_finished_work("pty.paste").await;
    }

    #[tokio::test]
    async fn g45_http_agent_input_records_submission() {
        let (_temp, app, state) = setup_test_app();
        let (status, _) = post_inject(app, "/api/sessions/inject-test/agents/inject-test-worker-1/input",
            json!({"input": "follow up"})).await;
        assert_eq!(status, StatusCode::CREATED);
        let controller = state.session_controller.read();
        assert!(controller.latest_input_at(SESSION_ID, AGENT_ID).is_some(), "HTTP input records controller input");
        assert!(controller.get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).is_some_and(|agent|
                matches!(agent.status, AgentStatus::WaitingForInput(reason)
                    if reason.starts_with("awaiting_injected_turn:"))), "HTTP input records awaiting submission");
    }

    #[tokio::test]
    async fn g45_http_protocol_input_applies_confirmed_delivery() {
        let (_temp, app, state) = setup_test_app();
        state.transports().register(SESSION_ID, AGENT_ID, None,
            crate::http::tests_transport::FakeTransport::new()).unwrap();
        let (status, _) = post_inject(app, "/api/sessions/inject-test/agents/inject-test-worker-1/input",
            json!({"input": "confirm"})).await;
        assert_eq!(status, StatusCode::CREATED);
        let controller = state.session_controller.read();
        assert!(controller.latest_input_at(SESSION_ID, AGENT_ID).is_some());
        assert!(matches!(controller.get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::Running),
            "confirmed protocol input does not remain awaiting delivery");
    }

    fn respawn_fixture_agent(state: &AppState) {
        let manager = state.pty_manager.read();
        manager.kill(AGENT_ID).unwrap();
        manager.create_session(AGENT_ID.into(), AgentRole::Worker { index: 1, parent: None },
            "claude", &[], None, 80, 24).unwrap();
    }

    #[tokio::test]
    async fn g45_stale_receipt_cannot_mark_or_write_same_id_replacement() {
        let (_temp, _app, state) = setup_test_app();
        let mut receipt = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "old turn", true).unwrap();
        respawn_fixture_agent(&state);
        // Even a timestamp after replacement cannot compensate for a wrong UUID.
        receipt.submitted_at = Utc::now();
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &receipt);
        let controller = state.session_controller.read();
        assert_eq!(controller.latest_input_at(SESSION_ID, AGENT_ID), None, "old receipt cannot record replacement input");
        assert!(matches!(controller.get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::Running), "old receipt cannot mark replacement awaiting");
        drop(controller);
        let manager = state.pty_manager.read();
        let fence = manager.input_fence(AGENT_ID);
        assert!(manager.write_instance(AGENT_ID, receipt.instance_id, b"retry").is_err());
        assert!(manager.submit_instance(AGENT_ID, receipt.instance_id, b"submit").is_err());
        assert!(manager.write_bracketed_instance(AGENT_ID, receipt.instance_id, b"paste").is_err());
        assert_eq!(manager.input_fence(AGENT_ID), fence, "stale admission does not revise replacement input");
        assert!(manager.write_records_for_test(AGENT_ID).unwrap().is_empty(), "replacement receives no stale bytes");
        receipt.instance_id = manager.instance_id(AGENT_ID).unwrap();
        receipt.submitted_at = manager.spawned_at(AGENT_ID).unwrap() - ChronoDuration::microseconds(1);
        drop(manager);
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &receipt);
        assert_eq!(state.session_controller.read().latest_input_at(SESSION_ID, AGENT_ID), None,
            "pre-spawn timestamp is rejected even with current UUID");
        assert!(matches!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::Running),
            "pre-spawn timestamp cannot mark current instance awaiting");
    }

    #[tokio::test]
    async fn g45_manager_admission_rejects_replaced_instance() {
        let (_temp, _app, state) = setup_test_app();
        let old = state.pty_manager.read().instance_id(AGENT_ID).unwrap();
        respawn_fixture_agent(&state);
        let manager = state.pty_manager.read();
        let fence = manager.input_fence(AGENT_ID);
        assert!(manager.write_instance(AGENT_ID, old, b"retry").is_err(), "stale raw write is rejected at admission");
        assert!(manager.submit_instance(AGENT_ID, old, b"submit").is_err(), "stale submit is rejected at admission");
        assert!(manager.write_bracketed_instance(AGENT_ID, old, b"paste").is_err(), "stale paste is rejected at admission");
        assert_eq!(manager.input_fence(AGENT_ID), fence);
        assert!(manager.write_records_for_test(AGENT_ID).unwrap().is_empty());
    }

    #[tokio::test]
    async fn g45_submission_rejects_timestamp_before_current_spawn() {
        let (_temp, _app, state) = setup_test_app();
        let mut receipt = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "turn", true).unwrap();
        receipt.submitted_at = state.pty_manager.read().spawned_at(AGENT_ID).unwrap() - ChronoDuration::microseconds(1);
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &receipt);
        assert!(matches!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::Running),
            "pre-spawn submission cannot mark current instance awaiting");
    }

    #[tokio::test]
    async fn g45_retry_after_respawn_never_writes_replacement() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let staged = stage_after_write(state.clone());
        let replace_state = state.clone();
        install_before_submit_retry_hook(&state, async move { respawn_fixture_agent(&replace_state); });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id": AGENT_ID, "message": "old turn"})).await;
        staged.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_retry_failed"], true, "retry fails closed after respawn");
        assert_eq!(response["submit_attempts"], 1);
        assert!(writes(&state).is_empty(), "delayed retry cannot write replacement");
        assert_eq!(state.session_controller.read().latest_input_at(SESSION_ID, AGENT_ID), None);
    }

    #[tokio::test]
    async fn g45_empty_flush_never_inherits_replaced_instance_nonce() {
        let (_temp, _app, state) = setup_test_app();
        let old = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "old turn", true).unwrap();
        respawn_fixture_agent(&state);
        let mut flush = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "", true).unwrap();
        assert_ne!(old.instance_id, flush.instance_id);
        // Make the roster marker match too: the pending map's identity is the fence.
        state.session_controller.read().record_instance_injection_submission(
            SESSION_ID, AGENT_ID, flush.instance_id, flush.submitted_at, true).unwrap();
        let key = pending_nonce_key(&state, SESSION_ID, AGENT_ID, old.instance_id);
        pending_nonces().lock().insert(key.clone(), PendingNonce {
            nonce: old.nonce.unwrap(), since: old.write_started_at, submitted_at: flush.submitted_at,
            expires: Instant::now() + Duration::from_secs(30), state: Arc::downgrade(&state),
        });
        inherit_pending_nonce(&state, SESSION_ID, AGENT_ID, &mut flush);
        pending_nonces().lock().remove(&key);
        assert_eq!(flush.nonce, None, "empty flush must not inherit another runtime's nonce");
    }

    #[tokio::test]
    async fn g45_older_submission_cannot_replace_newer_awaiting_marker() {
        let (_temp, _app, state) = setup_test_app();
        let older = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "first", true).unwrap();
        let newer = state.injection_manager.read().operator_inject(SESSION_ID, AGENT_ID, "second", true).unwrap();
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &newer);
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &older);
        let controller = state.session_controller.read();
        assert_eq!(controller.latest_input_at(SESSION_ID, AGENT_ID), Some(newer.submitted_at));
        assert!(matches!(controller.get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::WaitingForInput(reason)
                if reason == format!("awaiting_injected_turn:{}", newer.submitted_at.to_rfc3339())),
            "an older HTTP receipt cannot replace the newer marker");
    }

    #[tokio::test]
    async fn g46_delete_stops_exact_instance_requeues_claim_without_completion() {
        use crate::domain::event::EventType;
        use crate::orchestrator::work_graph::{BindingRef, NodeContract, NodeKind, NodeStatus, TaskGraph, WorkNode};
        use crate::orchestrator::work_graph::runtime::{derive_runtime_graph, RuntimeOutcomeStatus};
        use crate::storage::queue::{QueueRow, QueueStatus};
        let (_temp, app, state) = setup_test_app();
        state.session_controller.write().set_event_bus(state.event_bus.clone());
        let instance = state.pty_manager.read().instance_id(AGENT_ID).unwrap();
        let row = QueueRow {
            id: "g46-row".into(), task_id: Some("T1".into()), session_id: SESSION_ID.into(),
            worker_id: AGENT_ID.into(), role_type: "backend".into(), cli: "claude".into(),
            status: QueueStatus::Running, payload: json!({}), attempts: 1, continuation_count: 0,
            no_progress_count: 0, last_status: None, heartbeat_at: None, assignment_id: 1,
            blocked_reason: None, created_at: 1, updated_at: 1,
        };
        state.queue_manager.repo().enqueue(&row).unwrap();
        let mut second = row.clone();
        second.id = "g46-second-row".into();
        second.task_id = Some("T2".into());
        state.queue_manager.repo().enqueue(&second).unwrap();
        let plan = TaskGraph::new(vec![WorkNode::new("T1", NodeKind::Task, "stopped task",
            NodeContract::default(), BindingRef::Role("backend".into()), NodeStatus::Running)], vec![]);
        let mut events = state.event_bus.subscribe();
        let response = app.oneshot(Request::builder().method("DELETE")
            .uri("/api/sessions/inject-test/agents/inject-test-worker-1")
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(state.pty_manager.read().instance_id(AGENT_ID), None, "DELETE kills the targeted instance");
        assert!(!state.pty_manager.read().is_alive(AGENT_ID));
        assert!(matches!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status,
            AgentStatus::WaitingForInput(reason) if reason == "stopped_by_operator"),
            "unfinished stop has an explicit resumable marker");
        assert_eq!(state.queue_manager.repo().get_row("g46-row").unwrap().unwrap().status, QueueStatus::Queued,
            "stop releases the running claim rather than finalizing it");
        assert_eq!(state.queue_manager.repo().get_row("g46-second-row").unwrap().unwrap().status, QueueStatus::Queued,
            "stop releases every active claim owned by the stopped principal");
        assert_eq!(state.queue_manager.project_queue_statuses(SESSION_ID, &plan).unwrap().nodes[0].status,
            NodeStatus::Ready, "stopped node becomes schedulable again");
        let mut recorded = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !recorded.iter().any(|event: &crate::domain::event::Event|
                matches!(event.event_type, EventType::AgentStopped | EventType::AgentCompleted)) {
                recorded.push(events.recv().await.unwrap());
            }
        }).await.expect("manual stop event is emitted");
        while let Ok(event) = events.try_recv() { recorded.push(event); }
        assert!(recorded.iter().all(|event| event.event_type != EventType::AgentCompleted),
            "DELETE must not emit AgentCompleted");
        let stopped = recorded.iter().find(|event| event.event_type == EventType::AgentStopped).unwrap();
        assert_eq!(stopped.payload["instance_id"], instance.to_string());
        assert!(recorded.iter().all(|event| event.event_type != EventType::AgentCompleted),
            "DELETE must not emit AgentCompleted");
        assert!(recorded.iter().all(|event| event.event_type != EventType::ArtifactUpdated),
            "DELETE must not harvest completion artifacts");
        let runtime = derive_runtime_graph(Some(&plan), &recorded, &[], &[], &[]);
        assert!(runtime.outcomes.iter().all(|outcome| outcome.completion_evidence.is_none()
            && !matches!(outcome.status, RuntimeOutcomeStatus::Completed | RuntimeOutcomeStatus::Finalized)),
            "DELETE must create no runtime Completion");
        assert_ne!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().work_state,
            Some(crate::session::work_state::WorkState::Finished), "stop does not earn Finished work state");
    }

    #[tokio::test]
    async fn g46_stale_stop_does_not_kill_or_mark_replacement() {
        let (_temp, _app, state) = setup_test_app();
        let old = state.pty_manager.read().instance_id(AGENT_ID).unwrap();
        respawn_fixture_agent(&state);
        let current = state.pty_manager.read().instance_id(AGENT_ID).unwrap();
        assert!(state.session_controller.read().stop_agent_instance(SESSION_ID, AGENT_ID, old).is_err());
        assert_eq!(state.pty_manager.read().instance_id(AGENT_ID), Some(current));
        assert!(state.pty_manager.read().is_alive(AGENT_ID), "stale stop cannot kill replacement");
        assert!(matches!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().status, AgentStatus::Running),
            "stale stop cannot mutate replacement roster");
    }

    #[tokio::test]
    async fn g46_delete_emits_stopped_instead_of_completed() {
        use crate::domain::event::EventType;
        let (_temp, app, state) = setup_test_app();
        state.session_controller.write().set_event_bus(state.event_bus.clone());
        let mut events = state.event_bus.subscribe();
        let response = app.oneshot(Request::builder().method("DELETE")
            .uri("/api/sessions/inject-test/agents/inject-test-worker-1")
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let event = tokio::time::timeout(Duration::from_secs(3), events.recv()).await.unwrap().unwrap();
        assert_eq!(event.event_type, EventType::AgentStopped, "manual DELETE must not emit AgentCompleted");
    }

    #[tokio::test]
    async fn g46_stop_preserves_previously_earned_controller_completion() {
        let (_temp, app, state) = setup_test_app();
        state.session_controller.read().update_heartbeat_with_source(SESSION_ID, AGENT_ID, "completed", None, true).unwrap();
        let finished = || state.session_controller.read().get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap().work_state;
        assert_eq!(finished(), Some(crate::session::work_state::WorkState::Finished));
        let response = app.oneshot(Request::builder().method("DELETE")
            .uri("/api/sessions/inject-test/agents/inject-test-worker-1")
            .body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(finished(), Some(crate::session::work_state::WorkState::Finished),
            "stopping cannot revoke earned controller completion");
    }

    async fn post_inject(app: Router, path: &str, body: Value) -> (StatusCode, Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (status, json)
    }

    fn support_codex(state: &AppState) {
        let mut session = state.session_controller.read().get_session(SESSION_ID).unwrap();
        session.agents.iter_mut().find(|agent| agent.id == AGENT_ID).unwrap().config.cli = "codex".into();
        state.session_controller.read().insert_test_session(session);
    }

    fn writes(state: &AppState) -> Vec<Vec<u8>> {
        state.pty_manager.read().write_records_for_test(AGENT_ID).unwrap()
    }

    async fn written_nonce(state: &AppState) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for write in writes(state) {
                    let text = String::from_utf8_lossy(&write);
                    if let Some(start) = text.find("[hive-msg:") {
                        let rest = &text[start..];
                        if let Some(end) = rest.find(']') { return rest[..=end].to_owned(); }
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("submitted dynamic nonce")
    }

    fn transcript_path(state: &AppState) -> std::path::PathBuf {
        let dir = state.storage.base_dir().join("transcript-test-home/.codex/sessions")
            .join(chrono::Local::now().format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("rollout-http-fixture.jsonl")
    }

    fn write_transcript(state: &AppState, nonce: &str, started: bool) {
        let timestamp = Utc::now().to_rfc3339();
        let mut text = format!("{}\n", json!({"timestamp": timestamp, "type":"response_item", "payload":{
            "role":"user", "content":[{"type":"input_text","text":format!("Fixture request\n{nonce}")}]}}));
        if started {
            text.push_str(&format!("{}\n", json!({"timestamp":timestamp,"type":"event_msg","payload":{
                "type":"task_started","turn_attribution":{"turn_id":"http-fixture-turn"}}})));
        }
        std::fs::write(transcript_path(state), text).unwrap();
    }

    fn stage_after_write(state: Arc<AppState>) -> tokio::task::JoinHandle<String> {
        tokio::spawn(async move {
            let nonce = written_nonce(&state).await;
            // Explicit composer prompt is required: raw stdin echo is insufficient.
            tokio::time::sleep(Duration::from_millis(100)).await;
            state.pty_manager.read().record_output_for_test(AGENT_ID, format!("\n> {nonce}").as_bytes());
            nonce
        })
    }

    fn start_staged_agy_inject(state: &Arc<AppState>, app: Router) -> tokio::task::JoinHandle<(StatusCode, Value)> {
        let mut session = state.session_controller.read().get_session(SESSION_ID).unwrap();
        session.agents.iter_mut().find(|agent| agent.id == AGENT_ID).unwrap().config.cli = "antigravity".into();
        state.session_controller.read().insert_test_session(session);
        let history = state.storage.base_dir().join("transcript-test-home/.gemini/antigravity-cli");
        std::fs::create_dir_all(&history).unwrap();
        std::fs::write(history.join("history.jsonl"), []).unwrap();
        let pty = state.pty_manager.read();
        pty.resize(AGENT_ID, 120, 40).unwrap();
        pty.record_output_for_test(AGENT_ID, include_bytes!("../../delivery/fixtures/agy-pty-composer-empty.bin"));
        drop(pty);
        install_single_read_window(state);
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let fixture_state = Arc::clone(&state);
            let stage = tokio::spawn(async move {
                let nonce = written_nonce(&fixture_state).await;
                let screen = format!("\x1b[2J\x1b[H> {nonce}\r\n────\r\n? for shortcuts\r\n");
                assert!(AntigravityAdapter::composer_has_staged_text(screen.as_bytes(), (120, 40), &nonce));
                fixture_state.pty_manager.read().record_output_for_test(AGENT_ID, screen.as_bytes());
            });
            let response = post_inject(app, "/api/sessions/inject-test/inject",
                json!({"target_agent_id":AGENT_ID,"message":"stalled Agy composer"})).await;
            stage.await.unwrap();
            response
        })
    }

    fn enter_writes(state: &AppState) -> usize {
        writes(state).iter().filter(|bytes| bytes.as_slice() == SUBMIT_KEYSTROKE).count()
    }

    #[tokio::test]
    async fn agy_retry_timeout_cancels_enter_waiting_for_the_writer() {
        let (_temp, app, state) = setup_test_app();
        let session = state.pty_manager.read().session_for_writer_test(AGENT_ID);
        let (release, held) = std::sync::mpsc::channel();
        let (locked, locked_rx) = tokio::sync::oneshot::channel();
        let (holder, holder_rx) = tokio::sync::oneshot::channel();
        install_before_submit_retry_hook(&state, async move {
            let worker = tokio::task::spawn_blocking(move || session.with_writer_for_test(|| {
                locked.send(()).unwrap();
                held.recv_timeout(Duration::from_secs(5)).expect("test releases the writer");
            }));
            locked_rx.await.unwrap();
            holder.send(worker).unwrap();
        });

        let (status, response) = tokio::time::timeout(Duration::from_secs(5), start_staged_agy_inject(&state, app))
            .await.expect("unclaimed retry returns while the writer is held").unwrap();
        let writer = tokio::time::timeout(Duration::from_secs(1), holder_rx)
            .await.expect("retry reached the writer barrier").unwrap();
        let manager = Arc::clone(&state.pty_manager);
        let input = tokio::task::spawn_blocking(move || manager.read().write(AGENT_ID, b"intervening input").unwrap());
        release.send(()).unwrap();
        writer.await.unwrap();
        input.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending");
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(enter_writes(&state), 1, "a timed-out retry must never reach the PTY");
    }

    #[tokio::test]
    async fn agy_retry_timeout_waits_for_claimed_enter_and_reports_its_byte() {
        let (_temp, app, state) = setup_test_app();
        let session = state.pty_manager.read().session_for_writer_test(AGENT_ID);
        let retry = Arc::clone(&session);
        let (armed, armed_rx) = tokio::sync::oneshot::channel();
        install_before_submit_retry_hook(&state, async move {
            retry.pause_submit_after_payload_for_test();
            armed.send(()).unwrap();
        });
        let mut injection = start_staged_agy_inject(&state, app);
        tokio::time::timeout(Duration::from_secs(5), armed_rx)
            .await.expect("retry armed the claimed-writer barrier").unwrap();
        let claimed = Arc::clone(&session);
        assert!(tokio::task::spawn_blocking(move || claimed.wait_for_submit_payload_for_test()).await.unwrap());
        let response = tokio::time::timeout(TRANSCRIPT_POLL + Duration::from_millis(100), &mut injection).await;
        session.resume_submit_for_test();
        assert!(response.is_err(), "the response must wait for the claimed writer");
        let (status, response) = injection.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 2);
        assert_eq!(response["submit_bytes_written"], 2);
        assert_eq!(response["submit_retry_keystroke"], "enter");
        assert_eq!(enter_writes(&state), 2);
    }

    #[tokio::test]
    async fn agy_staged_retry_fast_path_writes_one_enter() {
        let (_temp, app, state) = setup_test_app();
        let (status, response) = start_staged_agy_inject(&state, app).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 2);
        assert_eq!(response["submit_bytes_written"], 2);
        assert_eq!(enter_writes(&state), 2);
    }

    #[tokio::test]
    async fn agy_staged_retry_skips_an_intervening_input_revision() {
        let (_temp, app, state) = setup_test_app();
        let manager = Arc::clone(&state.pty_manager);
        install_before_submit_retry_hook(&state, async move {
            manager.read().write(AGENT_ID, b"intervening input").unwrap();
        });
        let (status, response) = start_staged_agy_inject(&state, app).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(enter_writes(&state), 1);
    }

    #[tokio::test]
    async fn operator_inject_omitted_submit_defaults_to_true() {
        let (_temp, app, state) = setup_test_app();
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"hello\r\n"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempted"], true);
        assert_eq!(response["submit_keystroke_issued"], true);
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(response["submit_bytes_written"], 1);
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
        assert_eq!(response["submit_confirmation_source"], "none");
        assert_eq!(response["submit_retry_failed"], false);
        assert_eq!(response["submit_retry_keystroke"], Value::Null, "Claude path unchanged");
        assert_eq!(response["receiver_turn_running"], Value::Null);
        let records = writes(&state);
        assert_eq!(records[0], b"\x1b[200~");
        assert_eq!(records[2], b"\x1b[201~");
        assert_eq!(records[3], b"\r");
        let payload = String::from_utf8(records[1].clone()).unwrap();
        assert!(payload.starts_with("hello\n[hive-msg:"));
        assert_eq!(response["payload_bytes_written"], payload.len());
        assert!(response["write_started_at"].is_string());
        assert!(response["submitted_at"].is_string());
    }

    #[tokio::test]
    async fn operator_inject_submit_false_writes_payload_without_enter_or_nonce() {
        let (_temp, app, state) = setup_test_app();
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"draft\r\n","submit":false})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["payload_bytes_written"], 5);
        assert_eq!(response["submit_attempts"], 0);
        assert_eq!(response["submit_keystroke_issued"], false);
        assert_eq!(response["submit_bytes_written"], 0);
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
        assert_eq!(writes(&state), vec![b"draft".to_vec()]);
    }

    #[tokio::test]
    async fn operator_inject_large_multiline_payload_brackets_once_and_reports_sanitized_bytes() {
        let (_temp, app, state) = setup_test_app();
        let payload = format!("{}\nline two\u{1b}[201~safe\r\n", "p".repeat(1287));
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":payload})).await;
        assert_eq!(status, StatusCode::OK);
        let records = writes(&state);
        assert_eq!(records.len(), 4);
        assert_eq!(records[0], b"\x1b[200~");
        assert_eq!(records[2], b"\x1b[201~");
        assert_eq!(records[3], b"\r");
        let actual = String::from_utf8(records[1].clone()).unwrap();
        assert!(actual.starts_with(&format!("{}\nline twosafe\n[hive-msg:", "p".repeat(1287))));
        assert_eq!(response["payload_bytes_written"], actual.len());
    }

    #[tokio::test]
    async fn operator_inject_unassociated_empty_message_is_bare_enter_and_unknown() {
        let (_temp, app, state) = setup_test_app();
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":""})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(response["payload_bytes_written"], 0);
        assert_eq!(response["submit_bytes_written"], 1);
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
        assert_eq!(writes(&state), vec![b"\r".to_vec()]);
    }

    #[tokio::test]
    async fn pending_message_empty_flush_reuses_prior_nonce_without_writing_new_marker() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let (_, pending) = post_inject(app.clone(), "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"pending fixture"})).await;
        assert_eq!(pending["submit_confirmation_basis"], "transcript-pending");
        let nonce = written_nonce(&state).await;
        // This user timestamp predates the flush. Confirmation must reuse the
        // original message's evidence window, rather than the flush timestamp.
        write_transcript(&state, &nonce, false);
        let before = writes(&state);
        let fixture_state = state.clone();
        let before_len = before.len();
        let turn = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(3), async {
                while writes(&fixture_state).len() == before_len {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("bare flush write");
            let line = format!("{}\n", json!({"timestamp":Utc::now().to_rfc3339(),"type":"event_msg","payload":{
                "type":"task_started","turn_attribution":{"turn_id":"http-fixture-turn"}}}));
            let mut file = std::fs::OpenOptions::new().append(true).open(transcript_path(&fixture_state)).unwrap();
            std::io::Write::write_all(&mut file, line.as_bytes()).unwrap();
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":""})).await;
        turn.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["payload_bytes_written"], 0);
        assert_eq!(response["submit_bytes_written"], 1);
        assert_eq!(response["submit_confirmed"], true);
        assert_eq!(response["turn_id"], "http-fixture-turn");
        let after = writes(&state);
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(&after[before.len()..], &[b"\r".to_vec()]);
    }

    #[tokio::test]
    async fn operator_inject_blocking_path_preserves_pty_error_status() {
        let (_temp, app, _state) = setup_test_app();
        let (status, _) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":"missing-agent","message":"hello"})).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn all_inject_routes_return_transcript_receipt_contract() {
        let (_temp, app, _state) = setup_test_app();
        for (path, body) in [
            ("/api/sessions/inject-test/inject", json!({"target_agent_id":AGENT_ID,"message":"operator"})),
            ("/api/sessions/inject-test/inject/queen", json!({"queen_id":QUEEN_ID,"target_worker_id":AGENT_ID,"message":"queen"})),
            ("/api/sessions/inject-test/inject/evaluator", json!({"evaluator_id":"inject-test-evaluator","target_agent_id":QUEEN_ID,"message":"evaluator"})),
        ] {
            let (status, response) = post_inject(app.clone(), path, body).await;
            assert_eq!(status, StatusCode::OK, "{path}: {response}");
            assert_eq!(response["submit_attempts"], 1);
            assert_eq!(response["submit_bytes_written"], 1);
            assert_eq!(response["submit_confirmed"], Value::Null);
            assert_eq!(response["submit_confirmation_source"], "none");
            assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
            assert!(response["submit_screen_activity_basis"].is_string());
        }
    }

    include!("inject_round_two_tests.rs");

    #[tokio::test]
    async fn codex_nonce_user_then_turn_confirms_real_fixture() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let fixture_state = state.clone();
        let fixture = tokio::spawn(async move {
            let nonce = written_nonce(&fixture_state).await;
            write_transcript(&fixture_state, &nonce, true);
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"fixture request"})).await;
        fixture.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmed"], true);
        assert_eq!(response["submit_confirmation_basis"], "transcript-confirmed");
        assert_eq!(response["submit_confirmation_source"], "transcript");
        assert_eq!(response["turn_id"], "http-fixture-turn");
        assert_eq!(response["submit_attempts"], 1);
    }

    #[tokio::test]
    async fn g_false_positive_one_hz_ticker_with_swallowed_enter_never_confirms() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let ticker_state = state.clone();
        let ticker = tokio::spawn(async move {
            written_nonce(&ticker_state).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            for tick in 0..3 {
                ticker_state.pty_manager.read().record_output_for_test(AGENT_ID, format!("\nticker-{tick}").as_bytes());
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"swallowed Enter"})).await;
        ticker.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["receiver_busy_before_write"], false);
        assert_eq!(response["submit_screen_activity"], true, "ticker must exercise old false-positive path: {response}");
        assert_ne!(response["submit_confirmed"], true);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending");
        assert_eq!(response["submit_attempts"], 2, "a silent Codex transcript earns one queue-key retry");
        assert_eq!(response["submit_retry_keystroke"], "tab");
        assert_eq!(response["receiver_turn_running"], Value::Null, "no title in the tail");
    }

    #[tokio::test]
    async fn supported_missing_transcript_and_visible_staging_retries_once() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        install_single_read_window(&state);
        let staged = stage_after_write(state.clone());
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"retry fixture"})).await;
        staged.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending");
        assert_eq!(response["submit_attempts"], 2);
        assert_eq!(response["submit_bytes_written"], 2);
        assert_eq!(writes(&state).iter().filter(|w| w.as_slice() == b"\r").count(), 1);
        assert_eq!(writes(&state).iter().filter(|w| w.as_slice() == b"\t").count(), 1);
    }

    #[tokio::test]
    async fn recorded_user_without_turn_suppresses_retry_despite_staged_text() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let fixture_state = state.clone();
        let fixture = tokio::spawn(async move {
            let nonce = stage_after_write(fixture_state.clone()).await.unwrap();
            write_transcript(&fixture_state, &nonce, false);
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"queued fixture"})).await;
        fixture.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending");
        assert_eq!(response["submit_attempts"], 1);
    }

    #[tokio::test]
    async fn concurrent_injects_to_same_agent_do_not_cross_submit_staged_text() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let staged_screen = stage_after_write(state.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        install_before_submit_retry_hook(&state, async move {
            let _ = tx.send(());
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        let submit_app = app.clone();
        let submitting = tokio::spawn(async move {
            post_inject(submit_app, "/api/sessions/inject-test/inject", json!({"target_agent_id":AGENT_ID,"message":"first"})).await
        });
        tokio::time::timeout(TRANSCRIPT_SYNC_WAIT + Duration::from_secs(3), rx).await.unwrap().unwrap();
        let staging = tokio::spawn(async move {
            post_inject(app, "/api/sessions/inject-test/inject", json!({"target_agent_id":AGENT_ID,"message":"draft","submit":false})).await
        });
        let ((status, response), (stage_status, stage_response)) = (submitting.await.unwrap(), staging.await.unwrap());
        staged_screen.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stage_status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 2);
        assert_eq!(stage_response["submit_attempts"], 0);
        let records = writes(&state);
        assert_eq!(&records[records.len()-2..], &[b"\t".to_vec(), b"draft".to_vec()]);
    }

    #[tokio::test]
    async fn failed_submit_retry_returns_success_and_records_initial_submission() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let staged = stage_after_write(state.clone());
        let pty = state.pty_manager.clone();
        install_before_submit_retry_hook(&state, async move { pty.read().kill(AGENT_ID).unwrap(); });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"go"})).await;
        staged.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["status"], "success");
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(response["submit_retry_failed"], true);
        assert!(response["submit_retry_failure"].as_str().unwrap().contains("Submit retry failed"));
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert!(matches!(state.session_controller.read().get_session(SESSION_ID).unwrap().agents
            .iter().find(|agent| agent.id == AGENT_ID).unwrap().status,
            AgentStatus::WaitingForInput(_)));
    }

    #[tokio::test]
    async fn pending_background_watch_updates_status_after_late_turn() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        install_single_read_window(&state);
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"late fixture"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending");
        assert_eq!(response["submit_attempts"], 2, "a silent Codex transcript earns one queue-key retry");
        let nonce = written_nonce(&state).await;
        write_transcript(&state, &nonce, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
                    .iter().find(|agent| agent.id == AGENT_ID).unwrap().status.clone();
                if matches!(status, AgentStatus::Running) { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("background transcript confirmation updates agent status");
    }

    fn short_watch_fixture(state: &Arc<AppState>, user_recorded: bool) -> (InjectionReceipt, SharedConfirmation) {
        support_codex(state);
        let receipt = state.injection_manager.read().write_to_agent(AGENT_ID, "watch fixture", true).unwrap();
        record_injection_submission(state, SESSION_ID, AGENT_ID, &receipt);
        let nonce = receipt.nonce.as_deref().unwrap();
        state.pty_manager.read().record_output_for_test(AGENT_ID, format!("\n> {nonce}").as_bytes());
        if user_recorded { write_transcript(state, nonce, false); }
        let reader = Arc::new(parking_lot::Mutex::new(confirmation_reader(state, SESSION_ID, AGENT_ID, None)));
        (receipt, reader)
    }

    async fn wait_status_reason(state: &AppState, expected: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
                    .iter().find(|agent| agent.id == AGENT_ID).unwrap().status.clone();
                if matches!(status, AgentStatus::WaitingForInput(ref reason) if reason == expected) { break; }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("bounded watch status transition");
    }

    #[test]
    fn g31_admitted_pending_protocol_input_rearms_completed_work_without_a_marker() {
        let (_temp, _app, state) = setup_test_app();
        let mut receipt = state.injection_manager.read().write_to_agent(AGENT_ID, "fixture input", true).unwrap();
        receipt.protocol_delivery = Some(Delivery::protocol_pending());
        receipt.protocol_submission_requested = true;
        receipt.submit_keystroke_issued = false;
        state.session_controller.read().update_heartbeat(SESSION_ID, AGENT_ID, "completed", None).unwrap();
        // The protocol admission precedes this test heartbeat, so make the old proof
        // explicit without sleeps or changing the runtime's admission timestamp.
        state.session_controller.read().set_heartbeat_last_activity_for_test(
            SESSION_ID, AGENT_ID, receipt.submitted_at - ChronoDuration::seconds(1));
        record_injection_submission(&state, SESSION_ID, AGENT_ID, &receipt);
        let controller = state.session_controller.read();
        assert_eq!(controller.latest_input_at(SESSION_ID, AGENT_ID), Some(receipt.submitted_at));
        let agent = controller.get_session(SESSION_ID).unwrap().agents.into_iter()
            .find(|agent| agent.id == AGENT_ID).unwrap();
        assert!(!matches!(agent.status, AgentStatus::WaitingForInput(_)), "queued protocol keeps its existing status");
        assert_eq!(agent.work_state, Some(crate::session::work_state::WorkState::Working));
    }

    #[tokio::test]
    async fn short_watch_absent_message_and_visible_staging_reports_failure() {
        let (_temp, _app, state) = setup_test_app();
        let (receipt, reader) = short_watch_fixture(&state, false);
        watch_pending_delivery(&state, SESSION_ID, AGENT_ID, &receipt, reader, Duration::from_millis(300), false);
        wait_status_reason(&state, &format!("injected_delivery_failed:transcript-timeout:{}", receipt.submitted_at.to_rfc3339())).await;
        state.session_controller.read().update_heartbeat(SESSION_ID, AGENT_ID, "working", None).unwrap();
        state.session_controller.read().get_stalled_agent_reports(SESSION_ID, Duration::from_secs(30));
        let status = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
            .into_iter().find(|agent| agent.id == AGENT_ID).unwrap().status;
        assert!(matches!(status, AgentStatus::Running), "newer heartbeat clears transcript timeout failure");
    }

    #[tokio::test]
    async fn short_watch_recorded_user_without_turn_reports_unknown_even_when_staged() {
        let (_temp, _app, state) = setup_test_app();
        let (receipt, reader) = short_watch_fixture(&state, true);
        watch_pending_delivery(&state, SESSION_ID, AGENT_ID, &receipt, reader.clone(), Duration::from_millis(300), false);
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&reader) != 1 { tokio::time::sleep(Duration::from_millis(20)).await; }
        }).await.expect("unknown watch completed without replacing recovery marker");
        wait_status_reason(&state, &format!("awaiting_injected_turn:{}", receipt.submitted_at.to_rfc3339())).await;
    }

    #[tokio::test]
    async fn deleting_pty_cancels_pending_watch_and_releases_reader() {
        let (_temp, _app, state) = setup_test_app();
        let (receipt, reader) = short_watch_fixture(&state, false);
        watch_pending_delivery(&state, SESSION_ID, AGENT_ID, &receipt, reader.clone(), Duration::from_millis(300), false);
        state.pty_manager.read().kill(AGENT_ID).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while Arc::strong_count(&reader) != 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("deleted agent must release its watch reader");
        let status = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
            .iter().find(|agent| agent.id == AGENT_ID).unwrap().status.clone();
        assert!(matches!(status, AgentStatus::WaitingForInput(reason) if reason.starts_with("awaiting_injected_turn:")));
    }

    #[test]
    fn submit_confirmation_classifier_distinguishes_all_three_verdicts() {
        use std::time::Duration;

        assert_eq!(
            classify_screen_activity(&[], &[]),
            (Some(false), "no-post-submit-activity")
        );
        assert_eq!(
            classify_screen_activity(&[Duration::from_millis(40)], &[]),
            (None, "ambiguous-post-submit-activity"),
            "a single repaint also matches a swallowed Enter"
        );
        assert_eq!(
            classify_screen_activity(
                &[Duration::from_millis(40), Duration::from_millis(120)],
                &[]
            ),
            (None, "ambiguous-post-submit-activity"),
            "a short burst is not sustained activity"
        );
        assert_eq!(
            classify_screen_activity(
                &[
                    Duration::from_millis(40),
                    Duration::from_millis(120),
                    Duration::from_millis(290)
                ],
                &[]
            ),
            (Some(true), "sustained-post-submit-activity")
        );

        let busy_baseline = [Duration::from_millis(40), Duration::from_millis(180)];
        assert_eq!(
            classify_screen_activity(&[], &busy_baseline),
            (Some(false), "no-post-submit-activity"),
            "a busy baseline does not change a confident negative"
        );
        assert_eq!(
            classify_screen_activity(&[Duration::from_millis(40)], &busy_baseline),
            (None, "ambiguous-post-submit-activity"),
            "a busy baseline does not change an ambiguous verdict"
        );
        assert_eq!(
            classify_screen_activity(
                &[
                    Duration::from_millis(40),
                    Duration::from_millis(120),
                    Duration::from_millis(290)
                ],
                &busy_baseline
            ),
            (None, "busy-receiver-indeterminate"),
            "pre-write streaming invalidates only the would-be confident positive"
        );
    }

    #[test]
    fn short_pre_write_burst_does_not_suppress_confident_positive() {
        let sustained_submit = [
            Duration::from_millis(40),
            Duration::from_millis(120),
            Duration::from_millis(290),
        ];
        let short_pre_write_burst = [Duration::from_millis(40), Duration::from_millis(120)];

        assert_eq!(
            classify_screen_activity(&sustained_submit, &short_pre_write_burst),
            (Some(true), "sustained-post-submit-activity"),
            "an 80 ms pre-write burst is shorter than half the 250 ms baseline window"
        );
    }

    #[test]
    fn stall_report_distinguishes_awaiting_inject_from_crashed_and_idle() {
        let (_temp_dir, _app, state) = setup_test_app();
        let controller = state.session_controller.read();
        controller
            .update_heartbeat(SESSION_ID, AGENT_ID, "working", None)
            .unwrap();
        controller
            .update_heartbeat(SESSION_ID, QUEEN_ID, "working", None)
            .unwrap();
        controller
            .update_heartbeat(SESSION_ID, QA_WORKER_ID, "idle", None)
            .unwrap();

        let stale_at = Utc::now() - ChronoDuration::minutes(5);
        // An aged submission must still belong to this runtime. Keep the fixture
        // before its input boundary rather than bypassing the production fence.
        state.pty_manager.read().set_instance_spawned_at_for_test(
            AGENT_ID, stale_at - ChronoDuration::seconds(1));
        for agent_id in [AGENT_ID, QUEEN_ID, QA_WORKER_ID] {
            controller.set_heartbeat_last_activity_for_test(SESSION_ID, agent_id, stale_at);
        }
        controller
            .record_injection_submission(
                SESSION_ID,
                AGENT_ID,
                stale_at + ChronoDuration::seconds(1),
                true,
            )
            .unwrap();
        state.pty_manager.read().kill(QUEEN_ID).unwrap();

        let reports =
            controller.get_stalled_agent_reports(SESSION_ID, std::time::Duration::from_secs(30));
        let status_for = |agent_id: &str| {
            reports
                .iter()
                .find(|(id, _, _)| id == agent_id)
                .map(|(_, _, status)| status)
                .unwrap()
        };

        assert_eq!(
            status_for(AGENT_ID),
            &AgentStatus::WaitingForInput("awaiting_injected_turn".to_string())
        );
        assert_eq!(
            status_for(QUEEN_ID),
            &AgentStatus::Error("process_not_alive".to_string())
        );
        assert_eq!(status_for(QA_WORKER_ID), &AgentStatus::Idle);
    }
    #[tokio::test]
    async fn cursor_inject_unknown_status_recovers_after_newer_heartbeat() {
        let (_temp, app, state) = setup_test_app();
        let mut session = state.session_controller.read().get_session(SESSION_ID).unwrap();
        session.agents.iter_mut().find(|agent| agent.id == AGENT_ID).unwrap().config.cli = "cursor".into();
        state.session_controller.read().insert_test_session(session);
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"unsupported runtime fixture"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
        let before = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
            .into_iter().find(|agent| agent.id == AGENT_ID).unwrap().status;
        assert!(matches!(before, AgentStatus::WaitingForInput(reason) if reason.starts_with("awaiting_injected_turn:")));
        state.session_controller.read().update_heartbeat(SESSION_ID, AGENT_ID, "working", None).unwrap();
        state.session_controller.read().get_stalled_agent_reports(SESSION_ID, Duration::from_secs(30));
        let after = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
            .into_iter().find(|agent| agent.id == AGENT_ID).unwrap().status;
        assert!(matches!(after, AgentStatus::Running));
    }

    #[tokio::test]
    async fn long_lived_dynamic_worker_uses_its_spawn_bucket_not_injection_or_session_date() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let spawned_at = Utc::now() - ChronoDuration::days(3);
        let mut session = state.session_controller.read().get_session(SESSION_ID).unwrap();
        session.created_at = Utc::now() - ChronoDuration::days(5);
        session.agents.iter_mut().find(|agent| agent.id == AGENT_ID).unwrap()
            .transcript_spawned_at = Some(spawned_at);
        state.session_controller.read().insert_test_session(session);
        let fixture_state = state.clone();
        let fixture = tokio::spawn(async move {
            let nonce = written_nonce(&fixture_state).await;
            let dir = fixture_state.storage.base_dir().join("transcript-test-home/.codex/sessions")
                .join(spawned_at.with_timezone(&chrono::Local).format("%Y/%m/%d").to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let timestamp = Utc::now().to_rfc3339();
            let user = json!({"timestamp":timestamp,"type":"response_item","payload":{
                "role":"user","content":[{"type":"input_text","text":format!("Fixture request\n{nonce}")}]}});
            let turn = json!({"timestamp":timestamp,"type":"event_msg","payload":{
                "type":"task_started","turn_attribution":{"turn_id":"long-lived-http-turn"}}});
            std::fs::write(dir.join("rollout-long-lived-fixture.jsonl"), format!("{user}\n{turn}\n")).unwrap();
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"old dynamic worker fixture"})).await;
        fixture.await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmed"], true);
        assert_eq!(response["turn_id"], "long-lived-http-turn");
    }

    /// Codex 0.165 receiver driven by the sender's recorded PTY writes. Rules follow codex-rs
    /// `bottom_pane/chat_composer.rs` and `chatwidget/input_flow.rs` at rust-v0.165.0:
    /// - Enter submits, as a steer when a turn runs, unless the paste-burst check (evaluated
    ///   when Codex dequeues the key) still counts it as part of the paste; then it inserts a
    ///   newline. `swallow_enter` models a busy TUI that drained the paste and Enter together.
    /// - Tab queues the draft while a turn runs, submits when idle, ignores an empty composer.
    /// - Rollouts record `task_started` before the turn's user item; a queued draft starts the
    ///   next turn when the running one ends.
    #[derive(Default)]
    struct FakeCodex {
        seen: usize,
        composer: String,
        queued: Vec<String>,
        turn: Option<String>,
        turns: usize,
        swallow_enter: bool,
    }

    impl FakeCodex {
        fn pump(&mut self, state: &AppState) {
            let records = writes(state);
            for record in records.iter().skip(self.seen) {
                match record.as_slice() {
                    b"\x1b[200~" | b"\x1b[201~" => {}
                    b"\r" if self.swallow_enter => self.composer.push('\n'),
                    b"\r" => self.submit(state, false),
                    b"\t" => self.submit(state, true),
                    payload => self.composer.push_str(&String::from_utf8_lossy(payload)),
                }
            }
            self.seen = records.len();
        }

        fn submit(&mut self, state: &AppState, queue_key: bool) {
            let text = std::mem::take(&mut self.composer).trim().to_owned();
            if text.is_empty() {
                return;
            }
            match (self.turn.is_some(), queue_key) {
                (true, true) => self.queued.push(text),
                (true, false) => append_rollout(state, &user_record(&text)),
                (false, _) => self.start_turn(state, Some(text)),
            }
        }

        fn start_turn(&mut self, state: &AppState, text: Option<String>) {
            self.turns += 1;
            let turn = format!("fake-turn-{}", self.turns);
            append_rollout(state, &json!({"timestamp":Utc::now().to_rfc3339(),"type":"event_msg",
                "payload":{"type":"task_started","turn_attribution":{"turn_id":turn.as_str()}}}));
            if let Some(text) = text {
                append_rollout(state, &user_record(&text));
            }
            self.turn = Some(turn);
            state.pty_manager.read().record_output_for_test(AGENT_ID, "\x1b]0;\u{280b} Working | fake\x07".as_bytes());
        }

        fn end_turn(&mut self, state: &AppState) {
            if let Some(turn) = self.turn.take() {
                append_rollout(state, &json!({"timestamp":Utc::now().to_rfc3339(),"type":"event_msg",
                    "payload":{"type":"task_complete","turn_id":turn}}));
            }
            state.pty_manager.read().record_output_for_test(AGENT_ID, b"\x1b]0;Working | fake\x07");
            if !self.queued.is_empty() {
                let next = self.queued.remove(0);
                self.start_turn(state, Some(next));
            }
        }
    }

    fn user_record(text: &str) -> Value {
        json!({"timestamp":Utc::now().to_rfc3339(),"type":"response_item","payload":{
            "type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
    }

    fn append_rollout(state: &AppState, record: &Value) {
        let mut file = std::fs::OpenOptions::new().create(true).append(true)
            .open(transcript_path(state)).unwrap();
        std::io::Write::write_all(&mut file, format!("{record}\n").as_bytes()).unwrap();
    }

    fn user_records_with(state: &AppState, nonce: &str) -> usize {
        std::fs::read_to_string(transcript_path(state)).unwrap_or_default().lines()
            .filter(|line| line.contains("\"role\":\"user\"") && line.contains(nonce))
            .count()
    }

    fn spawn_fake_codex(state: &Arc<AppState>, fake: FakeCodex) -> Arc<parking_lot::Mutex<FakeCodex>> {
        let fake = Arc::new(parking_lot::Mutex::new(fake));
        let (weak, shared) = (Arc::downgrade(state), fake.clone());
        tokio::spawn(async move {
            while let Some(state) = weak.upgrade() {
                shared.lock().pump(&state);
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        fake
    }

    fn keystrokes(state: &AppState, key: &[u8]) -> usize {
        writes(state).iter().filter(|write| write.as_slice() == key).count()
    }

    #[tokio::test]
    async fn busy_codex_swallowed_enter_is_queued_and_delivered_once_after_the_turn() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let fake = spawn_fake_codex(&state, FakeCodex { swallow_enter: true, ..Default::default() });
        fake.lock().start_turn(&state, None);
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"relay while busy"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 2);
        assert_eq!(response["submit_retry_keystroke"], "tab");
        assert_eq!(response["receiver_turn_running"], true);
        assert_eq!(response["submit_confirmed"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-pending-busy");
        let nonce = written_nonce(&state).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while fake.lock().queued.is_empty() { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.expect("queue key moves the stranded draft into Codex's queue");
        assert!(fake.lock().composer.is_empty());
        assert_eq!(user_records_with(&state, &nonce), 0, "nothing is delivered mid-turn");

        fake.lock().end_turn(&state);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = state.session_controller.read().get_session(SESSION_ID).unwrap().agents
                    .iter().find(|agent| agent.id == AGENT_ID).unwrap().status.clone();
                if matches!(status, AgentStatus::Running) { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.expect("background watch confirms the queued turn");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(user_records_with(&state, &nonce), 1, "delivered exactly once");
        assert_eq!((keystrokes(&state, b"\r"), keystrokes(&state, b"\t")), (1, 1));
    }

    #[tokio::test]
    async fn idle_codex_enter_submits_once_without_retry() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let _fake = spawn_fake_codex(&state, FakeCodex::default());
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"idle relay"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmed"], true, "task_started before the user item: {response}");
        assert_eq!(response["turn_id"], "fake-turn-1");
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(response["submit_retry_keystroke"], Value::Null);
        let records = writes(&state);
        assert_eq!(records.len(), 4);
        assert_eq!((records[0].as_slice(), records[2].as_slice(), records[3].as_slice()),
            (&b"\x1b[200~"[..], &b"\x1b[201~"[..], &b"\r"[..]));
        assert_eq!(user_records_with(&state, &written_nonce(&state).await), 1);
    }

    #[tokio::test]
    async fn busy_codex_accepted_enter_is_a_steer_confirmed_in_the_running_turn() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let fake = spawn_fake_codex(&state, FakeCodex::default());
        fake.lock().start_turn(&state, None);
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"steer relay"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_confirmed"], true, "{response}");
        assert_eq!(response["turn_id"], "fake-turn-1");
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(keystrokes(&state, b"\t"), 0);
    }

    #[tokio::test]
    async fn codex_turn_ending_before_the_retry_submits_exactly_once() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let fake = spawn_fake_codex(&state, FakeCodex { swallow_enter: true, ..Default::default() });
        fake.lock().start_turn(&state, None);
        let (hook_state, hook_fake) = (state.clone(), fake.clone());
        install_before_submit_retry_hook(&state, async move {
            hook_fake.lock().end_turn(&hook_state);
        });
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"relay racing turn end"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["receiver_turn_running"], false);
        assert_eq!(response["submit_retry_keystroke"], "tab");
        assert_eq!(response["submit_confirmed"], true, "idle Tab submits at once: {response}");
        assert_eq!(response["turn_id"], "fake-turn-2");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let nonce = written_nonce(&state).await;
        assert_eq!(user_records_with(&state, &nonce), 1, "no duplicate submission");
        assert!(fake.lock().queued.is_empty() && fake.lock().composer.is_empty());
        assert_eq!((keystrokes(&state, b"\r"), keystrokes(&state, b"\t")), (1, 1));
    }

    #[tokio::test]
    async fn codex_empty_flush_writes_exactly_one_bare_enter() {
        let (_temp, app, state) = setup_test_app();
        support_codex(&state);
        let (status, response) = post_inject(app, "/api/sessions/inject-test/inject",
            json!({"target_agent_id":AGENT_ID,"message":"","submit":true})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response["submit_attempts"], 1);
        assert_eq!(response["submit_retry_keystroke"], Value::Null);
        assert_eq!(response["submit_confirmation_basis"], "transcript-unavailable");
        assert_eq!(writes(&state), vec![b"\r".to_vec()]);
    }

}

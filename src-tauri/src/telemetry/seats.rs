use super::store::TelemetryStore;
use super::{SeatMetric, SeatSample};
use crate::http::state::AppState;
use crate::pty::PtyManager;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const REPO_REFRESH: Duration = Duration::from_secs(60);

static LATEST: LazyLock<RwLock<HashMap<Uuid, SeatSample>>> = LazyLock::new(Default::default);

/// A weak, read-only observer for a single published seat generation.
#[derive(Clone)]
pub(crate) struct SeatTree(Arc<dyn Fn() -> Option<u64> + Send + Sync>);

impl SeatTree {
    pub(crate) fn new(query: impl Fn() -> Option<u64> + Send + Sync + 'static) -> Self {
        Self(Arc::new(query))
    }

    pub(crate) fn working_set_bytes(&self) -> Option<u64> {
        (self.0)()
    }
}

pub(crate) struct SeatSnapshot {
    pub agent_id: String,
    pub instance_id: Uuid,
    pub spawned_at: DateTime<Utc>,
    pub tree: Option<SeatTree>,
}

pub(crate) struct SessionWorkingSet {
    pub working_set_bytes: u64,
    pub sampled_at: DateTime<Utc>,
}

struct Scope {
    session_id: String,
    repo_key: Option<String>,
}

#[derive(Default)]
struct RepoCache {
    paths: HashMap<PathBuf, (Instant, Option<String>)>,
}

impl RepoCache {
    fn lookup(&mut self, path: &Path) -> Option<String> {
        let now = Instant::now();
        if let Some((checked, key)) = self.paths.get(path) {
            if now.duration_since(*checked) < REPO_REFRESH {
                return key.clone();
            }
        }
        let key = crate::repo_identity::repo_key(path)
            .ok()
            .map(|key| key.as_str().to_owned());
        self.paths.insert(path.to_owned(), (now, key.clone()));
        key
    }
}

/// Read recent measurements for precisely the live generations supplied by the caller.
pub(crate) fn session_working_set(
    session_id: &str,
    live_instance_ids: &[Uuid],
) -> Option<SessionWorkingSet> {
    let samples = LATEST.try_read()?;
    sum_session(&samples, session_id, live_instance_ids, Utc::now())
}

fn sum_session(
    samples: &HashMap<Uuid, SeatSample>,
    session_id: &str,
    instance_ids: &[Uuid],
    now: DateTime<Utc>,
) -> Option<SessionWorkingSet> {
    if instance_ids.is_empty() {
        return None;
    }
    let max_age = chrono::Duration::from_std(SAMPLE_INTERVAL * 2).ok()?;
    let mut oldest = now;
    let mut total = 0_u64;
    let mut seen = HashSet::new();
    for id in instance_ids.iter().filter(|id| seen.insert(**id)) {
        let sample = samples.get(id)?;
        let age = now.signed_duration_since(sample.sampled_at);
        if sample.session_id.as_deref() != Some(session_id)
            || age < chrono::Duration::zero()
            || age > max_age
        {
            return None;
        }
        total = total.checked_add(sample.working_set_bytes?)?;
        oldest = oldest.min(sample.sampled_at);
    }
    Some(SessionWorkingSet { working_set_bytes: total, sampled_at: oldest })
}

pub(crate) async fn watch_seats(state: Arc<AppState>) {
    let store = TelemetryStore::roaming()
        .map(Arc::new)
        .inspect_err(|error| tracing::warn!(%error, "seat telemetry store unavailable"))
        .ok();
    let mut cache = RepoCache::default();
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let state = Arc::clone(&state);
        let store = store.clone();
        cache = match tokio::task::spawn_blocking(move || {
            collect(&state, store.as_deref(), &mut cache);
            cache
        }).await {
            Ok(cache) => cache,
            Err(error) => {
                tracing::warn!(%error, "seat telemetry tick failed");
                RepoCache::default()
            }
        };
    }
}

fn capture(manager: &RwLock<PtyManager>) -> Option<Vec<SeatSnapshot>> {
    let seats = manager.try_read()?.telemetry_seats();
    // An empty roster can also mean that the inner snapshot was contended.
    (!seats.is_empty()).then_some(seats)
}

fn collect(state: &AppState, store: Option<&TelemetryStore>, cache: &mut RepoCache) {
    let Some(seats) = capture(&state.pty_manager) else {
        return;
    };
    let Some(sessions) = state.session_controller.try_read().map(|controller| controller.list_sessions()) else {
        return;
    };
    let mut scopes = HashMap::new();
    let agent_ids: HashSet<_> = seats.iter().map(|seat| seat.agent_id.as_str()).collect();
    let mut active_paths = HashSet::new();
    for session in sessions {
        let mut matching = session.agents.into_iter().filter(|agent| agent_ids.contains(agent.id.as_str())).peekable();
        if matching.peek().is_none() {
            continue;
        }
        let repo_key = cache.lookup(&session.project_path);
        active_paths.insert(session.project_path);
        for agent in matching {
            scopes.entry(agent.id).and_modify(|scope| *scope = None).or_insert_with(|| Some(Scope {
                session_id: session.id.clone(),
                repo_key: repo_key.clone(),
            }));
        }
    }
    cache.paths.retain(|path, _| active_paths.contains(path));

    let mut rows: Vec<_> = seats.into_iter().map(|seat| measure(seat, &scopes)).collect();
    // Read the roster again after OS queries. A same-ID replacement has a different UUID.
    let Some(current) = capture(&state.pty_manager) else {
        return;
    };
    retain_current(&mut rows, current);
    *LATEST.write() = rows.iter().cloned().map(|row| (row.instance_id, row)).collect();
    if let Some(store) = store {
        if let Err(error) = rows.iter().try_for_each(|row| store.write_seat(row)) {
            tracing::warn!(%error, "could not append seat telemetry");
        }
    }
}

fn measure(seat: SeatSnapshot, scopes: &HashMap<String, Option<Scope>>) -> SeatSample {
    let sampled_at = Utc::now();
    let scope = scopes.get(&seat.agent_id).and_then(Option::as_ref);
    let working_set_bytes = seat.tree.as_ref().and_then(SeatTree::working_set_bytes);
    SeatSample {
        sampled_at,
        repo_key: scope.and_then(|value| value.repo_key.clone()),
        session_id: scope.map(|value| value.session_id.clone()),
        agent_id: seat.agent_id,
        instance_id: seat.instance_id,
        spawned_at: seat.spawned_at,
        working_set_bytes,
        metric: SeatMetric::JobWorkingSet,
    }
}

fn retain_current(rows: &mut Vec<SeatSample>, current: Vec<SeatSnapshot>) {
    let current: HashMap<_, _> = current.into_iter().map(|seat| (seat.agent_id, seat.instance_id)).collect();
    rows.retain(|row| current.get(&row.agent_id) == Some(&row.instance_id));
}

#[cfg(test)]
mod tests;

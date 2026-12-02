use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::http::state::AppState;
use crate::telemetry::session_working_set;

use super::HiveView;

pub const IDLE_THRESHOLD: Duration = Duration::minutes(30);

pub struct WorkingSetSample {
    pub bytes: u64,
    pub sampled_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ReaperCandidate {
    pub session_id: String,
    pub last_activity_at: DateTime<Utc>,
    pub idle_seconds: i64,
    pub working_set_bytes: Option<u64>,
    pub working_set_sampled_at: Option<DateTime<Utc>>,
}

pub(crate) fn live_candidates(state: &AppState, hives: &[HiveView]) -> Vec<ReaperCandidate> {
    let instances: HashMap<_, _> = state
        .pty_manager
        .try_read()
        .map(|manager| manager.telemetry_seats())
        .unwrap_or_default()
        .into_iter()
        .map(|seat| (seat.agent_id, seat.instance_id))
        .collect();

    candidates(hives, Utc::now(), IDLE_THRESHOLD, |hive| {
        let live_ids: Vec<_> = hive
            .agents
            .iter()
            .filter_map(|agent| instances.get(&agent.id).copied())
            .collect();
        let sample = session_working_set(&hive.session_id, &live_ids)?;
        Some(WorkingSetSample {
            bytes: sample.working_set_bytes,
            sampled_at: sample.sampled_at,
        })
    })
}

pub fn candidates(
    hives: &[HiveView],
    now: DateTime<Utc>,
    idle_threshold: Duration,
    working_set: impl Fn(&HiveView) -> Option<WorkingSetSample>,
) -> Vec<ReaperCandidate> {
    hives
        .iter()
        .filter_map(|hive| {
            let idle = now.signed_duration_since(hive.last_activity_at);
            (hive.state.eq_ignore_ascii_case("completed") && idle >= idle_threshold).then(|| {
                let sample = working_set(hive);
                ReaperCandidate {
                    session_id: hive.session_id.clone(),
                    last_activity_at: hive.last_activity_at,
                    idle_seconds: idle.num_seconds(),
                    working_set_bytes: sample.as_ref().map(|sample| sample.bytes),
                    working_set_sampled_at: sample.map(|sample| sample.sampled_at),
                }
            })
        })
        .collect()
}

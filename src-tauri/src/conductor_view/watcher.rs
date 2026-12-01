use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::Json;
use serde_json::Value;
use tokio::time::{self, MissedTickBehavior};

use crate::http::handlers::sessions::{create_session, CreateSessionRequest};
use crate::http::state::AppState;
use crate::machine::{self, SampleState};

use super::admission::{AdmissionQueue, Headroom, QueueError};

const POLL_INTERVAL: Duration = Duration::from_secs(5);

pub(super) fn headroom() -> Headroom {
    let status = machine::status();
    Headroom {
        memory_fresh: status.sample == SampleState::Fresh,
        admission_allows: status
            .available_bytes
            .is_some_and(|available| available >= status.reserve)
            && status.instance_count < status.instance_budget as usize,
        heavy_occupancy: status.gate_occupancy.map(|occupancy| occupancy.heavy),
        heavy_limit: machine::effective_profile().heavy_slots.value as usize,
    }
}

pub(super) async fn run(state: Arc<AppState>, budget: fn() -> Headroom) {
    let queue = AdmissionQueue::new(state.storage.base_dir());
    let mut clock = time::interval(POLL_INTERVAL);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let _lease = loop {
        clock.tick().await;
        let store = queue.clone();
        match tokio::task::spawn_blocking(move || {
            let lease = store.try_watch_lease()?;
            if lease.is_some() {
                store.recover_interrupted()?;
            }
            Ok::<_, QueueError>(lease)
        })
        .await
        {
            Ok(Ok(Some(lease))) => break lease,
            Ok(Ok(None)) => continue,
            Ok(Err(error)) => tracing::warn!(%error, "could not recover admission queue"),
            Err(error) => tracing::warn!(%error, "admission queue recovery task failed"),
        }
    };

    loop {
        clock.tick().await;
        let store = queue.clone();
        let headroom = tokio::task::spawn_blocking(move || {
            Ok::<_, QueueError>(if store.list()?.ready() {
                budget()
            } else {
                Headroom::default()
            })
        })
        .await;
        let headroom = match headroom {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                tracing::warn!(%error, "could not read admission queue");
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "admission budget task failed");
                continue;
            }
        };
        if let Err(error) = queue
            .tick(headroom, |payload| launch(state.clone(), payload))
            .await
        {
            tracing::warn!(%error, "admission watcher dispatch failed");
        }
    }
}

async fn launch(state: Arc<AppState>, payload: Value) -> Result<String, String> {
    let request = serde_json::from_value::<CreateSessionRequest>(payload)
        .map_err(|error| error.to_string())?;
    let (_, Json(response)) = create_session(State(state), Json(request))
        .await
        .map_err(|error| error.message)?;
    Ok(response.session_id)
}

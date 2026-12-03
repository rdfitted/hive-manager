pub mod error;
pub mod handlers;
pub mod routes;
pub mod state;
#[cfg(test)]
pub mod tests;
#[cfg(test)]
pub mod tests_agent_events;
#[cfg(test)]
mod tests_trust_prompt;
#[cfg(test)]
pub mod tests_transport;
#[cfg(test)]
mod tests_plan_continue;
#[cfg(test)]
mod tests_terminal_continuity;
#[cfg(test)]
mod tests_wg_codegraph;
#[cfg(test)]
mod tests_wg_context;
#[cfg(test)]
mod tests_wg_plan;
#[cfg(test)]
mod tests_wg_queue;
#[cfg(test)]
mod tests_wg_retro;
#[cfg(test)]
mod tests_wg_review;
#[cfg(test)]
mod tests_wg_runtime;
#[cfg(test)]
mod tests_wg_schema;
#[cfg(test)]
mod tests_wg_state;
#[cfg(test)]
mod tests_wg_templates;
#[cfg(test)]
mod tests_wg_api;
#[cfg(test)]
mod tests_wg_roles;
#[cfg(test)]
mod tests_wg_authority;
#[cfg(test)]
mod tests_wg_verifier;
#[cfg(test)]
mod tests_agy_parity;

use crate::http::routes::create_router;
use crate::http::state::AppState;
use std::sync::Arc;

pub(crate) async fn reserve_api_listener(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(address).await
}

#[cfg_attr(test, allow(dead_code))]
pub async fn serve(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
) -> Result<(), std::io::Error> {
    let app = create_router(state.clone());
    if let Ok(local_addr) = listener.local_addr() {
        state.pty_manager.read().set_broker_api_port(local_addr.port());
    }
    // #484 lane C: publish the authenticated broker endpoint only after the bind succeeds.
    let _broker_endpoint = crate::cred_broker::http::publish_endpoint(&listener)
        .map_err(|error| tracing::error!(%error, "Credential broker endpoint unavailable"))
        .ok();
    // #499: the operator token, also only after the bind succeeds. An isolated
    // instance (render checks, fixtures, smoke runs) binds its own port and must
    // never replace the live app's token, so it publishes none.
    if crate::instance::is_isolated() {
        tracing::info!("Isolated instance: no operator token; freeze bypass and API resume are off");
    } else if let Err(error) = crate::operator_auth::publish() {
        tracing::error!(%error, "Operator token unavailable; freeze bypass and API resume are off");
    }
    // #487 lane C: bounded-interval seat memory sampler (read-only, windowless).
    let seat_telemetry = tokio::spawn(crate::telemetry::watch_seats(state.clone()));
    // #487 lane E: the admission watcher starts only enqueued payloads, and only with headroom.
    let admission = tokio::spawn(crate::conductor_view::watch(state));
    let result = axum::serve(listener, app).await;
    admission.abort();
    seat_telemetry.abort();
    result
}

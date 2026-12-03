#[cfg(not(test))]
mod commands;
#[cfg(test)]
#[path = "commands/qa_commands.rs"]
mod qa_commands;
#[cfg(test)]
#[path = "commands/fusion_commands.rs"]
mod fusion_commands;
#[cfg(test)]
#[path = "commands/session_commands.rs"]
mod session_commands;
#[cfg(test)] mod acl_parity;
pub mod actions;
pub mod adapters;
pub mod artifacts;
pub mod claims;
pub mod cli;
pub mod conductor_view;
mod coordination;
mod cred_broker;
mod delivery;
pub mod gate;
pub mod transport;
pub mod domain;
pub mod events;
pub mod guard;
mod http;
mod instance;
#[cfg(test)]
mod instance_fixture_tests;
mod judgment;
pub mod machine;
mod operator_auth;
pub mod orchestrator;
mod preview;
mod process;
mod pty;
pub mod repo_identity;
mod review;
pub mod runtime;
mod session;
mod storage;
mod tauri_shim;
pub mod telemetry;
mod templates;
mod watcher;
mod wiki;
pub mod workspace;

#[cfg(not(test))]
use std::collections::HashSet;
#[cfg(not(test))]
use std::sync::Arc;
#[cfg(not(test))]
use std::time::Duration;
#[cfg(not(test))]
use parking_lot::RwLock;
#[cfg(not(test))]
use crate::actions::ActionRegistry;
#[cfg(not(test))]
use crate::domain::event::EventType;
#[cfg(not(test))]
use crate::http::handlers::cells::build_cells;
#[cfg(not(test))]
use crate::http::state::AppState;
#[cfg(not(test))]
use tauri::{Emitter, Manager};
#[cfg(not(test))]
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[cfg(not(test))]
use commands::{
    add_worker_to_session, apply_fusion_winner, assign_task, close_session,
    continue_after_planning, create_pty,
    get_app_config, get_coordination_log, get_current_branch, get_current_directory,
    get_pty_snapshot, get_pty_status, get_qa_verdict, get_run_journal, get_session, get_session_plan,
    get_session_storage_path,
    get_workers_state, git_fetch, git_pull, git_push, git_worktree_add, git_worktree_list,
    git_worktree_prune, git_worktree_remove, inject_to_pty, kill_pty, launch_debate, launch_fusion,
    launch_hive, launch_hive_v2, launch_research, launch_solo, launch_swarm, list_branches,
    list_ptys, list_session_files, list_sessions, list_stored_sessions, log_coordination_message,
    mark_plan_ready, operator_inject, paste_to_pty, queen_inject, queen_switch_branch, resize_pty,
    resume_agent, resume_session, stop_agent, stop_session, switch_branch, update_app_config,
    update_session_metadata, write_to_pty, CoordinationState, PtyManagerState,
    SessionControllerState, StorageState,
};
#[cfg(not(test))]
use pty::PtyManager;
#[cfg(not(test))]
use session::SessionController;
#[cfg(not(test))]
use storage::{ApplicationStateDb, SessionStorage};
#[cfg(not(test))]
use coordination::InjectionManager;
#[cfg(not(test))]
use events::EventBus;

#[cfg(not(test))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    instance::bootstrap();
    // #484 R8: latch HIVE_TOOL_GUARD once at launch, before any seat can spawn.
    guard::initialize_launch_mode();
    review::action_monitor::initialize_launch_mode();
    // Initialize tracing
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    #[cfg(target_os = "macos")]
    if !instance::is_isolated() {
        cli::env_path::initialize_macos_cli_environment();
    }

    // Initialize session storage
    let mut storage = SessionStorage::new().expect("Failed to initialize session storage");
    // Every app using this root must own it before reading or updating session state.
    let _session_owner = match storage.lock_session_owner() {
        Ok(lock) => lock,
        Err(error) => {
            tracing::error!(%error, "Could not claim the session store. Check for another Hive Manager instance");
            return;
        }
    };

    let mut config = storage.load_config().expect("Failed to load config");
    if let Some(settings) = instance::settings() {
        config.api.enabled = true;
        config.api.port = settings.port;
    }
    // Saved API settings may differ from those of a running older release.
    let legacy_ownership_verified = if !instance::is_isolated() {
        match transport::process::other_hive_manager_running() {
            Ok(false) => true,
            Ok(true) => {
                tracing::error!("Another Hive Manager process is running");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "Session reconciliation disabled because ownership could not be verified");
                false
            }
        }
    } else {
        true
    };
    // The previous release does not hold the session-store lock. Reserve the
    // configured API address before touching history; a listener there may
    // still belong to that release.
    let api_listener = if config.api.enabled {
        match tauri::async_runtime::block_on(http::reserve_api_listener(config.api.port)) {
            Ok(listener) => Some(listener),
            Err(error) => {
                tracing::error!(%error, "Could not reserve the HTTP API address. Check for another Hive Manager instance");
                if instance::is_isolated() {
                    std::process::exit(78);
                }
                None
            }
        }
    } else {
        None
    };
    let reconciliation_allowed =
        legacy_ownership_verified && (!config.api.enabled || api_listener.is_some());
    storage.reconciliation_allowed = reconciliation_allowed;
    let storage = Arc::new(storage);
    // Initialize the SQLite application_state DB alongside file storage (runs migrations
    // idempotently). Shared via Arc onto AppState for HTTP + downstream subsystems.
    let app_state_db = Arc::new(
        ApplicationStateDb::open(storage.base_dir())
            .expect("Failed to initialize application_state db"),
    );
    let pty_replay_buffer_bytes = config.pty_replay_buffer_bytes;
    let broker_api_port = if config.api.enabled { config.api.port } else { 0 };
    let shared_config = Arc::new(tokio::sync::RwLock::new(config));
    let event_bus = EventBus::new(storage.base_dir().clone());

    // #207: sweep per-agent CLI state stores left behind by finished sessions. Off the
    // startup path — it walks and deletes directories — and best-effort by design.
    std::thread::spawn(crate::cli::agent_store::cleanup_stale_stores);

    // Create shared state
    let pty_manager = Arc::new(RwLock::new(PtyManager::new()));
    pty_manager.read().set_broker_api_port(broker_api_port);
    // #287: operator-tunable replay history; clamped inside the manager.
    if let Some(bytes) = pty_replay_buffer_bytes {
        pty_manager.write().set_replay_capacity(bytes);
    }
    let session_controller = Arc::new(RwLock::new(SessionController::new(Arc::clone(
        &pty_manager,
    ))));
    // #484 lane D: production seats use the packaged guard resolver; lib tests opt in explicitly.
    pty_manager.read().attach_managed_guard();
    // #487 lane A: one windowless in-process memory sampler; it runs even with HTTP disabled.
    machine::start(&pty_manager, &event_bus);
    let injection_manager = Arc::new(RwLock::new(InjectionManager::new(
        Arc::clone(&pty_manager),
        SessionStorage::new().expect("Failed to initialize injection manager storage"),
    )));

    // #125: build the run journal + ledger store on the shared SQLite DB and ensure its
    // tables exist (idempotent CREATE TABLE IF NOT EXISTS, run once at startup — NOT a
    // register_migration hook). Threaded into the controller by construction so the
    // write-step seams can record/resume.
    let run_journal_store = crate::storage::RunJournalStore::new(Arc::clone(&app_state_db));
    run_journal_store
        .ensure_schema()
        .expect("Failed to initialize run_journal schema");

    // #126: build the durable sub-agent run queue on the same shared SQLite DB and ensure
    // its `agent_run_queue` table exists (idempotent CREATE TABLE IF NOT EXISTS, run once at
    // startup). The QueueManager wraps the repo + EventBus and is the source of truth for
    // queued/running/finalized workers; Session.agents stays a UI cache.
    let queue_repo = Arc::new(crate::storage::QueueRepo::new(Arc::clone(&app_state_db)));
    queue_repo
        .ensure_schema()
        .expect("Failed to initialize agent_run_queue schema");
    let queue_pty_manager = Arc::clone(&pty_manager);
    let queue_manager = Arc::new(
        crate::coordination::QueueManager::new_with_liveness_probe(
            Arc::clone(&queue_repo),
            Arc::clone(&event_bus),
            move |worker_id| queue_pty_manager.read().is_alive(worker_id),
        ),
    );

    // Set storage on session controller
    {
        let mut controller = session_controller.write();
        controller.set_storage(Arc::clone(&storage));
        controller.set_event_bus(Arc::clone(&event_bus));
        controller.set_run_journal(run_journal_store.clone());
    }

    // Unified action registry — the single registration point shared by the
    // Tauri #[command] wrappers (caller=Frontend) and the HTTP layer (caller=Http).
    let action_registry: Arc<ActionRegistry> = Arc::new(crate::actions::build_registry());

    let mut context = tauri::generate_context!();
    if let Some(settings) = instance::settings() {
        for window in &mut context.config_mut().app.windows {
            window.data_directory = Some(settings.root.join("webview"));
            if let Some(args) = settings.additional_browser_args() {
                window.additional_browser_args = Some(args);
            }
            window.focus = false;
            window.skip_taskbar = true;
            window.x = Some(-20000.0);
            window.y = Some(-20000.0);
        }
    }

    let mut builder = tauri::Builder::default();
    if !instance::is_isolated() {
        builder = builder
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_opener::init())
            .plugin(tauri_plugin_shell::init())
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init())
            .plugin(tauri_plugin_clipboard_manager::init());
    }
    if let Some(settings) = instance::settings() {
        builder = builder.plugin(
            tauri::plugin::Builder::<tauri::Wry>::new("instance")
                .js_init_script(settings.init_script())
                .build(),
        );
    }
    builder
        .manage(PtyManagerState(Arc::clone(&pty_manager)))
        .manage(SessionControllerState(Arc::clone(&session_controller)))
        .manage(CoordinationState(Arc::clone(&injection_manager)))
        .manage(StorageState(Arc::clone(&storage)))
        .manage(Arc::clone(&action_registry))
        .setup(move |app| {
            crate::templates::warn_stale_template_overrides(&storage.templates_dir());
            // Set app handle for event emission
            {
                let mut controller = session_controller.write();
                controller.set_app_handle(app.handle().clone());
            }
            {
                let mut injection = injection_manager.write();
                injection.set_app_handle(app.handle().clone());
            }

            instance::load_fixtures(&session_controller.read(), &storage)
                .map_err(std::io::Error::other)?;

            if reconciliation_allowed {
                match storage.reconcile_sessions(&session_controller, false) {
                    Ok(report) => {
                        for (id, error) in report.errors {
                            tracing::warn!(session_id = %id, %error, "Could not reconcile session at startup");
                        }
                    }
                    Err(error) => tracing::warn!(%error, "Could not scan sessions for startup reconciliation"),
                }
            }

            // Build the SINGLE shared AppState now that the app handle exists, and
            // hand the SAME Arc to both the Tauri-managed state (used by migrated
            // #[command]s via the action registry) and the HTTP server below.
            // This unifies the two former state holders onto one Arc<AppState>.
            let app_state = Arc::new(AppState::new(
                shared_config.clone(),
                Arc::clone(&pty_manager),
                Arc::clone(&session_controller),
                Arc::clone(&injection_manager),
                Arc::clone(&storage),
                Arc::clone(&event_bus),
                Arc::clone(&app_state_db),
                Arc::clone(&queue_manager),
                Some(app.handle().clone()),
            ));
            // Attach the shared registry so HTTP handlers can dispatch actions.
            app_state.set_registry(Arc::clone(&action_registry));
            app_state.load_persisted_frozen_queues();
            app.manage(Arc::clone(&app_state));
            tauri::async_runtime::spawn(session::tripwire::watch(Arc::clone(&app_state)));
            tauri::async_runtime::spawn(review::action_monitor::scheduler::watch(Arc::clone(&app_state)));

            // Desktop-only stall detection: this Tauri setup task does not run in headless HTTP
            // deployments. It emits typed agent-stalled reasons plus agent-recovered.
            let stall_controller = session_controller.clone();
            let stall_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let stall_threshold = Duration::from_secs(180); // 3 minutes
                let mut known_stalled: std::collections::HashMap<(String, String), String> =
                    std::collections::HashMap::new();
                let mut interval = tokio::time::interval(Duration::from_secs(60));
                loop {
                    interval.tick().await;
                    let controller = stall_controller.read();
                    if instance::is_isolated() {
                        instance::maintain_fixture_heartbeats(&controller, chrono::Utc::now());
                    }
                    let sessions = controller.list_sessions();
                    let running_session_ids: Vec<String> = sessions
                        .iter()
                        .filter(|s| s.state.is_monitorable())
                        .map(|s| s.id.clone())
                        .collect();
                    drop(sessions);

                    let mut currently_stalled: std::collections::HashMap<
                        (String, String),
                        String,
                    > = std::collections::HashMap::new();
                    for session_id in &running_session_ids {
                        let stalled =
                            controller.get_stalled_agent_reports(session_id, stall_threshold);
                        for (agent_id, _last_activity, status) in stalled {
                            let reason = match status {
                                crate::pty::AgentStatus::WaitingForInput(reason)
                                    if reason == "awaiting_injected_turn" =>
                                {
                                    "awaiting_injected_turn"
                                }
                                crate::pty::AgentStatus::WaitingForInput(reason) if reason == "trust_prompt" => "trust_prompt",
                                crate::pty::AgentStatus::Idle => "idle",
                                _ => "crashed",
                            };
                            currently_stalled.insert(
                                (session_id.clone(), agent_id),
                                reason.to_string(),
                            );
                        }
                    }
                    drop(controller);

                    // Emit agent-stalled for a newly stalled agent or a changed reason.
                    for ((sid, aid), reason) in &currently_stalled {
                        if known_stalled.get(&(sid.clone(), aid.clone())) != Some(reason) {
                            let _ = stall_app_handle.emit("agent-stalled", serde_json::json!({
                                "session_id": sid,
                                "agent_id": aid,
                                "reason": reason,
                            }));
                        }
                    }
                    // Emit agent-recovered for no longer stalled
                    for (sid, aid) in known_stalled.keys() {
                        if !currently_stalled.contains_key(&(sid.clone(), aid.clone())) {
                            let _ = stall_app_handle.emit("agent-recovered", serde_json::json!({
                                "session_id": sid,
                                "agent_id": aid,
                            }));
                        }
                    }
                    known_stalled = currently_stalled;
                }
            });

            // Desktop-only, like stall detection above. Probes each live seat's exit status
            // and watches fresh spawns for a folder-trust prompt.
            let dead_seat_controller = session_controller.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(5));
                loop {
                    interval.tick().await;
                    let controller = dead_seat_controller.read();
                    let session_ids: Vec<String> = controller
                        .list_sessions()
                        .iter()
                        .filter(|session| session.state.is_monitorable())
                        .map(|session| session.id.clone())
                        .collect();
                    for session_id in &session_ids {
                        controller.sweep_dead_startup_seats(session_id);
                    }
                    controller.sweep_live_trust_prompts(); // #466
                }
            });

            // #126: durable run-queue maintenance — every 30s, reclaim stuck running rows
            // (heartbeat older than STUCK_CUTOFF flips back to 'queued', emits
            // WorkerReclaimed) and finalize no-progress / continuation-exceeded runs (emits
            // WorkerFinalized). Reclaim never kills a live PTY; it only marks a row claimable.
            let maintenance_queue_manager = Arc::clone(&queue_manager);
            let maintenance_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(30));
                loop {
                    interval.tick().await;
                    match maintenance_queue_manager.run_maintenance().await {
                        Ok(()) => {
                            // Nudge the frontend store to refetch /queue after a maintenance pass.
                            let _ = maintenance_app_handle.emit("queue-updated", serde_json::json!({}));
                        }
                        Err(e) => tracing::warn!("Queue maintenance pass failed: {e}"),
                    }
                }
            });

            let cell_event_controller = session_controller.clone();
            let cell_event_storage = storage.clone();
            let cell_event_bus = event_bus.clone();
            let cell_event_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut receiver = cell_event_bus.subscribe();

                let emit_cell_updates_for_sessions = |session_ids: &mut HashSet<String>| {
                    for session_id in session_ids.drain() {
                        let session = {
                            let controller = cell_event_controller.read();
                            controller.get_session(&session_id)
                        };

                        if let Some(session) = session {
                            let payload = serde_json::json!({
                                "session_id": session_id,
                                "cells": build_cells(&session, &cell_event_storage),
                            });
                            let _ = cell_event_app_handle.emit("cell-updated", payload);
                        }
                    }
                };

                loop {
                    let event = match receiver.recv().await {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let mut pending_sessions = {
                                let controller = cell_event_controller.read();
                                controller
                                    .list_sessions()
                                    .into_iter()
                                    .filter(|session| session.state.is_monitorable())
                                    .map(|session| session.id)
                                    .collect::<HashSet<_>>()
                            };
                            emit_cell_updates_for_sessions(&mut pending_sessions);
                            continue;
                        }
                    };

                    if !matches!(
                        event.event_type,
                        EventType::AgentLaunched
                            | EventType::AgentCompleted
                            | EventType::AgentStopped
                            | EventType::AgentWaitingInput
                            | EventType::AgentInputResolved
                            | EventType::AgentFailed
                            | EventType::ArtifactUpdated
                            | EventType::CellCreated
                            | EventType::CellStatusChanged
                            | EventType::WorkspaceCreated
                    ) {
                        continue;
                    }

                    let mut pending_sessions = HashSet::from([event.session_id]);

                    tokio::time::sleep(Duration::from_millis(50)).await;

                    let mut closed = false;

                    loop {
                        match receiver.try_recv() {
                            Ok(event) => {
                                if matches!(
                                    event.event_type,
                                    EventType::AgentLaunched
                                        | EventType::AgentCompleted
                                        | EventType::AgentStopped
                                        | EventType::AgentWaitingInput
                                        | EventType::AgentInputResolved
                                        | EventType::AgentFailed
                                        | EventType::ArtifactUpdated
                                        | EventType::CellCreated
                                        | EventType::CellStatusChanged
                                        | EventType::WorkspaceCreated
                                ) {
                                    pending_sessions.insert(event.session_id);
                                }
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                                closed = true;
                                break;
                            }
                            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                                let controller = cell_event_controller.read();
                                pending_sessions.extend(
                                    controller
                                        .list_sessions()
                                        .into_iter()
                                        .filter(|session| session.state.is_monitorable())
                                        .map(|session| session.id),
                                );
                                break;
                            }
                        }
                    }

                    emit_cell_updates_for_sessions(&mut pending_sessions);

                    if closed {
                        break;
                    }
                }
            });

            // Start HTTP server if enabled, sharing the SAME Arc<AppState> the
            // Tauri command surface uses so both surfaces see identical state.
            // (The app_state_db from #124 is already folded into this unified
            // Arc<AppState>, so the HTTP server sees the same SQLite layer.)
            let http_state = Arc::clone(&app_state);
            if let Some(listener) = api_listener {
                tauri::async_runtime::spawn(async move {
                    tracing::info!(address = ?listener.local_addr(), "Starting HTTP API");
                    if let Err(e) = http::serve(http_state, listener).await {
                        tracing::error!("HTTP server error: {}", e);
                        if instance::is_isolated() {
                            std::process::exit(78);
                        }
                    }
                });
            }

            // Isolated fixtures have no live agents; do not admit native completion events.
            if !instance::is_isolated() {
                // Set up worker-completed event listener for sequential spawning
                let session_controller_clone = session_controller.clone();
                use tauri::Listener;
                app.listen("worker-completed", move |event: tauri::Event| {
                    let payload = event.payload();

                    // Parse the payload (session_id, worker_id, task_file)
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
                        let session_id = json.get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let worker_id = json.get("worker_id")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u8;

                        if session_id.is_empty() || worker_id == 0 {
                            tracing::warn!("Invalid worker-completed payload: {}", payload);
                            return;
                        }

                        tracing::info!("Worker {} completed, spawning next worker", worker_id);

                        // Spawn async task to handle worker completion
                        let controller = session_controller_clone.clone();
                        let session_id_clone = session_id.to_string();
                        tauri::async_runtime::spawn_blocking(move || {
                            let result = tauri::async_runtime::block_on(async {
                                let controller_read = controller.read();
                                controller_read.on_worker_completed(&session_id_clone, worker_id).await
                            });

                            if let Err(e) = result {
                                tracing::error!("Failed to handle worker completion: {}", e);
                            }
                        });
                    } else {
                        tracing::warn!("Failed to parse worker-committed payload: {}", payload);
                    }
                });

                // Set up fusion-variant-completed event listener for judge spawning
                let fusion_controller_clone = session_controller.clone();
                app.listen("fusion-variant-completed", move |event: tauri::Event| {
                    let payload = event.payload();

                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
                        let session_id = json.get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let variant_index = json.get("variant_index")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as u8;

                        if session_id.is_empty() || variant_index == 0 {
                            tracing::warn!("Invalid fusion-variant-completed payload: {}", payload);
                            return;
                        }

                        tracing::info!(
                            "Fusion variant {} completed for session {}, checking judge trigger",
                            variant_index,
                            session_id
                        );

                        let controller = fusion_controller_clone.clone();
                        let session_id_clone = session_id.to_string();
                        tauri::async_runtime::spawn_blocking(move || {
                            let result = tauri::async_runtime::block_on(async {
                                let controller_read = controller.read();
                                controller_read
                                    .on_fusion_variant_completed(&session_id_clone, variant_index)
                                    .await
                            });

                            if let Err(e) = result {
                                tracing::error!("Failed to handle fusion variant completion: {}", e);
                            }
                        });
                    } else {
                        tracing::warn!("Failed to parse fusion-variant-completed payload: {}", payload);
                    }
                });

                let debate_controller_clone = session_controller.clone();
                app.listen("debate-round-completed", move |event: tauri::Event| {
                    let payload = event.payload();

                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
                        let session_id = json.get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let debater_index = json.get("debater_index")
                            .and_then(|v| v.as_u64())
                            .and_then(|value| u8::try_from(value).ok())
                            .unwrap_or(0);
                        let round = json.get("round")
                            .and_then(|v| v.as_u64())
                            .and_then(|value| u8::try_from(value).ok())
                            .unwrap_or(0);

                        if session_id.is_empty() || debater_index == 0 || round == 0 {
                            tracing::warn!("Invalid debate-round-completed payload: {}", payload);
                            return;
                        }

                        tracing::info!(
                            "Debate debater {} completed round {} for session {}, checking next step",
                            debater_index,
                            round,
                            session_id
                        );

                        let controller = debate_controller_clone.clone();
                        let session_id_clone = session_id.to_string();
                        tauri::async_runtime::spawn_blocking(move || {
                            let result = tauri::async_runtime::block_on(async {
                                let controller_read = controller.read();
                                controller_read
                                    .on_debate_round_completed(&session_id_clone, debater_index, round)
                                    .await
                            });

                            if let Err(e) = result {
                                tracing::error!("Failed to handle debate round completion: {}", e);
                            }
                        });
                    } else {
                        tracing::warn!("Failed to parse debate-round-completed payload: {}", payload);
                    }
                });

                let milestone_controller_clone = session_controller.clone();
                app.listen("milestone-ready", move |event: tauri::Event| {
                    let payload = event.payload();

                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
                        let session_id = json
                            .get("session_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        if session_id.is_empty() {
                            tracing::warn!("Invalid milestone-ready payload: {}", payload);
                            return;
                        }
                        let Some(path) = json.get("path").and_then(|value| value.as_str()) else {
                            tracing::warn!("Milestone-ready payload has no file path: {}", payload);
                            return;
                        };

                        tracing::info!(
                            "Milestone-ready signal observed for session {}, checking evaluator launch/respawn",
                            session_id
                        );

                        let controller = milestone_controller_clone.clone();
                        let session_id_clone = session_id.to_string();
                        let milestone_path = std::path::PathBuf::from(path);
                        tauri::async_runtime::spawn_blocking(move || {
                            let controller_read = controller.read();
                            if let Err(err) = controller_read
                                .on_milestone_ready_from_file(&session_id_clone, &milestone_path)
                            {
                                tracing::error!(
                                    "Failed to handle milestone-ready signal for {}: {}",
                                    session_id_clone,
                                    err
                                );
                            }
                        });
                    } else {
                        tracing::warn!("Failed to parse milestone-ready payload: {}", payload);
                    }
                });

                // Fast-path consumers for verdict files. The watcher emits these when
                // qa-verdict.json / prince-verdict.json appear; without a listener the
                // signal was silently dropped and the UI only refreshed on the next poll.
                // We push an immediate session-update so operators see the new state at once.
                for verdict_event in ["qa-verdict", "prince-verdict"] {
                    let verdict_controller_clone = session_controller.clone();
                    app.listen(verdict_event, move |event: tauri::Event| {
                        let payload = event.payload();
                        if let Ok(json) = serde_json::from_str::<serde_json::Value>(payload) {
                            let session_id = json
                                .get("session_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if session_id.is_empty() {
                                return;
                            }
                            tracing::info!(
                                event = %verdict_event,
                                session_id = %session_id,
                                "Verdict file observed; emitting session update"
                            );
                            let controller = verdict_controller_clone.clone();
                            tauri::async_runtime::spawn_blocking(move || {
                                controller.read().emit_session_update(&session_id);
                            });
                        }
                    });
                }
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            // Tripwire operator commands (lane D, #484)
            http::handlers::tripwire::get_tripwire_status,
            http::handlers::tripwire::resolve_tripwire,
            http::handlers::action_monitor::retry_action_monitor,
            http::handlers::tripwire::resolve_credential_approval,
            // PTY commands
            create_pty,
            write_to_pty,
            paste_to_pty,
            inject_to_pty,
            resize_pty,
            kill_pty,
            get_pty_status,
            get_pty_snapshot,
            list_ptys,
            // Session commands
            launch_hive,
            launch_hive_v2,
            launch_research,
            launch_swarm,
            launch_solo,
            launch_fusion,
            apply_fusion_winner,
            launch_debate,
            get_session,
            get_qa_verdict,
            list_sessions,
            stop_session,
            close_session,
            stop_agent,
            update_session_metadata,
            // Coordination commands
            queen_inject,
            queen_switch_branch,
            operator_inject,
            actions::approval::resolve_approval,
            add_worker_to_session,
            get_coordination_log,
            log_coordination_message,
            get_workers_state,
            assign_task,
            get_session_storage_path,
            list_stored_sessions,
            get_current_directory,
            get_app_config,
            update_app_config,
            cli::health::get_cli_health,
            get_session_plan,
            // Preview commands
            preview::open_preview_window,
            preview::close_preview_window,
            preview::dock_preview_window,
            preview::undock_preview_window,
            preview::reload_preview_window,
            preview::get_preview_status,
            // Git commands
            list_branches,
            get_current_branch,
            switch_branch,
            git_pull,
            git_push,
            git_fetch,
            git_worktree_add,
            git_worktree_list,
            git_worktree_remove,
            git_worktree_prune,
            // Planning phase commands
            continue_after_planning,
            mark_plan_ready,
            resume_session,
            resume_agent,
            get_run_journal,
            list_session_files,
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    for error in state.pty_manager.read().shutdown_transports() {
                        tracing::error!("Transport shutdown failed: {error}");
                    }
                }
            }
        });
}

#[cfg(test)]
pub fn run() {}

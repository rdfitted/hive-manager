fn persist_test_session_meta(storage: &SessionStorage, session_id: &str, project: &std::path::Path) {
    let persisted = crate::storage::PersistedSession {
        id: session_id.to_owned(),
        name: None,
        color: None,
        session_type: crate::storage::SessionTypeInfo::Hive { worker_count: 1 },
        project_path: project.to_string_lossy().into_owned(),
        created_at: chrono::Utc::now(),
        last_activity_at: Some(chrono::Utc::now()),
        agents: Vec::new(),
        state: "Running".to_owned(),
        default_cli: "claude".to_owned(),
        default_model: None,
        default_principal_cli: None,
        default_principal_model: None,
        default_principal_flags: Vec::new(),
        execution_policy: crate::domain::HiveExecutionPolicy::default(),
        qa_workers: Vec::new(),
        max_qa_iterations: 3,
        qa_timeout_secs: 300,
        qa_inconclusive_at: None,
        auth_strategy: "default".to_owned(),
        worktree_path: None,
        worktree_branch: None,
        no_git: false,
    };
    storage.save_session(&persisted).unwrap();
}

#[tokio::test]
async fn review_round_two_frozen_injection_queues_and_delivers_in_order_on_resume() {
    let (temp, app, state) = setup_test_app();
    const SESSION: &str = "df486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker = format!("{SESSION}-worker-1");
    let queen = format!("{SESSION}-queen");
    let evaluator = format!("{SESSION}-evaluator");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), queen.as_str()],
    );
    persist_test_session_meta(&state.storage, SESSION, &project);
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    crate::guard::frozen::freeze(
        &dir,
        &crate::guard::frozen::FreezeRecord {
            ts: "2026-12-02T20:00:00Z".into(),
            seat: worker.clone(),
            vendor: "codex".into(),
            tool: "Bash".into(),
            reason_code: "policy_denied".into(),
            rule_id: "guard_kill_switch".into(),
            input_summary: "shell command".into(),
        },
    )
    .unwrap();
    {
        let manager = state.pty_manager.read();
        for (id, role) in [
            (
                &worker,
                AgentRole::Worker {
                    index: 1,
                    parent: Some(queen.clone()),
                },
            ),
            (&queen, AgentRole::Queen),
        ] {
            manager
                .create_session(id.clone(), role, "claude", &[], None, 80, 24)
                .unwrap();
        }
        manager.set_session_projects(Arc::new(move |id| {
            matches!(id, SESSION | SESSION_ID).then(|| project.clone())
        }));
        manager.attach_managed_guard();
    }
    let app = app.merge(
        Router::new()
            .route(
                "/api/sessions/{id}/conversations/{agent}/append",
                post(crate::http::handlers::conversations::append_conversation),
            )
            .with_state(Arc::clone(&state)),
    );
    // Same-session injects and conversation appends queue while frozen (#522).
    for (path, body) in [
        (
            "inject".to_owned(),
            json!({"target_agent_id":worker,"message":"first-operator"}),
        ),
        (
            "inject/queen".to_owned(),
            json!({"queen_id":queen,"target_worker_id":worker,"message":"second-queen"}),
        ),
        (
            "inject/evaluator".to_owned(),
            json!({"evaluator_id":evaluator,"target_agent_id":queen,"message":"third-evaluator"}),
        ),
        (
            format!("agents/{worker}/input"),
            json!({"input":"fourth-input"}),
        ),
        (
            format!("conversations/{queen}/append"),
            json!({"from":worker,"content":"fifth-conversation"}),
        ),
    ] {
        let (status, response) = post_inject(
            app.clone(),
            &format!("/api/sessions/{SESSION}/{path}"),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{path}: {response}");
        assert_eq!(response["status"], "queued", "{path}: {response}");
        assert_eq!(response["queued"], true, "{path}: {response}");
        assert_eq!(response["reason_code"], "hive_frozen", "{path}: {response}");
    }
    // Nothing written to PTY or logs while frozen.
    assert!(state
        .storage
        .read_coordination_log(SESSION, None)
        .unwrap()
        .is_empty());
    assert!(state
        .storage
        .read_conversation(SESSION, &queen, None)
        .await
        .unwrap()
        .is_empty());
    {
        let manager = state.pty_manager.read();
        assert!(manager.write_records_for_test(&worker).unwrap().is_empty());
        assert!(manager.write_records_for_test(&queen).unwrap().is_empty());
    }

    // Cross-session injection and branch-switch shell commands stay refused.
    let (cross_status, cross_body) = post_inject(
        app,
        &format!("/api/sessions/{SESSION_ID}/inject"),
        json!({"target_agent_id":worker,"message":"cross-session"}),
    )
    .await;
    assert_eq!(cross_status, StatusCode::CONFLICT, "{cross_body}");
    let denied =
        state
            .injection_manager
            .read()
            .queen_switch_branch(SESSION, &queen, &[], "fixture");
    assert!(denied.unwrap_err().to_string().starts_with("hive_frozen:"));

    // On resume, all queued injects and conversation messages deliver in order.
    let incident = crate::session::tripwire::load(&dir)
        .unwrap()
        .incident
        .unwrap()
        .id;
    crate::http::handlers::tripwire::resolve(
        &state,
        SESSION,
        Some(&incident),
        crate::http::handlers::tripwire::TripwireDecision::Resume,
    )
    .unwrap();
    let worker_writes: String = state
        .pty_manager
        .read()
        .write_records_for_test(&worker)
        .unwrap()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let pos1 = worker_writes.find("first-operator").expect("first delivered");
    let pos2 = worker_writes.find("second-queen").expect("second delivered");
    let pos4 = worker_writes.find("fourth-input").expect("fourth delivered");
    assert!(pos1 < pos2 && pos2 < pos4, "FIFO order broken: {worker_writes}");
    let queen_writes: String = state
        .pty_manager
        .read()
        .write_records_for_test(&queen)
        .unwrap()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(queen_writes.contains("third-evaluator"), "{queen_writes}");
    let conv = state
        .storage
        .read_conversation(SESSION, &queen, None)
        .await
        .unwrap();
    assert_eq!(conv.len(), 1);
    assert_eq!(conv[0].content, "fifth-conversation");
}

async fn post_with_operator(app: Router, path: &str, body: Value, token: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header(crate::operator_auth::HEADER, token);
    }
    let response = app
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// #499: a frozen hive admits operator-token injections and nothing else, and an
/// operator-token resume clears the current incident and wakes the Queen.
#[tokio::test]
async fn operator_token_reaches_a_frozen_hive_and_resumes_it() {
    crate::operator_auth::install(crate::operator_auth::TEST_TOKEN);
    let (temp, app, state) = setup_test_app();
    const SESSION: &str = "7f0c2b44-5a1e-4c8e-9d3a-0b1c2d3e4f50";
    let worker = format!("{SESSION}-worker-1");
    let queen = format!("{SESSION}-queen");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), queen.as_str()],
    );
    persist_test_session_meta(&state.storage, SESSION, &project);
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    let record = crate::guard::frozen::FreezeRecord {
        ts: "2026-12-01T12:44:57Z".into(),
        seat: queen.clone(),
        vendor: "claude".into(),
        tool: "Bash".into(),
        reason_code: "policy_denied".into(),
        rule_id: "protected_guard_state".into(),
        input_summary: "shell command".into(),
    };
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    {
        let manager = state.pty_manager.read();
        for (id, role) in [
            (&worker, AgentRole::Worker { index: 1, parent: Some(queen.clone()) }),
            (&queen, AgentRole::Queen),
        ] {
            manager.create_session(id.clone(), role, "claude", &[], None, 80, 24).unwrap();
        }
        manager.set_session_projects(Arc::new(move |id| {
            matches!(id, SESSION | SESSION_ID).then(|| project.clone())
        }));
        manager.attach_managed_guard();
    }
    let token = Some(crate::operator_auth::TEST_TOKEN);
    let inject = format!("/api/sessions/{SESSION}/inject");

    // No token, or the wrong one: queued while frozen (not written to PTY until resume).
    for bad in [None, Some("0123")] {
        let (status, body) = post_with_operator(
            app.clone(), &inject, json!({"target_agent_id":worker,"message":"hold-queued"}), bad,
        ).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "queued", "{body}");
    }
    assert!(state.pty_manager.read().write_records_for_test(&worker).unwrap().is_empty());

    // The operator token gets through, and the log says the hive was frozen.
    let (status, body) = post_with_operator(
        app.clone(), &inject, json!({"target_agent_id":worker,"message":"hold"}), token,
    ).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!state.pty_manager.read().write_records_for_test(&worker).unwrap().is_empty());
    assert_eq!(body["status"], "success", "{body}");
    {
        // The submit-retry paths follow the same rule while frozen: an ordinary
        // keystroke is refused, the operator's goes through.
        let manager = state.pty_manager.read();
        let instance = manager.instance_id(&worker).unwrap();
        assert!(matches!(manager.write_instance(&worker, instance, &[13u8]), Err(crate::pty::PtyError::HiveFrozen)));
        assert!(manager.write_instance_as_operator(&worker, instance, &[13u8]).is_ok());
        assert!(matches!(
            manager.retry_staged_submit(&worker, (instance, 0), || false, || false, false),
            Err(crate::pty::PtyError::HiveFrozen)
        ));
        assert!(manager.retry_staged_submit(&worker, (instance, 0), || false, || false, true).is_ok());
    }
    let log = state.storage.read_coordination_log(SESSION, None).unwrap();
    assert!(log.iter().any(|entry| format!("{entry:?}").contains("[OPERATOR, hive frozen] hold")), "{log:?}");

    // The token doesn't deliver agent routes immediately (they queue) or open another session's agents.
    let (status, body) = post_with_operator(
        app.clone(),
        &format!("/api/sessions/{SESSION}/inject/queen"),
        json!({"queen_id":queen,"target_worker_id":worker,"message":"go"}),
        token,
    ).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "queued", "{body}");
    let (status, body) = post_with_operator(
        app.clone(), &inject, json!({"target_agent_id":AGENT_ID,"message":"cross"}), token,
    ).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Resume: no token is forbidden; a stale incident is a conflict.
    let resume = format!("/api/sessions/{SESSION}/tripwire/resume");
    let incident = crate::session::tripwire::load(&dir).unwrap().incident.unwrap().id;
    let (status, _) = post_with_operator(app.clone(), &resume, json!({"incident_id":incident}), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = post_with_operator(app.clone(), &resume, json!({"incident_id":"stale"}), token).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post_with_operator(
        app.clone(), "/api/sessions/a..b/tripwire/resume", json!({"incident_id":incident}), token,
    ).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post_with_operator(
        app.clone(),
        "/api/sessions/00000000-0000-4000-8000-000000000000/tripwire/resume",
        json!({"incident_id":incident}),
        token,
    ).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(crate::guard::frozen::is_frozen(&dir).unwrap());
    let queen_writes_before = state.pty_manager.read().write_records_for_test(&queen).unwrap().len();

    // The current incident with the token resumes, and the Queen hears about it.
    let (status, body) = post_with_operator(app.clone(), &resume, json!({"incident_id":incident}), token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!crate::guard::frozen::is_frozen(&dir).unwrap());
    assert_eq!(body["queen_woken"], true, "{body}");
    let writes = state.pty_manager.read().write_records_for_test(&queen).unwrap();
    assert!(writes.len() > queen_writes_before);
    let woken = writes.iter().map(|bytes| String::from_utf8_lossy(bytes).into_owned()).collect::<String>();
    assert!(woken.contains("[HIVE MANAGER] The hive was frozen at 2026-12-01T12:44:57Z"), "{woken}");
    assert!(woken.contains("rule protected_guard_state"), "{woken}");

    // A second resume of the same incident changes nothing.
    let (status, _) = post_with_operator(app.clone(), &resume, json!({"incident_id":incident}), token).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // With no Queen to wake, the resume still succeeds and says the wake-up failed.
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    state.pty_manager.read().kill(&queen).ok();
    let incident = crate::session::tripwire::load(&dir).unwrap().incident.unwrap().id;
    let (status, body) = post_with_operator(app, &resume, json!({"incident_id":incident}), token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!crate::guard::frozen::is_frozen(&dir).unwrap());
    assert_eq!(body["queen_woken"], false, "{body}");
    assert!(body["wake_error"].as_str().unwrap().contains("Message her directly"), "{body}");
}

#[tokio::test]
async fn review_r1_f4_frozen_queue_persists_across_restart_and_drains_on_resume() {
    let (temp, app, state) = setup_test_app();
    const SESSION: &str = "11486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker = format!("{SESSION}-worker-1");
    let queen = format!("{SESSION}-queen");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), queen.as_str()],
    );
    persist_test_session_meta(&state.storage, SESSION, &project);
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    crate::guard::frozen::freeze(
        &dir,
        &crate::guard::frozen::FreezeRecord {
            ts: "2026-12-02T20:00:00Z".into(),
            seat: worker.clone(),
            vendor: "codex".into(),
            tool: "Bash".into(),
            reason_code: "policy_denied".into(),
            rule_id: "guard_kill_switch".into(),
            input_summary: "shell command".into(),
        },
    )
    .unwrap();
    {
        let manager = state.pty_manager.read();
        manager
            .create_session(
                worker.clone(),
                AgentRole::Worker {
                    index: 1,
                    parent: Some(queen.clone()),
                },
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        let project_clone = project.clone();
        manager.set_session_projects(Arc::new(move |id| {
            (id == SESSION).then(|| project_clone.clone())
        }));
        manager.attach_managed_guard();
    }
    let app = app.merge(
        Router::new()
            .route(
                "/api/sessions/{id}/conversations/{agent}/append",
                post(crate::http::handlers::conversations::append_conversation),
            )
            .with_state(Arc::clone(&state)),
    );

    let (s1, _) = post_inject(
        app.clone(),
        &format!("/api/sessions/{SESSION}/inject"),
        json!({"target_agent_id":worker,"message":"persisted-first"}),
    )
    .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    let (s2, _) = post_inject(
        app.clone(),
        &format!("/api/sessions/{SESSION}/conversations/{queen}/append"),
        json!({"from":worker,"content":"persisted-second"}),
    )
    .await;
    assert_eq!(s2, StatusCode::ACCEPTED);
    assert!(dir.join(crate::http::state::FROZEN_QUEUE_FILE).is_file());

    // Simulate app restart with fresh AppState sharing the same storage directory.
    let storage2 = Arc::new(SessionStorage::new_with_base(state.storage.base_dir().clone()).unwrap());
    let pty2 = Arc::new(parking_lot::RwLock::new(PtyManager::new()));
    let controller2 = Arc::new(parking_lot::RwLock::new(SessionController::new(Arc::clone(&pty2))));
    controller2.write().set_storage(Arc::clone(&storage2));
    let session2 = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), queen.as_str()],
    );
    controller2.read().insert_test_session(session2);
    {
        let manager = pty2.read();
        manager
            .create_session(
                worker.clone(),
                AgentRole::Worker {
                    index: 1,
                    parent: Some(queen.clone()),
                },
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        let project_clone = project.clone();
        manager.set_session_projects(Arc::new(move |id| {
            (id == SESSION).then(|| project_clone.clone())
        }));
        manager.attach_managed_guard();
    }
    let injection2 = Arc::new(parking_lot::RwLock::new(InjectionManager::new(
        Arc::clone(&pty2),
        SessionStorage::new_with_base(state.storage.base_dir().clone()).unwrap(),
    )));
    let bus2 = EventBus::new(storage2.base_dir().clone());
    let db2 = Arc::new(crate::storage::ApplicationStateDb::open_in_memory().unwrap());
    let repo2 = Arc::new(crate::storage::QueueRepo::new(Arc::clone(&db2)));
    repo2.ensure_schema().unwrap();
    let qm2 = Arc::new(QueueManager::new(repo2, Arc::clone(&bus2)));
    let restarted = Arc::new(AppState::new(
        Arc::clone(&state.config),
        pty2,
        controller2,
        injection2,
        storage2,
        bus2,
        db2,
        qm2,
        None,
    ));
    restarted.load_persisted_frozen_queues();
    assert_eq!(restarted.frozen_queue_len(SESSION), 2);

    let incident = crate::session::tripwire::load(&dir)
        .unwrap()
        .incident
        .unwrap()
        .id;
    crate::http::handlers::tripwire::resolve_async(
        &restarted,
        SESSION,
        Some(&incident),
        crate::http::handlers::tripwire::TripwireDecision::Resume,
    )
    .await
    .unwrap();

    assert_eq!(restarted.frozen_queue_len(SESSION), 0);
    assert!(!dir.join(crate::http::state::FROZEN_QUEUE_FILE).exists());
    let worker_writes: String = restarted
        .pty_manager
        .read()
        .write_records_for_test(&worker)
        .unwrap()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(worker_writes.contains("persisted-first"), "{worker_writes}");
    let conv = restarted
        .storage
        .read_conversation(SESSION, &queen, None)
        .await
        .unwrap();
    assert_eq!(conv.len(), 1);
    assert_eq!(conv[0].content, "persisted-second");
}

#[tokio::test]
async fn review_r1_f4_frozen_queue_bounds_return_503_and_rejects_unknown_target() {
    let (temp, app, state) = setup_test_app();
    const SESSION: &str = "22486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker = format!("{SESSION}-worker-1");
    let missing = format!("{SESSION}-worker-99");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str()],
    );
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    crate::guard::frozen::freeze(
        &dir,
        &crate::guard::frozen::FreezeRecord {
            ts: "2026-12-02T20:00:00Z".into(),
            seat: worker.clone(),
            vendor: "codex".into(),
            tool: "Bash".into(),
            reason_code: "policy_denied".into(),
            rule_id: "guard_kill_switch".into(),
            input_summary: "shell command".into(),
        },
    )
    .unwrap();
    {
        let manager = state.pty_manager.read();
        let project_clone = project.clone();
        manager.set_session_projects(Arc::new(move |id| {
            (id == SESSION).then(|| project_clone.clone())
        }));
        manager.attach_managed_guard();
    }

    // Unknown target in frozen session is rejected with 404, not queued.
    let (missing_status, missing_body) = post_inject(
        app.clone(),
        &format!("/api/sessions/{SESSION}/inject"),
        json!({"target_agent_id":missing,"message":"nope"}),
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND, "{missing_body}");
    assert_eq!(state.frozen_queue_len(SESSION), 0);

    // Fill queue to MAX_FROZEN_QUEUE_ITEMS (200).
    for index in 0..crate::http::state::MAX_FROZEN_QUEUE_ITEMS {
        let outcome = state.try_enqueue_if_frozen(
            SESSION,
            crate::http::state::QueuedFrozenDelivery::OperatorInject {
                target_agent_id: worker.clone(),
                message: format!("msg-{index}"),
                submit: true,
            },
        );
        assert!(matches!(
            outcome,
            crate::http::state::FrozenEnqueueOutcome::Queued
        ));
    }
    let (overflow_status, overflow_body) = post_inject(
        app,
        &format!("/api/sessions/{SESSION}/inject"),
        json!({"target_agent_id":worker,"message":"overflow"}),
    )
    .await;
    assert_eq!(overflow_status, StatusCode::SERVICE_UNAVAILABLE, "{overflow_body}");
    assert_eq!(overflow_body["reason_code"], "hive_frozen_queue_full");
}

#[tokio::test]
async fn review_r1_f4_frozen_queue_stops_on_refreeze_and_requeues_on_delivery_failure() {
    let (temp, _app, state) = setup_test_app();
    const SESSION: &str = "33486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker = format!("{SESSION}-worker-1");
    let dead_worker = format!("{SESSION}-worker-2");
    let queen = format!("{SESSION}-queen");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), dead_worker.as_str(), queen.as_str()],
    );
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    let record = crate::guard::frozen::FreezeRecord {
        ts: "2026-12-02T20:00:00Z".into(),
        seat: worker.clone(),
        vendor: "codex".into(),
        tool: "Bash".into(),
        reason_code: "policy_denied".into(),
        rule_id: "guard_kill_switch".into(),
        input_summary: "shell command".into(),
    };
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    {
        let manager = state.pty_manager.read();
        manager
            .create_session(
                worker.clone(),
                AgentRole::Worker {
                    index: 1,
                    parent: Some(queen.clone()),
                },
                "claude",
                &[],
                None,
                80,
                24,
            )
            .unwrap();
        let project_clone = project.clone();
        manager.set_session_projects(Arc::new(move |id| {
            (id == SESSION).then(|| project_clone.clone())
        }));
        manager.attach_managed_guard();
    }

    let mut events = state.event_bus.subscribe_session(SESSION.to_owned());
    // Queue 3 items: 1st succeeds (worker alive), 2nd fails (dead_worker has no live PTY), 3rd conversation stays queued.
    for item in [
        crate::http::state::QueuedFrozenDelivery::OperatorInject {
            target_agent_id: worker.clone(),
            message: "item-1-ok".into(),
            submit: true,
        },
        crate::http::state::QueuedFrozenDelivery::OperatorInject {
            target_agent_id: dead_worker.clone(),
            message: "item-2-fails".into(),
            submit: true,
        },
        crate::http::state::QueuedFrozenDelivery::Conversation {
            agent_id: queen.clone(),
            from: worker.clone(),
            content: "item-3-after-fail".into(),
            authenticated_actor: None,
        },
    ] {
        assert!(matches!(
            state.try_enqueue_if_frozen(SESSION, item),
            crate::http::state::FrozenEnqueueOutcome::Queued
        ));
    }

    let incident = crate::session::tripwire::load(&dir)
        .unwrap()
        .incident
        .unwrap()
        .id;
    crate::http::handlers::tripwire::resolve_async(
        &state,
        SESSION,
        Some(&incident),
        crate::http::handlers::tripwire::TripwireDecision::Resume,
    )
    .await
    .unwrap();

    // Item 1 delivered and committed; item 2 failed, re-queued at front; item 3 not delivered yet.
    assert_eq!(state.frozen_queue_len(SESSION), 2);
    assert!(dir.join(crate::http::state::FROZEN_QUEUE_FILE).is_file());
    let worker_writes: String = state
        .pty_manager
        .read()
        .write_records_for_test(&worker)
        .unwrap()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(worker_writes.contains("item-1-ok"), "{worker_writes}");
    assert!(state
        .storage
        .read_conversation(SESSION, &queen, None)
        .await
        .unwrap()
        .is_empty());

    // Failure emitted EventType::FrozenDeliveryFailed.
    let mut saw_failed_event = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), events.recv()).await
    {
        if ev.event_type == crate::domain::event::EventType::FrozenDeliveryFailed {
            saw_failed_event = true;
            assert_eq!(ev.payload["remaining_count"], 2);
            break;
        }
    }
    assert!(saw_failed_event, "expected FrozenDeliveryFailed event");

    // Re-freeze before a second drain -> nothing drains (including conversations).
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    crate::http::handlers::tripwire::drain_frozen_deliveries_async(&state, SESSION).await;
    assert_eq!(state.frozen_queue_len(SESSION), 2);
    assert!(state
        .storage
        .read_conversation(SESSION, &queen, None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn review_r1_f4_abort_and_stop_discard_queue_and_emit_event_and_refuse_post_abort_enqueue() {
    let (temp, app, state) = setup_test_app();
    state.set_registry(Arc::new(crate::actions::build_registry()));
    const SESSION: &str = "44486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker = format!("{SESSION}-worker-1");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str()],
    );
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    crate::guard::frozen::freeze(
        &dir,
        &crate::guard::frozen::FreezeRecord {
            ts: "2026-12-02T20:00:00Z".into(),
            seat: worker.clone(),
            vendor: "codex".into(),
            tool: "Bash".into(),
            reason_code: "policy_denied".into(),
            rule_id: "guard_kill_switch".into(),
            input_summary: "shell command".into(),
        },
    )
    .unwrap();
    {
        let manager = state.pty_manager.read();
        let project_clone = project.clone();
        manager.set_session_projects(Arc::new(move |id| {
            (id == SESSION).then(|| project_clone.clone())
        }));
        manager.attach_managed_guard();
    }

    let mut events = state.event_bus.subscribe_session(SESSION.to_owned());
    let (s1, _) = post_inject(
        app.clone(),
        &format!("/api/sessions/{SESSION}/inject"),
        json!({"target_agent_id":worker,"message":"before-abort"}),
    )
    .await;
    assert_eq!(s1, StatusCode::ACCEPTED);
    assert_eq!(state.frozen_queue_len(SESSION), 1);

    let incident = crate::session::tripwire::load(&dir)
        .unwrap()
        .incident
        .unwrap()
        .id;
    crate::http::handlers::tripwire::resolve_async(
        &state,
        SESSION,
        Some(&incident),
        crate::http::handlers::tripwire::TripwireDecision::Abort,
    )
    .await
    .unwrap();
    assert_eq!(state.frozen_queue_len(SESSION), 0);
    assert!(!dir.join(crate::http::state::FROZEN_QUEUE_FILE).exists());

    // Abort emitted FrozenQueueDiscarded with discarded_count == 1.
    let mut saw_discarded = false;
    while let Ok(Ok(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(50), events.recv()).await
    {
        if ev.event_type == crate::domain::event::EventType::FrozenQueueDiscarded {
            saw_discarded = true;
            assert_eq!(ev.payload["discarded_count"], 1);
            assert_eq!(ev.payload["reason"], "tripwire_abort");
            break;
        }
    }
    assert!(saw_discarded, "expected FrozenQueueDiscarded event on Abort");

    // Enqueue after Abort (while marker still exists for review) must be refused, NOT queued.
    let (post_abort_status, _) = post_inject(
        app,
        &format!("/api/sessions/{SESSION}/inject"),
        json!({"target_agent_id":worker,"message":"after-abort"}),
    )
    .await;
    assert_eq!(post_abort_status, StatusCode::CONFLICT);
    assert_eq!(state.frozen_queue_len(SESSION), 0);

    // Also verify session.stop via action registry discards queued items.
    const SESSION2: &str = "55486e5b-92d7-43b1-8afa-de00e80ca519";
    let worker2 = format!("{SESSION2}-worker-1");
    let dir2 = crate::session::tripwire::state_dir(&project, SESSION2);
    state.storage.create_session_dir(SESSION2).unwrap();
    state.session_controller.read().insert_test_session(
        crate::http::tests::make_test_session_with_agents(
            SESSION2,
            project.to_str().unwrap(),
            &[worker2.as_str()],
        ),
    );
    std::fs::create_dir_all(&dir2).unwrap();
    crate::guard::frozen::freeze(
        &dir2,
        &crate::guard::frozen::FreezeRecord {
            ts: "2026-12-02T20:00:00Z".into(),
            seat: worker2.clone(),
            vendor: "codex".into(),
            tool: "Bash".into(),
            reason_code: "policy_denied".into(),
            rule_id: "guard_kill_switch".into(),
            input_summary: "shell command".into(),
        },
    )
    .unwrap();
    assert!(matches!(
        state.try_enqueue_if_frozen(
            SESSION2,
            crate::http::state::QueuedFrozenDelivery::OperatorInject {
                target_agent_id: worker2,
                message: "queued-before-stop".into(),
                submit: true,
            }
        ),
        crate::http::state::FrozenEnqueueOutcome::Queued
    ));
    let ctx = crate::actions::ActionContext::new(
        crate::actions::Caller::Frontend,
        Arc::clone(&state),
    );
    state
        .registry()
        .dispatch("session.stop", &ctx, json!({ "id": SESSION2 }))
        .await
        .unwrap();
    assert_eq!(state.frozen_queue_len(SESSION2), 0);
    assert!(!dir2.join(crate::http::state::FROZEN_QUEUE_FILE).exists());
}

/// #522 F4 fix-confirm: the drain peeks rather than pops, and every write runs
/// under the queue lock after a final check, tied to the queue generation. A
/// re-freeze or a discard before the write stops delivery; Abort/Clear cannot
/// run during a write; a stale commit never consumes an item queued after a
/// discard, even one with identical content.
#[tokio::test(flavor = "multi_thread")]
async fn review_fc_f4_refreeze_or_discard_mid_delivery_blocks_the_write() {
    let (temp, _app, state) = setup_test_app();
    const SESSION: &str = "5d1f3a2b-7c4e-4b6a-9e2d-0f1a2b3c4d5e";
    let worker = format!("{SESSION}-worker-1");
    let queen = format!("{SESSION}-queen");
    let project = temp.path().to_path_buf();
    let dir = crate::session::tripwire::state_dir(&project, SESSION);
    state.storage.create_session_dir(SESSION).unwrap();
    let session = crate::http::tests::make_test_session_with_agents(
        SESSION,
        project.to_str().unwrap(),
        &[worker.as_str(), queen.as_str()],
    );
    state.session_controller.read().insert_test_session(session);
    std::fs::create_dir_all(&dir).unwrap();
    let record = crate::guard::frozen::FreezeRecord {
        ts: "2026-12-02T20:00:00Z".into(),
        seat: worker.clone(),
        vendor: "codex".into(),
        tool: "Bash".into(),
        reason_code: "policy_denied".into(),
        rule_id: "guard_kill_switch".into(),
        input_summary: "shell command".into(),
    };
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    let inject = crate::http::state::QueuedFrozenDelivery::OperatorInject {
        target_agent_id: worker.clone(),
        message: "same".into(),
        submit: true,
    };
    for _ in 0..2 {
        assert!(matches!(
            state.try_enqueue_if_frozen(SESSION, inject.clone()),
            crate::http::state::FrozenEnqueueOutcome::Queued
        ));
    }

    // Frozen: nothing to drain.
    assert!(state.peek_next_frozen_delivery_if_unfrozen(SESSION).is_none());

    // Resume: peek returns the front but leaves it queued and counted.
    crate::guard::frozen::clear(&dir).unwrap();
    let (generation, peeked) = state.peek_next_frozen_delivery_if_unfrozen(SESSION).unwrap();
    assert_eq!(state.frozen_queue_len(SESSION), 2);

    // The write runs while the queue lock is held, so Abort/Clear/stop (which
    // take the same lock) cannot run during it.
    let lock = state.frozen_session_lock(SESSION);
    assert_eq!(
        state.with_frozen_delivery_gate(SESSION, generation, || lock.try_lock().is_none()),
        Some(true)
    );

    // Re-freeze before the write: the gate refuses and nothing is consumed.
    crate::guard::frozen::freeze(&dir, &record).unwrap();
    assert!(state.with_frozen_delivery_gate(SESSION, generation, || ()).is_none());
    assert_eq!(
        crate::http::handlers::inject::execute_queued_injection(&state, SESSION, generation, &peeked)
            .await,
        Ok(false)
    );
    assert_eq!(state.frozen_queue_len(SESSION), 2);

    // A gated conversation write that the gate declines writes nothing.
    let declined: crate::storage::ConversationWriteGate = Box::new(|_write| Ok(false));
    assert!(state
        .storage
        .append_conversation_message_from_gated(SESSION, &queen, &worker, "never", None, declined)
        .await
        .unwrap()
        .is_none());

    // Discard (Abort/Clear) while in flight, then an identical item is queued.
    // The old generation can neither write nor consume the new item.
    state.discard_frozen_deliveries(SESSION, None, "test_abort");
    assert_eq!(state.frozen_queue_len(SESSION), 0);
    assert!(matches!(
        state.try_enqueue_if_frozen(SESSION, inject.clone()),
        crate::http::state::FrozenEnqueueOutcome::Queued
    ));
    crate::guard::frozen::clear(&dir).unwrap();
    assert!(state.with_frozen_delivery_gate(SESSION, generation, || ()).is_none());
    state.commit_frozen_delivery(SESSION, generation);
    assert_eq!(state.frozen_queue_len(SESSION), 1);

    // The new generation can.
    let (fresh, _) = state.peek_next_frozen_delivery_if_unfrozen(SESSION).unwrap();
    assert_ne!(fresh, generation);
    assert_eq!(state.with_frozen_delivery_gate(SESSION, fresh, || 7), Some(7));
    state.commit_frozen_delivery(SESSION, fresh);
    assert_eq!(state.frozen_queue_len(SESSION), 0);
}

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
    state.session_controller.read().insert_test_session(
        crate::http::tests::make_test_session_with_agents(
            SESSION,
            project.to_str().unwrap(),
            &[worker.as_str(), queen.as_str()],
        ),
    );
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
    state.session_controller.read().insert_test_session(
        crate::http::tests::make_test_session_with_agents(
            SESSION,
            project.to_str().unwrap(),
            &[worker.as_str(), queen.as_str()],
        ),
    );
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

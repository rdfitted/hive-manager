#[tokio::test]
async fn review_round_two_frozen_injection_returns_conflict_without_a_record() {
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
    std::fs::write(dir.join(crate::guard::frozen::FLAG_FILE), b"{}").unwrap();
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
    for (path, body) in [
        (
            "inject".to_owned(),
            json!({"target_agent_id":worker,"message":"operator"}),
        ),
        (
            "inject/queen".to_owned(),
            json!({"queen_id":queen,"target_worker_id":worker,"message":"queen"}),
        ),
        (
            "inject/evaluator".to_owned(),
            json!({"evaluator_id":evaluator,"target_agent_id":queen,"message":"evaluator"}),
        ),
        (
            format!("agents/{worker}/input"),
            json!({"input":"operator"}),
        ),
    ] {
        let (status, response) = post_inject(
            app.clone(),
            &format!("/api/sessions/{SESSION}/{path}"),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}: {response}");
        assert!(response["error"]
            .as_str()
            .unwrap()
            .starts_with("hive_frozen:"));
        assert_eq!(response["reason_code"], "hive_frozen");
        assert!(state
            .storage
            .read_coordination_log(SESSION, None)
            .unwrap()
            .is_empty());
    }
    let (cross_status, cross_body) = post_inject(
        app,
        &format!("/api/sessions/{SESSION_ID}/inject"),
        json!({"target_agent_id":worker,"message":"cross-session"}),
    )
    .await;
    assert_eq!(cross_status, StatusCode::CONFLICT, "{cross_body}");
    assert!(state
        .storage
        .read_coordination_log(SESSION_ID, None)
        .unwrap()
        .is_empty());
    let denied =
        state
            .injection_manager
            .read()
            .queen_switch_branch(SESSION, &queen, &[], "fixture");
    assert!(denied.unwrap_err().to_string().starts_with("hive_frozen:"));
    assert!(state
        .storage
        .read_coordination_log(SESSION, None)
        .unwrap()
        .is_empty());
    let manager = state.pty_manager.read();
    assert!(manager.write_records_for_test(&worker).unwrap().is_empty());
    assert!(manager.write_records_for_test(&queen).unwrap().is_empty());
}

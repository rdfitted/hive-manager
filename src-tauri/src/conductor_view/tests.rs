use chrono::Duration;
use serde_json::json;

use crate::claims::{ClaimState, RegisterClaim, UpdateClaim};
use crate::repo_identity::fixture_git;

use super::*;

fn fixture_session(id: &str, path: &Path, state: &str, activity: DateTime<Utc>) -> PersistedSession {
    serde_json::from_value(json!({
        "id": id,
        "session_type": {"Hive":{"worker_count":1}},
        "created_at": activity,
        "last_activity_at": activity,
        "project_path": path,
        "agents": [],
        "state": state,
    })).unwrap()
}

#[tokio::test]
async fn view_includes_linked_worktrees_excludes_other_repo_and_does_not_write() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main");
    let linked = dir.path().join("linked");
    let other = dir.path().join("other");
    std::fs::create_dir(&main).unwrap();
    std::fs::create_dir(&other).unwrap();
    fixture_git(&main, &["init"]);
    fixture_git(&main, &["-c", "user.name=Conductor", "-c", "user.email=conductor@example.invalid", "commit", "--allow-empty", "-m", "fixture"]);
    fixture_git(&main, &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    fixture_git(&other, &["init"]);
    let repo = claims::repo_key(&main).unwrap();
    assert_eq!(repo, claims::repo_key(&linked).unwrap());
    assert_ne!(repo, claims::repo_key(&other).unwrap());

    let storage = Arc::new(SessionStorage::new_with_base(dir.path().join("app")).unwrap());
    let activity = Utc::now() - Duration::hours(1);
    for (id, path) in [("session-main", &main), ("session-linked", &linked), ("session-other", &other)] {
        storage.create_session_dir(id).unwrap();
        storage.save_session(&fixture_session(id, path, "Completed", activity)).unwrap();
    }
    for line in ["first", "latest"] {
        storage.append_conversation_message("session-main", "shared", "queen", line).await.unwrap();
    }
    let claims = ClaimsStore::new(storage.base_dir());
    let claim = claims.register(&repo, RegisterClaim {
        session_id: "session-linked".to_owned(),
        principal_id: "session-linked-worker-1".to_owned(),
        node_ids: vec!["verify".to_owned()],
        path_globs: vec![],
    }).unwrap().claim;
    let commit = "a".repeat(40);
    claims.update(&repo, claim.id, UpdateClaim {
        state: Some(ClaimState::Landed),
        landing_commit: Some(commit.clone()),
        ..UpdateClaim::default()
    }).unwrap();

    let session_path = storage.session_dir("session-main").join("session.json");
    let before = std::fs::read(&session_path).unwrap();
    let result = list_hives(storage, Vec::new(), repo, 1).await.unwrap();
    assert_eq!(result.iter().map(|hive| hive.session_id.as_str()).collect::<Vec<_>>(), ["session-main", "session-linked"]);
    assert_eq!(result[0].shared_tail.len(), 1);
    assert_eq!(result[0].shared_tail[0].content, "latest");
    assert_eq!(result[0].last_activity_at, result[0].shared_tail[0].timestamp);
    assert_eq!(result[1].claims[0].id, claim.id);
    assert_eq!(result[1].landed_commits, [commit]);
    assert_eq!(std::fs::read(session_path).unwrap(), before);
}

#[test]
fn reaper_only_reports_completed_idle_hives_and_their_memory_evidence() {
    let now = Utc::now();
    let old = now - Duration::hours(1);
    let mut unmeasurable = from_persisted(fixture_session(
        "completed-idle-unmeasurable",
        Path::new("repo"),
        "Completed",
        old,
    ));
    unmeasurable.agents.push(HiveAgent {
        id: "unmeasurable-seat".to_owned(),
        role: "Worker".to_owned(),
        status: None,
    });
    let hives = vec![
        from_persisted(fixture_session("running-stale", Path::new("repo"), "Running", old)),
        from_persisted(fixture_session("completed-recent", Path::new("repo"), "Completed", now)),
        from_persisted(fixture_session("completed-idle", Path::new("repo"), "Completed", old)),
        unmeasurable,
    ];
    let sample_time = now - Duration::seconds(1);
    let candidates = reaper::candidates(&hives, now, reaper::IDLE_THRESHOLD, |hive| {
        match hive.session_id.as_str() {
            "completed-idle" => Some(reaper::WorkingSetSample {
                bytes: 4096,
                sampled_at: sample_time,
            }),
            "completed-idle-unmeasurable" => None,
            other => panic!("unexpected reaper candidate {other}"),
        }
    });
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].session_id, "completed-idle");
    assert_eq!(candidates[0].working_set_bytes, Some(4096));
    assert_eq!(candidates[0].working_set_sampled_at, Some(sample_time));
    let unknown = serde_json::to_value(&candidates[1]).unwrap();
    assert_eq!(unknown["session_id"], "completed-idle-unmeasurable");
    assert_eq!(unknown.get("working_set_bytes"), Some(&serde_json::Value::Null));
    assert_eq!(unknown.get("working_set_sampled_at"), Some(&serde_json::Value::Null));
    assert_eq!(hives[2].state, "Completed");
}

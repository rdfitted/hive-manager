use std::sync::{mpsc, Arc, Barrier};
use std::time::Duration;

use super::*;

fn test_key() -> RepoKey {
    RepoKey::parse("a".repeat(64)).unwrap()
}

fn request(session: &str, pattern: &str) -> RegisterClaim {
    RegisterClaim {
        session_id: session.to_owned(),
        principal_id: format!("{session}-worker-1"),
        node_ids: vec![],
        path_globs: vec![pattern.to_owned()],
    }
}

#[test]
fn two_sessions_can_read_the_same_overlap_and_land_it() {
    let dir = tempfile::tempdir().unwrap();
    let key = test_key();
    let store = ClaimsStore::new(dir.path());
    let first = store.register(&key, request("session-a", "src/**")).unwrap();
    assert!(first.overlaps.is_empty());
    let second = store.register(&key, request("session-b", "src/a.rs")).unwrap();
    assert_eq!(second.overlaps.len(), 1);

    let snapshot = store.list(&key).unwrap();
    assert_eq!(snapshot.claims.len(), 2);
    for session in ["session-a", "session-b"] {
        let view = store.list(&key).unwrap().into_session(session);
        assert_eq!(view.claims.len(), 1);
        assert_eq!(view.overlaps[0].claim_ids, second.overlaps[0].claim_ids);
        assert!(view.overlaps[0].ended_at.is_none());
    }
    assert!(store.update(&key, second.claim.id, UpdateClaim::default()).unwrap().overlaps.is_empty());
    let change = store.update(&key, first.claim.id, UpdateClaim {
        state: Some(ClaimState::Landed),
        landing_commit: Some("a".repeat(40)),
        ..UpdateClaim::default()
    }).unwrap();
    assert_eq!(change.claim.state, ClaimState::Landed);
    assert!(store.list(&key).unwrap().overlaps[0].ended_at.is_some());
}

#[test]
fn disjoint_and_same_session_claims_do_not_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let key = test_key();
    let store = ClaimsStore::new(dir.path());
    store.register(&key, request("session-a", "src/a/**")).unwrap();
    store.register(&key, request("session-a", "src/a/file.rs")).unwrap();
    store.register(&key, request("session-b", "src/b/**")).unwrap();
    assert!(store.list(&key).unwrap().overlaps.is_empty());
}

#[test]
fn shared_node_id_creates_an_overlap_across_disjoint_paths() {
    let dir = tempfile::tempdir().unwrap();
    let key = test_key();
    let store = ClaimsStore::new(dir.path());
    let mut first = request("session-a", "src/a/**");
    first.node_ids.push("verify".to_owned());
    store.register(&key, first).unwrap();
    let mut second = request("session-b", "src/b/**");
    second.node_ids.push("verify".to_owned());
    assert_eq!(store.register(&key, second).unwrap().overlaps.len(), 1);
}

#[test]
fn concurrent_writers_share_the_same_lock_and_lose_no_claim() {
    let dir = tempfile::tempdir().unwrap();
    let key = test_key();
    let barrier = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        for session in ["session-a", "session-b"] {
            let barrier = barrier.clone();
            let key = &key;
            let root = dir.path();
            scope.spawn(move || {
                let store = ClaimsStore::new(root);
                barrier.wait();
                for file in 0..12 {
                    store.register(key, request(session, &format!("src/{file}.rs"))).unwrap();
                }
            });
        }
    });
    let snapshot = ClaimsStore::new(dir.path()).list(&key).unwrap();
    assert_eq!(snapshot.claims.len(), 24);
    assert_eq!(snapshot.overlaps.len(), 12);
}

#[test]
fn claims_reader_waits_for_the_writers_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let key = test_key();
    let store = ClaimsStore::new(dir.path());
    store.register(&key, request("session-a", "src/**")).unwrap();
    let (started, reader_started) = mpsc::channel();
    let (finished, reader_finished) = mpsc::channel();

    std::thread::scope(|scope| {
        store.write(&key, |snapshot| {
            let store = &store;
            let key = &key;
            scope.spawn(move || {
                started.send(()).unwrap();
                finished.send(store.list(key).unwrap()).unwrap();
            });

            reader_started.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(matches!(
                reader_finished.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let claim = &mut snapshot.claims[0];
            claim.state = ClaimState::Released;
            Ok(claim.clone())
        }).unwrap();

        let snapshot = reader_finished.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(snapshot.claims[0].state, ClaimState::Released);
    });
}

use super::*;

fn seat(instance_id: Uuid, working_set_bytes: Option<u64>) -> SeatSnapshot {
    SeatSnapshot {
        agent_id: "worker".into(),
        instance_id,
        spawned_at: Utc::now(),
        tree: Some(SeatTree::new(move || working_set_bytes)),
    }
}

fn scope() -> HashMap<String, Option<Scope>> {
    HashMap::from([("worker".into(), Some(Scope {
        session_id: "hive".into(),
        repo_key: Some("repo".into()),
    }))])
}

#[test]
fn a_replaced_generation_cannot_supply_the_current_seat_sample() {
    let original = Uuid::new_v4();
    let replacement = Uuid::new_v4();
    let scopes = scope();
    let mut rows = vec![
        measure(seat(original, Some(5000)), &scopes),
        measure(seat(replacement, Some(3000)), &scopes),
    ];
    retain_current(&mut rows, vec![seat(replacement, None)]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].instance_id, replacement);

    let samples = rows.into_iter().map(|row| (row.instance_id, row)).collect();
    assert!(sum_session(&samples, "hive", &[original], Utc::now()).is_none());
    assert_eq!(
        sum_session(&samples, "hive", &[replacement], Utc::now()).unwrap().working_set_bytes,
        3000,
    );
    assert!(sum_session(&samples, "different-hive", &[replacement], Utc::now()).is_none());
}

#[test]
fn missing_tree_data_is_null_and_prevents_a_partial_total() {
    let id = Uuid::new_v4();
    let row = measure(seat(id, None), &scope());
    let payload = serde_json::to_value(&row).unwrap();
    assert_eq!(payload.get("working_set_bytes"), Some(&serde_json::Value::Null));
    let known_id = Uuid::new_v4();
    let known = measure(seat(known_id, Some(123)), &scope());
    let samples = HashMap::from([(id, row), (known_id, known)]);
    assert!(sum_session(&samples, "hive", &[id, known_id], Utc::now()).is_none());
}

#[cfg(windows)]
#[test]
fn exited_windows_job_is_unknown_in_the_session_total() {
    use std::ffi::{OsStr, OsString};
    use std::io::Read;

    let fixture = tempfile::tempdir().unwrap();
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
    let executable = std::env::current_exe().unwrap();
    // An unmatched exact filter lets the fixture child exit successfully without running tests.
    let args = ["--exact", "__telemetry_exit_fixture__"].map(OsString::from);
    let mut running = crate::gate::runner::spawn(
        &executable,
        fixture.path(),
        &args,
        [(OsStr::new("SystemRoot"), system_root.as_os_str())],
    )
    .expect("spawn the windowless fixture in a job");
    let deadline = Instant::now() + Duration::from_secs(10);
    let exit = running.child.wait(Some(deadline)).unwrap();
    let mut stderr = Vec::new();
    running.stderr.read_to_end(&mut stderr).unwrap();
    assert_eq!(exit, 0, "{}", String::from_utf8_lossy(&stderr));

    let tree = running.child.fixture_tree();
    assert!(tree.is_empty().unwrap());
    assert_eq!(tree.working_set_bytes(), None);

    let observer = tree.working_set_observer().unwrap();
    let id = Uuid::new_v4();
    let mut snapshot = seat(id, None);
    snapshot.tree = Some(SeatTree::new(move || observer.working_set_bytes()));
    let sample = measure(snapshot, &scope());
    assert_eq!(sample.working_set_bytes, None);
    let samples = HashMap::from([(id, sample)]);
    assert!(sum_session(&samples, "hive", &[id], Utc::now()).is_none());
}

#[test]
fn stale_samples_and_duplicate_generation_ids_do_not_inflate_totals() {
    let id = Uuid::new_v4();
    let row = measure(seat(id, Some(123)), &scope());
    let observed_at = row.sampled_at;
    let samples = HashMap::from([(id, row)]);
    let sum = sum_session(&samples, "hive", &[id, id], observed_at).unwrap();
    assert_eq!(sum.working_set_bytes, 123);
    assert_eq!(sum.sampled_at, observed_at);
    assert!(sum_session(&samples, "hive", &[id], observed_at + chrono::Duration::seconds(11)).is_none());
}

#[test]
fn an_empty_roster_does_not_produce_a_replacement_snapshot() {
    let manager = RwLock::new(PtyManager::new());
    assert!(capture(&manager).is_none());
}

#[test]
fn a_contended_manager_is_skipped_without_waiting() {
    let manager = Arc::new(RwLock::new(PtyManager::new()));
    let mutation = manager.write();
    let other = Arc::clone(&manager);
    let (sent, received) = std::sync::mpsc::channel();
    let sampler = std::thread::spawn(move || sent.send(capture(&other).is_none()).unwrap());
    let skipped = received.recv_timeout(Duration::from_secs(2));
    drop(mutation);
    sampler.join().unwrap();
    assert_eq!(skipped, Ok(true));
}

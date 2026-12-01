use super::*;
use crate::telemetry::{CommandSummary, GateMetric, SeatMetric};
use std::path::Path;
use uuid::Uuid;

fn gate(id: u128, phase: GatePhase, class: GateClass, repo: &str) -> GateRow {
    GateRow {
        run_id: Uuid::from_u128(id),
        phase,
        recorded_at: DateTime::from_timestamp(id as i64, 0).unwrap(),
        class,
        slot: Some(0),
        command_summary: CommandSummary::from_executable(Path::new("fixture.exe"), &[]),
        repo_key: Some(repo.to_owned()),
        session_id: None,
        agent_id: None,
        wait_ms: 5,
        duration_ms: Some(id as u64 * 10),
        exit_code: Some(0),
        job_peak_commit_bytes: Some(id as u64 * 100),
        metric: GateMetric::PeakJobMemory,
    }
}

#[test]
fn gate_append_preserves_existing_bytes_and_skips_interrupted_tail() {
    let fixture = tempfile::tempdir().unwrap();
    let store = TelemetryStore::new(fixture.path().to_owned());
    let first = gate(1, GatePhase::Acquired, GateClass::Heavy, "repo");
    let second = gate(2, GatePhase::Released, GateClass::Heavy, "repo");
    store.write_gate(&first).unwrap();
    let path = store.segment(GATES, 0);
    let original = fs::read(&path).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"interrupted\"")
        .unwrap();
    store.write_gate(&second).unwrap();
    assert!(fs::read(&path).unwrap().starts_with(&original));
    assert_eq!(store.gates(GateQuery::default()).unwrap().rows, [first, second]);
}

#[test]
fn rotates_bounded_archives_and_reads_oldest_first() {
    let fixture = tempfile::tempdir().unwrap();
    let mut store = TelemetryStore::new(fixture.path().to_owned());
    let rows: Vec<_> = (1..=6)
        .map(|id| gate(id, GatePhase::RunCompleted, GateClass::Heavy, "repo"))
        .collect();
    store.segment_bytes = (serde_json::to_vec(&rows[0]).unwrap().len() + 1) as u64;
    for row in &rows {
        store.write_gate(row).unwrap();
    }
    assert_eq!(store.gates(GateQuery::default()).unwrap().rows, rows[1..]);
    for index in 0..=ARCHIVES {
        assert_eq!(
            fs::metadata(store.segment(GATES, index)).unwrap().len(),
            store.segment_bytes,
        );
    }
    assert!(!store.segment(GATES, ARCHIVES + 1).exists());
}

#[test]
fn filters_and_summarizes_only_matching_completions() {
    let fixture = tempfile::tempdir().unwrap();
    let store = TelemetryStore::new(fixture.path().to_owned());
    for (id, phase, class, repo) in [
        (1, GatePhase::RunCompleted, GateClass::Heavy, "wanted"),
        (2, GatePhase::RunCompleted, GateClass::Heavy, "wanted"),
        (3, GatePhase::RunCompleted, GateClass::Heavy, "wanted"),
        (4, GatePhase::Released, GateClass::Heavy, "wanted"),
        (5, GatePhase::RunCompleted, GateClass::Medium, "wanted"),
        (6, GatePhase::RunCompleted, GateClass::Heavy, "other"),
    ] {
        store.write_gate(&gate(id, phase, class, repo)).unwrap();
    }
    let response = store.gates(GateQuery {
        repo: Some("wanted".into()),
        class: Some(GateClass::Heavy),
        since: DateTime::from_timestamp(2, 0),
    }).unwrap();
    assert_eq!(response.rows.iter().map(|row| row.run_id.as_u128()).collect::<Vec<_>>(), [2, 3, 4]);
    assert_eq!(response.summary.len(), 1);
    assert_eq!(response.summary[0].p50_duration_ms, Some(20));
    assert_eq!(response.summary[0].p95_duration_ms, Some(30));
    assert_eq!(response.summary[0].job_peak_commit_bytes, Some(300));
}

#[test]
fn instances_filter_by_repo_and_since_without_replacing_unknown_values() {
    let fixture = tempfile::tempdir().unwrap();
    let store = TelemetryStore::new(fixture.path().to_owned());
    let mut row = SeatSample {
        sampled_at: DateTime::from_timestamp(1, 0).unwrap(),
        repo_key: Some("wanted".into()),
        session_id: Some("hive".into()),
        agent_id: "worker".into(),
        instance_id: Uuid::new_v4(),
        spawned_at: DateTime::from_timestamp(0, 0).unwrap(),
        working_set_bytes: Some(10),
        metric: SeatMetric::JobWorkingSet,
    };
    store.write_seat(&row).unwrap();
    row.sampled_at = DateTime::from_timestamp(2, 0).unwrap();
    row.working_set_bytes = None;
    store.write_seat(&row).unwrap();
    let mut unrelated = row.clone();
    unrelated.repo_key = Some("other".into());
    store.write_seat(&unrelated).unwrap();

    let found = store.instances(InstanceQuery {
        repo: Some("wanted".into()),
        since: Some(row.sampled_at),
    }).unwrap();
    assert_eq!(found, [row]);
}

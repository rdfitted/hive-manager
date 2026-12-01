use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateClass {
    Heavy,
    Medium,
    Free,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePhase {
    Acquired,
    RunCompleted,
    Released,
    AcquireFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateMetric {
    PeakJobMemory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatMetric {
    JobWorkingSet,
}

/// A diagnostic label derived from the executable name, without arguments or output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CommandSummary(String);

impl CommandSummary {
    pub fn from_executable(executable: &Path, secrets: &[&str]) -> Self {
        let Some(name) = executable.file_name() else {
            return Self("unknown command".into());
        };
        let redacted = crate::guard::redact::redact(&name.to_string_lossy(), secrets);
        Self(redacted.replace(char::is_control, " "))
    }
}

/// A single observation in a gate lifecycle. Rows from the same attempt share a run ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRow {
    #[serde(with = "uuid_string")]
    pub run_id: Uuid,
    pub phase: GatePhase,
    pub recorded_at: DateTime<Utc>,
    pub class: GateClass,
    pub slot: Option<u32>,
    pub command_summary: CommandSummary,
    pub repo_key: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub wait_ms: u64,
    pub duration_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub job_peak_commit_bytes: Option<u64>,
    pub metric: GateMetric,
}

/// A point-in-time reading attributed to a single runtime generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatSample {
    pub sampled_at: DateTime<Utc>,
    pub repo_key: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: String,
    #[serde(with = "uuid_string")]
    pub instance_id: Uuid,
    pub spawned_at: DateTime<Utc>,
    pub working_set_bytes: Option<u64>,
    pub metric: SeatMetric,
}

// Keep the persisted IDs as UUID strings without changing the crate feature set.
mod uuid_string {
    use super::*;

    pub fn serialize<S: serde::Serializer>(id: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(id)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
        let value = String::deserialize(deserializer)?;
        Uuid::parse_str(&value).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn gate_row_serializes_the_redacted_summary_and_unknown_peak() {
        let row = GateRow {
            run_id: Uuid::nil(),
            phase: GatePhase::RunCompleted,
            recorded_at: "2026-12-01T00:00:00Z".parse().unwrap(),
            class: GateClass::Free,
            slot: None,
            command_summary: CommandSummary::from_executable(
                Path::new("omitted-parent/fixture-secret.exe"),
                &["fixture-secret"],
            ),
            repo_key: None,
            session_id: None,
            agent_id: None,
            wait_ms: 0,
            duration_ms: Some(123),
            exit_code: Some(0),
            job_peak_commit_bytes: None,
            metric: GateMetric::PeakJobMemory,
        };
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["run_id"], json!(row.run_id.to_string()));
        assert_eq!(value["phase"], json!("run_completed"));
        assert_eq!(value["class"], json!("free"));
        assert_eq!(value["command_summary"], json!("[REDACTED].exe"));
        assert_eq!(value.get("slot"), Some(&Value::Null));
        assert_eq!(value.get("job_peak_commit_bytes"), Some(&Value::Null));
        assert_eq!(value["metric"], json!("peak_job_memory"));
        assert_eq!(serde_json::from_value::<GateRow>(value).unwrap(), row);
    }

    #[test]
    fn seat_sample_round_trips_the_generation_and_unknown_working_set() {
        let row = SeatSample {
            sampled_at: "2026-12-01T00:00:01Z".parse().unwrap(),
            repo_key: None,
            session_id: Some("session".into()),
            agent_id: "worker".into(),
            instance_id: Uuid::new_v4(),
            spawned_at: "2026-12-01T00:00:00Z".parse().unwrap(),
            working_set_bytes: None,
            metric: SeatMetric::JobWorkingSet,
        };
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["instance_id"], json!(row.instance_id.to_string()));
        assert_eq!(value.get("working_set_bytes"), Some(&Value::Null));
        assert_eq!(value["metric"], json!("job_working_set"));
        assert_eq!(serde_json::from_value::<SeatSample>(value).unwrap(), row);
    }
}

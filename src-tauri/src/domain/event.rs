use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Event {
    pub id: String,
    pub session_id: String,
    pub cell_id: Option<String>,
    pub agent_id: Option<String>,
    pub event_type: EventType,
    pub timestamp: DateTime<Utc>,
    pub payload: serde_json::Value,
    pub severity: Severity,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    SessionCreated,
    SessionStatusChanged,
    CellCreated,
    CellStatusChanged,
    ConversationMessage,
    WorkspaceCreated,
    AgentLaunched,
    AgentCompleted,
    AgentStopped,
    AgentWaitingInput,
    /// A wait reported by `AgentWaitingInput` ended (a folder-trust prompt went away).
    AgentInputResolved,
    AgentFailed,
    ArtifactUpdated,
    ResolverSelectedCandidate,
    // Durable run-queue lifecycle (#126).
    WorkerQueued,
    WorkerClaimed,
    WorkerClaimFailed,
    WorkerReclaimed,
    WorkerFinalized,
    WorkNodeCompleted,
    /// Two live claims from different sessions intersect (#487 lane D). Reported, never blocked.
    #[serde(rename = "claims.overlap")]
    ClaimsOverlap,
    /// A fresh memory sample fell below the machine reserve and a spawn was refused (#487 lane A).
    #[serde(rename = "machine.low_memory")]
    MachineLowMemory,
    /// Queued frozen-session messages were discarded on Abort/Clear/Stop/Close/Delete (#522 F4).
    #[serde(rename = "tripwire.frozen_queue_discarded")]
    FrozenQueueDiscarded,
    /// Draining a queued frozen-session message failed and was re-queued (#522 F4).
    #[serde(rename = "tripwire.frozen_delivery_failed")]
    FrozenDeliveryFailed,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

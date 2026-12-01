use axum::Json;

use crate::http::error::ApiError;
use crate::machine::{self, profile::EffectiveProfile, MachineStatus};

pub async fn profile() -> Json<&'static EffectiveProfile> {
    Json(machine::effective_profile())
}

pub async fn status() -> Result<Json<MachineStatus>, ApiError> {
    tokio::task::spawn_blocking(machine::status)
        .await
        .map(Json)
        .map_err(|error| {
            tracing::warn!(%error, "machine status task failed");
            ApiError::internal("machine status unavailable")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_and_status_expose_unknown_without_a_runtime_monitor() {
        let Json(profile) = profile().await;
        let profile = serde_json::to_value(profile).unwrap();
        assert_eq!(profile["reserve_bytes"]["source"], "default");
        assert_eq!(profile["heavy_slots"]["value"], 1);
        assert!(profile.get("rejections").is_none());

        let Ok(Json(status)) = status().await else {
            panic!("machine status handler failed");
        };
        let status = serde_json::to_value(status).unwrap();
        assert_eq!(status["sample"], "unknown");
        assert!(status["available_bytes"].is_null());
        assert!(status["gate_occupancy"].is_null());
        assert_eq!(status["instance_count"], 0);
        assert_eq!(status["reserve"], profile["reserve_bytes"]["value"]);
    }
}

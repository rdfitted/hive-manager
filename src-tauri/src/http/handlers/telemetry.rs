use axum::{extract::Query, Json};
use std::io;

use crate::http::error::ApiError;
use crate::telemetry::store::{GateQuery, GatesResponse, InstanceQuery, TelemetryStore};
use crate::telemetry::SeatSample;

pub(crate) async fn gates(
    Query(filter): Query<GateQuery>,
) -> Result<Json<GatesResponse>, ApiError> {
    read(move || TelemetryStore::roaming()?.gates(filter)).await
}

pub(crate) async fn instances(
    Query(filter): Query<InstanceQuery>,
) -> Result<Json<Vec<SeatSample>>, ApiError> {
    read(move || TelemetryStore::roaming()?.instances(filter)).await
}

async fn read<T: Send + 'static>(
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<Json<T>, ApiError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(read_error)?
        .map(Json)
        .map_err(read_error)
}

fn read_error(error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(%error, "telemetry read failed");
    ApiError::internal("telemetry unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Uri;

    #[tokio::test]
    async fn gate_query_returns_rows_and_summary_without_creating_a_store() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("missing");
        let store = TelemetryStore::new(root.clone());
        let uri: Uri = "/api/telemetry/gates?repo=example&class=heavy&since=2026-12-01T00%3A00%3A00Z"
            .parse()
            .unwrap();
        let Query(query) = Query::<GateQuery>::try_from_uri(&uri).unwrap();
        assert_eq!(query.class, Some(crate::telemetry::GateClass::Heavy));
        assert!(query.since.is_some());

        let Ok(Json(response)) = read(move || store.gates(query)).await else {
            panic!("fixture read failed");
        };
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value, serde_json::json!({"rows": [], "summary": []}));
        assert!(!root.exists());
    }
}

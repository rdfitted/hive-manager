//! Gate and seat telemetry.

pub mod schema;
mod seats;
pub(crate) mod store;

pub use schema::{CommandSummary, GateClass, GateMetric, GatePhase, GateRow, SeatMetric, SeatSample};
pub(crate) use seats::{session_working_set, watch_seats, SeatSnapshot, SeatTree, SessionWorkingSet};

pub fn gate_record(row: GateRow) -> std::io::Result<()> {
    store::TelemetryStore::roaming()?.write_gate(&row)
}

pub fn seat_sample(row: SeatSample) -> std::io::Result<()> {
    store::TelemetryStore::roaming()?.write_seat(&row)
}

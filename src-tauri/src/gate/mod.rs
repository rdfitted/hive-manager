//! Machine-wide gate execution.

mod argv;
mod cli;
pub mod runner;
mod slots;
#[cfg(test)]
mod tests;

pub(crate) use argv::parse_run_args;
pub use slots::{occupancy, GateOccupancy};

pub(crate) fn run_cli(args: &[std::ffi::OsString]) -> i32 {
    cli::run_with(
        args,
        cli::load_slots,
        |row| {
            #[cfg(not(test))]
            if let Err(error) = crate::telemetry::gate_record(row) {
                tracing::warn!(%error, "could not record gate telemetry");
            }
            #[cfg(test)]
            let _ = row;
        },
        crate::transport::process::ProcessTree::peak_job_commit_bytes,
    )
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::Serialize;
use thiserror::Error;

use super::sampler::{self, Sample};

static UNKNOWN_ADMISSIONS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error, Serialize)]
#[error("machine.low_memory: {available_bytes} bytes available, below the {reserve_bytes} byte reserve")]
pub struct LowMemory {
    pub available_bytes: u64,
    pub reserve_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionDecision {
    Admit,
    AdmitUnknown,
    Refuse(LowMemory),
}

/// Evaluate the cached sample and record an admission when usable data is missing.
pub fn check() -> AdmissionDecision {
    let (sample, reserve) = super::cached_admission_inputs();
    decide(sample, Instant::now(), reserve, &UNKNOWN_ADMISSIONS)
}

pub(super) fn unknown_admissions() -> u64 {
    UNKNOWN_ADMISSIONS.load(Ordering::Relaxed)
}

fn decide(
    sample: Option<Sample>,
    now: Instant,
    reserve: u64,
    unknown_admissions: &AtomicU64,
) -> AdmissionDecision {
    let (state, available) = sampler::snapshot(sample, now);
    match available {
        Some(available_bytes) if available_bytes < reserve => {
            AdmissionDecision::Refuse(LowMemory {
                available_bytes,
                reserve_bytes: reserve,
            })
        }
        Some(_) => AdmissionDecision::Admit,
        None => {
            unknown_admissions.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(sample = ?state, "admitting spawn without a fresh machine memory sample");
            AdmissionDecision::AdmitUnknown
        }
    }
}

pub(crate) fn check_spawn(
    agent_id: &str,
    app: Option<&crate::tauri_shim::AppHandle>,
) -> Result<(), LowMemory> {
    enforce(check(), |error| super::emit_low_memory(agent_id, error, app))
}

fn enforce(
    decision: AdmissionDecision,
    emit: impl FnOnce(LowMemory),
) -> Result<(), LowMemory> {
    if let AdmissionDecision::Refuse(error) = decision {
        emit(error);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;
    use tracing_subscriber::{layer::Context, prelude::*, Layer};

    struct WarningCounter(Arc<AtomicU64>);

    impl<S: tracing::Subscriber> Layer<S> for WarningCounter {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() == tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn fresh_below_reserve_refuses_and_emits() {
        let now = Instant::now();
        let counter = AtomicU64::new(0);
        let decision = decide(Some(Sample { available_bytes: 99, observed_at: now }), now, 100, &counter);
        let mut emitted = None;
        let error = enforce(decision, |error| emitted = Some(error)).unwrap_err();
        assert_eq!(error, LowMemory { available_bytes: 99, reserve_bytes: 100 });
        assert_eq!(emitted, Some(error));
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn fresh_at_and_above_reserve_admit() {
        let now = Instant::now();
        let counter = AtomicU64::new(0);
        for available_bytes in [100, 101] {
            let sample = Sample { available_bytes, observed_at: now };
            let decision = decide(Some(sample), now, 100, &counter);
            assert_eq!(decision, AdmissionDecision::Admit);
            assert!(enforce(decision, |_| panic!("emitted a low-memory event")).is_ok());
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn stale_and_missing_samples_admit_warn_and_count() {
        let now = Instant::now();
        let stale = Sample { available_bytes: 0, observed_at: now - Duration::from_secs(6) };
        let counter = AtomicU64::new(0);
        let warnings = Arc::new(AtomicU64::new(0));
        let subscriber = tracing_subscriber::registry().with(WarningCounter(Arc::clone(&warnings)));
        tracing::subscriber::with_default(subscriber, || {
            for sample in [Some(stale), None] {
                let decision = decide(sample, now, 100, &counter);
                assert_eq!(decision, AdmissionDecision::AdmitUnknown);
                assert!(enforce(decision, |_| panic!("emitted a low-memory event")).is_ok());
            }
        });
        assert_eq!(warnings.load(Ordering::Relaxed), 2);
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }
}

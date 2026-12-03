use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::Serialize;

use super::profile::ProfileSource;
use super::sampler::{self, Sample};

static UNKNOWN_ADMISSIONS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReserveInput {
    pub reserve_bytes: u64,
    pub source: ProfileSource,
    pub profile_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LowMemory {
    pub available_bytes: u64,
    pub reserve_bytes: u64,
    pub reserve_source: ProfileSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<PathBuf>,
}

impl fmt::Display for LowMemory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = match self.reserve_source {
            ProfileSource::Default => "default max(4 GiB, RAM/10)",
            ProfileSource::File => "profile override",
            ProfileSource::RejectedFile => {
                "default max(4 GiB, RAM/10) (machine-profile.toml override rejected)"
            }
        };
        match self.profile_path.as_deref() {
            Some(path) => write!(
                formatter,
                "machine.low_memory: {} bytes available, below the {} byte reserve (source: {source}; override `reserve_bytes` in {})",
                self.available_bytes,
                self.reserve_bytes,
                path.display(),
            ),
            None => write!(
                formatter,
                "machine.low_memory: {} bytes available, below the {} byte reserve (source: {source}; override `reserve_bytes` in machine-profile.toml)",
                self.available_bytes,
                self.reserve_bytes,
            ),
        }
    }
}

impl std::error::Error for LowMemory {}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    reserve: ReserveInput,
    unknown_admissions: &AtomicU64,
) -> AdmissionDecision {
    let (state, available) = sampler::snapshot(sample, now);
    match available {
        Some(available_bytes) if available_bytes < reserve.reserve_bytes => {
            AdmissionDecision::Refuse(LowMemory {
                available_bytes,
                reserve_bytes: reserve.reserve_bytes,
                reserve_source: reserve.source,
                profile_path: reserve.profile_path,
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
        emit(error.clone());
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

    fn fixture_reserve(reserve_bytes: u64, source: ProfileSource, path: Option<&str>) -> ReserveInput {
        ReserveInput {
            reserve_bytes,
            source,
            profile_path: path.map(PathBuf::from),
        }
    }

    #[test]
    fn fresh_below_reserve_refuses_and_emits() {
        let now = Instant::now();
        let counter = AtomicU64::new(0);
        let profile_path = PathBuf::from(r"C:\fixture\hive-manager\machine-profile.toml");
        let decision = decide(
            Some(Sample { available_bytes: 99, observed_at: now }),
            now,
            ReserveInput {
                reserve_bytes: 100,
                source: ProfileSource::Default,
                profile_path: Some(profile_path.clone()),
            },
            &counter,
        );
        let mut emitted = None;
        let error = enforce(decision, |error| emitted = Some(error)).unwrap_err();
        assert_eq!(
            error,
            LowMemory {
                available_bytes: 99,
                reserve_bytes: 100,
                reserve_source: ProfileSource::Default,
                profile_path: Some(profile_path),
            }
        );
        assert_eq!(emitted, Some(error));
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn low_memory_message_names_prefix_reserve_source_and_override_path() {
        let now = Instant::now();
        let counter = AtomicU64::new(0);
        let fixture_path = r"C:\fixture\hive-manager\machine-profile.toml";

        let default_decision = decide(
            Some(Sample { available_bytes: 2_000, observed_at: now }),
            now,
            fixture_reserve(4_000, ProfileSource::Default, Some(fixture_path)),
            &counter,
        );
        let default_message = enforce(default_decision, |_| {}).unwrap_err().to_string();
        assert!(default_message.starts_with("machine.low_memory:"));
        assert!(default_message.contains("4000 byte reserve"));
        assert!(default_message.contains("default max(4 GiB, RAM/10)"));
        assert!(default_message.contains("reserve_bytes"));
        assert!(default_message.contains(fixture_path));

        let override_decision = decide(
            Some(Sample { available_bytes: 2_000, observed_at: now }),
            now,
            fixture_reserve(3_500, ProfileSource::File, Some(fixture_path)),
            &counter,
        );
        let override_message = enforce(override_decision, |_| {}).unwrap_err().to_string();
        assert!(override_message.starts_with("machine.low_memory:"));
        assert!(override_message.contains("3500 byte reserve"));
        assert!(override_message.contains("profile override"));
        assert!(override_message.contains("reserve_bytes"));
        assert!(override_message.contains(fixture_path));

        let rejected_decision = decide(
            Some(Sample { available_bytes: 2_000, observed_at: now }),
            now,
            fixture_reserve(4_000, ProfileSource::RejectedFile, None),
            &counter,
        );
        let rejected_message = enforce(rejected_decision, |_| {}).unwrap_err().to_string();
        assert!(rejected_message.starts_with("machine.low_memory:"));
        assert!(rejected_message.contains("default max(4 GiB, RAM/10)"));
        assert!(rejected_message.contains("reserve_bytes"));
        assert!(rejected_message.contains("machine-profile.toml"));
    }

    #[test]
    fn fresh_at_and_above_reserve_admit() {
        let now = Instant::now();
        let counter = AtomicU64::new(0);
        for available_bytes in [100, 101] {
            let sample = Sample { available_bytes, observed_at: now };
            let decision = decide(
                Some(sample),
                now,
                fixture_reserve(100, ProfileSource::Default, None),
                &counter,
            );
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
                let decision = decide(
                    sample,
                    now,
                    fixture_reserve(100, ProfileSource::Default, None),
                    &counter,
                );
                assert_eq!(decision, AdmissionDecision::AdmitUnknown);
                assert!(enforce(decision, |_| panic!("emitted a low-memory event")).is_ok());
            }
        });
        assert_eq!(warnings.load(Ordering::Relaxed), 2);
        assert_eq!(counter.load(Ordering::Relaxed), 2);
    }
}

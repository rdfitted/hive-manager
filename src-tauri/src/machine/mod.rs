pub mod admission;
pub mod profile;
mod sampler;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, Weak};
use std::time::Instant;

use parking_lot::RwLock;
use serde::Serialize;

use crate::pty::PtyManager;
use crate::tauri_shim::{AppHandle, Emitter};
use profile::EffectiveProfile;
use sampler::Sample;

pub use sampler::SampleState;

static MONITOR: OnceLock<Monitor> = OnceLock::new();
static FALLBACK_PROFILE: OnceLock<EffectiveProfile> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static ADMISSION_FIXTURE: std::cell::RefCell<Option<AdmissionFixture>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(test)]
struct AdmissionFixture {
    sample: Sample,
    reserve: u64,
    reserve_source: profile::ProfileSource,
    profile_path: Option<PathBuf>,
    bus: std::sync::Arc<crate::events::EventBus>,
}

struct Monitor {
    profile: OnceLock<EffectiveProfile>,
    profile_path: Option<PathBuf>,
    sample: RwLock<Option<Sample>>,
    manager: Weak<RwLock<PtyManager>>,
    gates_root: Option<PathBuf>,
    #[cfg(not(test))]
    event_bus: Weak<crate::events::EventBus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct GateOccupancy {
    pub heavy: usize,
    pub medium: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MachineStatus {
    pub sample: SampleState,
    pub available_bytes: Option<u64>,
    pub reserve: u64,
    pub instance_count: usize,
    pub instance_budget: u32,
    pub gate_occupancy: Option<GateOccupancy>,
    pub unknown_admissions: u64,
}

/// Resolve the real per-user root shared by every app instance and hive-guard.
pub fn roaming_data_root() -> io::Result<PathBuf> {
    // On Windows dirs uses FOLDERID_RoamingAppData, independent of APPDATA.
    dirs::config_dir()
        .map(|root| root.join("hive-manager"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Roaming AppData path is unavailable"))
}

/// Read installed physical memory for callers that run without the app.
pub fn total_ram_bytes() -> io::Result<u64> {
    sampler::physical_memory().map(|memory| memory.total_bytes)
}

#[cfg(not(test))]
pub(crate) fn start(
    manager: &std::sync::Arc<RwLock<PtyManager>>,
    event_bus: &std::sync::Arc<crate::events::EventBus>,
) {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let manager = std::sync::Arc::downgrade(manager);
        let event_bus = std::sync::Arc::downgrade(event_bus);
        let thread = std::thread::Builder::new()
            .name("machine-memory".into())
            .spawn(move || {
                let monitor = MONITOR.get_or_init(|| Monitor::new(manager, event_bus));
                loop {
                    monitor.refresh();
                    std::thread::sleep(sampler::INTERVAL);
                }
            });
        if let Err(error) = thread {
            tracing::warn!(%error, "could not start machine memory sampler");
        }
    });
}

#[cfg(not(test))]
impl Monitor {
    fn new(
        manager: Weak<RwLock<PtyManager>>,
        event_bus: Weak<crate::events::EventBus>,
    ) -> Self {
        let root = roaming_data_root().inspect_err(|error| {
            tracing::warn!(%error, "could not resolve machine configuration root");
        }).ok();
        let path = root.as_ref().map(|root| root.join("machine-profile.toml"));
        Self {
            profile: OnceLock::new(),
            profile_path: path,
            sample: RwLock::new(None),
            manager,
            gates_root: root.map(|root| root.join("gates")),
            event_bus,
        }
    }

    fn refresh(&self) {
        self.record(sampler::physical_memory(), Instant::now());
    }
}

impl Monitor {
    fn record(&self, reading: io::Result<sampler::PhysicalMemory>, observed_at: Instant) {
        let sample = reading.ok().map(|memory| {
            self.profile.get_or_init(|| {
                let profile = profile::load_effective(self.profile_path.as_deref(), memory.total_bytes);
                for rejection in &profile.rejections {
                    tracing::warn!(field = ?rejection.field, reason = ?rejection.reason, "rejected machine profile override");
                }
                profile
            });
            Sample { available_bytes: memory.available_bytes, observed_at }
        });
        *self.sample.write() = sample;
    }
}

/// The desktop app keeps its first profile load until restart. Each
/// `hive-guard gate run` invocation reloads the file, so slot limits can differ
/// between the app and CLI until the app restarts.
/// Non-Windows builds use the total_ram = 0 fallback.
pub fn effective_profile() -> &'static EffectiveProfile {
    MONITOR.get().and_then(|monitor| monitor.profile.get())
        .unwrap_or_else(|| FALLBACK_PROFILE.get_or_init(|| profile::load_effective(None, 0)))
}

fn cached_admission_inputs() -> (Option<Sample>, admission::ReserveInput) {
    #[cfg(test)]
    if let Some(inputs) = ADMISSION_FIXTURE.with_borrow(|fixture| {
        fixture.as_ref().map(|fixture| {
            (
                Some(fixture.sample),
                admission::ReserveInput {
                    reserve_bytes: fixture.reserve,
                    source: fixture.reserve_source,
                    profile_path: fixture.profile_path.clone(),
                },
            )
        })
    }) {
        return inputs;
    }
    let reserve = effective_profile().reserve_bytes;
    let profile_path = MONITOR
        .get()
        .and_then(|monitor| monitor.profile_path.clone())
        .or_else(|| roaming_data_root().ok().map(|root| root.join("machine-profile.toml")));
    (
        cached_sample(),
        admission::ReserveInput {
            reserve_bytes: reserve.value,
            source: reserve.source,
            profile_path,
        },
    )
}

fn cached_sample() -> Option<Sample> {
    MONITOR.get().and_then(|monitor| *monitor.sample.read())
}

pub fn status() -> MachineStatus {
    let (sample, available_bytes) = sampler::snapshot(cached_sample(), Instant::now());
    let profile = effective_profile();
    let monitor = MONITOR.get();
    let instance_count = monitor
        .and_then(|monitor| monitor.manager.upgrade())
        .map_or(0, |manager| manager.read().live_instance_count());
    MachineStatus {
        sample,
        available_bytes,
        reserve: profile.reserve_bytes.value,
        instance_count,
        instance_budget: profile.instance_budget.value,
        gate_occupancy: probe_gate_occupancy(monitor.and_then(|monitor| monitor.gates_root.as_deref())),
        unknown_admissions: admission::unknown_admissions(),
    }
}

fn probe_gate_occupancy(gates_root: Option<&Path>) -> Option<GateOccupancy> {
    let occupancy = crate::gate::occupancy(gates_root?).ok()?;
    Some(GateOccupancy {
        heavy: occupancy.heavy,
        medium: occupancy.medium,
    })
}

fn desktop_low_memory_payload(error: &admission::LowMemory) -> serde_json::Value {
    serde_json::json!({
        "available_bytes": error.available_bytes,
        "reserve_bytes": error.reserve_bytes,
    })
}

fn emit_low_memory(agent_id: &str, error: admission::LowMemory, app: Option<&AppHandle>) {
    tracing::warn!(%error, %agent_id, "refused agent spawn");
    let Some(event) = low_memory_event(agent_id, &error) else {
        if let Some(app) = app {
            if let Err(error) = app.emit("machine-low-memory", desktop_low_memory_payload(&error)) {
                tracing::warn!(%error, "could not emit desktop low-memory event");
            }
        }
        return;
    };
    #[cfg(not(test))]
    let bus = MONITOR.get().and_then(|monitor| monitor.event_bus.upgrade());
    #[cfg(test)]
    let bus = ADMISSION_FIXTURE.with_borrow(|fixture| {
        fixture.as_ref().map(|fixture| fixture.bus.clone())
    });
    let Some(bus) = bus else { return };
    let publish = async move {
        if let Err(error) = bus.publish(event).await {
            tracing::warn!(%error, "could not publish machine.low_memory");
        }
    };
    #[cfg(not(test))]
    tauri::async_runtime::spawn(publish);
    #[cfg(test)]
    {
        tokio::spawn(publish);
    }
}

fn low_memory_event(agent_id: &str, error: &admission::LowMemory) -> Option<crate::domain::event::Event> {
    use crate::domain::event::{Event, EventType, Severity};

    let session_id = crate::session::tripwire::managed_session_id(agent_id)?;
    Some(Event {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_owned(),
        cell_id: None,
        agent_id: Some(agent_id.to_owned()),
        event_type: EventType::MachineLowMemory,
        timestamp: chrono::Utc::now(),
        payload: serde_json::json!({
            "available_bytes": error.available_bytes,
            "reserve_bytes": error.reserve_bytes,
        }),
        severity: Severity::Warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventBus;
    use crate::pty::{AgentRole, PtyError};
    use std::sync::Arc;
    use std::time::Duration;

    const AGENT: &str = "7c4790a1-370c-4d98-8690-a5fbe4b35e5b-worker-1";

    fn create_with_memory(
        manager: &PtyManager,
        bus: &Arc<EventBus>,
        available_bytes: u64,
        age: Duration,
    ) -> Result<String, PtyError> {
        struct ResetFixture;
        impl Drop for ResetFixture {
            fn drop(&mut self) {
                ADMISSION_FIXTURE.with_borrow_mut(|fixture| *fixture = None);
            }
        }

        let sample = Sample {
            available_bytes,
            observed_at: Instant::now() - age,
        };
        ADMISSION_FIXTURE.with_borrow_mut(|fixture| {
            assert!(fixture.is_none());
            *fixture = Some(AdmissionFixture {
                sample,
                reserve: 100,
                reserve_source: profile::ProfileSource::Default,
                profile_path: Some(PathBuf::from(r"fixture\machine-profile.toml")),
                bus: Arc::clone(bus),
            });
        });
        let _reset = ResetFixture;
        manager.create_session(
            AGENT.into(),
            AgentRole::Worker { index: 1, parent: None },
            "claude",
            &[],
            None,
            80,
            24,
        )
    }

    #[test]
    fn failure_invalidates_previous_reading_and_recovery_loads_profile() {
        let fixture = tempfile::tempdir().unwrap();
        let profile_path = fixture.path().join("machine-profile.toml");
        std::fs::write(&profile_path, "heavy_slots = 3").unwrap();
        let monitor = Monitor {
            profile: OnceLock::new(),
            profile_path: Some(profile_path),
            sample: RwLock::new(None),
            manager: Weak::new(),
            gates_root: None,
        };
        let now = Instant::now();
        let failed = || Err(io::Error::new(io::ErrorKind::Other, "synthetic sampling failure"));
        monitor.record(failed(), now);
        assert!(monitor.profile.get().is_none());

        monitor.record(
            Ok(sampler::PhysicalMemory { total_bytes: 40 << 30, available_bytes: 10 << 30 }),
            now,
        );
        assert_eq!(monitor.profile.get().unwrap().heavy_slots.value, 3);
        assert_eq!(
            sampler::snapshot(*monitor.sample.read(), now),
            (SampleState::Fresh, Some(10 << 30))
        );

        monitor.record(failed(), now);
        assert_eq!(sampler::snapshot(*monitor.sample.read(), now), (SampleState::Unknown, None));
        assert_eq!(monitor.profile.get().unwrap().heavy_slots.value, 3);
    }

    #[test]
    fn gate_probe_distinguishes_known_empty_from_unavailable() {
        let fixture = tempfile::tempdir().unwrap();
        assert_eq!(
            probe_gate_occupancy(Some(fixture.path())),
            Some(GateOccupancy { heavy: 0, medium: 0 }),
        );
        assert_eq!(probe_gate_occupancy(Some(&fixture.path().join("invalid\0"))), None);
    }

    #[tokio::test]
    async fn create_session_refuses_and_publishes_only_for_fresh_low_memory() {
        let directory = tempfile::tempdir().unwrap();
        let bus = EventBus::new(directory.path().to_path_buf());
        let mut subscriber = bus.subscribe();
        let manager = PtyManager::new();

        let error = create_with_memory(&manager, &bus, 99, Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("machine.low_memory"));
        assert!(manager.instance_id(AGENT).is_none());
        let event = tokio::time::timeout(Duration::from_secs(10), subscriber.recv())
            .await
            .expect("low-memory refusal did not emit an event")
            .unwrap();
        let received = serde_json::to_value(event).unwrap();
        assert_eq!(received["event_type"], "machine.low_memory");
        assert_eq!(received["agent_id"], AGENT);
        assert_eq!(received["session_id"], "7c4790a1-370c-4d98-8690-a5fbe4b35e5b");
        assert_eq!(received["payload"], serde_json::json!({ "available_bytes": 99, "reserve_bytes": 100 }));

        for (available, age) in [(101, Duration::ZERO), (99, Duration::from_secs(6))] {
            assert_eq!(create_with_memory(&manager, &bus, available, age).unwrap(), AGENT);
            assert!(manager.instance_id(AGENT).is_some());
            manager.kill(AGENT).unwrap();
        }
        assert!(subscriber.try_recv().is_err());
    }

    #[test]
    fn desktop_low_memory_payload_keeps_two_field_shape() {
        let error = admission::LowMemory {
            available_bytes: 99,
            reserve_bytes: 100,
            reserve_source: profile::ProfileSource::File,
            profile_path: Some(PathBuf::from(r"C:\fixture\machine-profile.toml")),
        };
        let expected = serde_json::json!({
            "available_bytes": 99,
            "reserve_bytes": 100,
        });
        assert_eq!(desktop_low_memory_payload(&error), expected);
        assert_eq!(serde_json::to_value(&error).unwrap(), expected);
        let rendered = error.to_string();
        assert!(rendered.starts_with("machine.low_memory:"));
        assert!(rendered.contains("profile override"));
        assert!(rendered.contains(r"C:\fixture\machine-profile.toml"));
    }
}

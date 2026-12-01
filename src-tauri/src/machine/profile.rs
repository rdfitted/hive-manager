//! Effective machine profile shared by the desktop app and hive-guard.
use serde::Serialize;
use std::{fs, io, path::Path};

const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSource {
    Default,
    File,
    RejectedFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ProfileValue<T> {
    pub value: T,
    pub source: ProfileSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EffectiveProfile {
    pub reserve_bytes: ProfileValue<u64>,
    pub heavy_slots: ProfileValue<u32>,
    pub medium_slots: ProfileValue<u32>,
    pub instance_budget: ProfileValue<u32>,
    #[serde(skip)]
    pub rejections: Vec<Rejection>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub field: Option<String>,
    pub reason: RejectionReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RejectionReason {
    Read(io::ErrorKind),
    InvalidToml,
    InvalidType,
    OutOfRange(i64),
    UnknownKey,
}

impl EffectiveProfile {
    fn defaults(total_ram: u64) -> Self {
        let reserve = (4 * GIB).max(total_ram / 10);
        let heavy = (total_ram / (20 * GIB)).max(1) as u32;
        Self {
            reserve_bytes: sourced(reserve, ProfileSource::Default),
            heavy_slots: sourced(heavy, ProfileSource::Default),
            medium_slots: sourced(heavy.saturating_mul(2), ProfileSource::Default),
            instance_budget: sourced(default_budget(total_ram, reserve, heavy), ProfileSource::Default),
            rejections: Vec::new(),
        }
    }

    fn reject_file(&mut self, reason: RejectionReason) {
        self.reserve_bytes.source = ProfileSource::RejectedFile;
        self.heavy_slots.source = ProfileSource::RejectedFile;
        self.medium_slots.source = ProfileSource::RejectedFile;
        self.instance_budget.source = ProfileSource::RejectedFile;
        self.rejections.push(Rejection { field: None, reason });
    }
}

fn default_budget(total_ram: u64, reserve: u64, heavy: u32) -> u32 {
    let heavy_memory = u64::from(heavy) * (5 * GIB / 2);
    let remaining = total_ram.saturating_sub(reserve).saturating_sub(heavy_memory);
    // 0.45 GiB is 9/20 GiB. Keep the division exact until the final floor.
    let budget = u128::from(remaining) * 20 / (9 * u128::from(GIB));
    u32::try_from(budget).unwrap_or(u32::MAX)
}

fn sourced<T>(value: T, source: ProfileSource) -> ProfileValue<T> {
    ProfileValue { value, source }
}

fn override_field<T>(
    table: &toml::Table,
    name: &'static str,
    field: &mut ProfileValue<T>,
    validate: impl FnOnce(i64) -> Option<T>,
    rejections: &mut Vec<Rejection>,
) {
    let Some(raw) = table.get(name) else { return };
    let reason = match raw.as_integer() {
        Some(value) => match validate(value) {
            Some(value) => {
                *field = sourced(value, ProfileSource::File);
                return;
            }
            None => RejectionReason::OutOfRange(value),
        },
        None => RejectionReason::InvalidType,
    };
    field.source = ProfileSource::RejectedFile;
    rejections.push(Rejection { field: Some(name.to_owned()), reason });
}

fn slot_count(value: i64) -> Option<u32> {
    u32::try_from(value).ok().filter(|&count| count > 0)
}

/// Resolve one read-only profile. RAM and the optional file path come from the caller.
pub fn load_effective(profile_path: Option<&Path>, total_ram: u64) -> EffectiveProfile {
    let mut profile = EffectiveProfile::defaults(total_ram);
    let Some(path) = profile_path else { return profile };
    let input = match fs::read_to_string(path) {
        Ok(input) => input,
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                profile.reject_file(RejectionReason::Read(error.kind()));
            }
            return profile;
        }
    };
    let table = match toml::from_str::<toml::Table>(&input) {
        Ok(table) => table,
        Err(_) => {
            profile.reject_file(RejectionReason::InvalidToml);
            return profile;
        }
    };

    let reserve = |value| {
        u64::try_from(value).ok().filter(|&bytes| {
            bytes > 0 && (total_ram == 0 || bytes <= total_ram)
        })
    };
    override_field(&table, "reserve_bytes", &mut profile.reserve_bytes, reserve, &mut profile.rejections);
    override_field(&table, "heavy_slots", &mut profile.heavy_slots, slot_count, &mut profile.rejections);

    let heavy = profile.heavy_slots.value;
    profile.medium_slots.value = heavy.saturating_mul(2);
    profile.instance_budget.value = default_budget(total_ram, profile.reserve_bytes.value, heavy);

    override_field(&table, "medium_slots", &mut profile.medium_slots, slot_count, &mut profile.rejections);
    override_field(&table, "instance_budget", &mut profile.instance_budget, |v| u32::try_from(v).ok(), &mut profile.rejections);

    for key in table.keys() {
        if !matches!(key.as_str(), "reserve_bytes" | "heavy_slots" | "medium_slots" | "instance_budget") {
            profile.rejections.push(Rejection {
                field: Some(key.clone()),
                reason: RejectionReason::UnknownKey,
            });
        }
    }
    profile
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3_defaults_at_forty_gib_and_small_ram() {
        let profile = load_effective(None, 40 * GIB);
        assert_eq!(profile.reserve_bytes, sourced(4 * GIB, ProfileSource::Default));
        assert_eq!(profile.heavy_slots, sourced(2, ProfileSource::Default));
        assert_eq!(profile.medium_slots, sourced(4, ProfileSource::Default));
        assert_eq!(profile.instance_budget, sourced(68, ProfileSource::Default));
        assert_eq!(load_effective(None, 2 * GIB).instance_budget.value, 0);
        assert_eq!(load_effective(None, 80 * GIB).reserve_bytes.value, 8 * GIB);
    }

    #[test]
    fn override_sources_and_rejections_are_independent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("machine-profile.toml");
        let input = "reserve_bytes = 100000000000\nheavy_slots = 3\nmedium_slots = 'bad'\nunknown_slot = 7\n";
        fs::write(&path, input).unwrap();

        let profile = load_effective(Some(&path), 40 * GIB);
        assert_eq!(profile.reserve_bytes, sourced(4 * GIB, ProfileSource::RejectedFile));
        assert_eq!(profile.heavy_slots, sourced(3, ProfileSource::File));
        assert_eq!(profile.medium_slots, sourced(6, ProfileSource::RejectedFile));
        assert_eq!(profile.instance_budget, sourced(63, ProfileSource::Default));
        assert_eq!(profile.rejections, [
            Rejection { field: Some("reserve_bytes".into()), reason: RejectionReason::OutOfRange(100_000_000_000) },
            Rejection { field: Some("medium_slots".into()), reason: RejectionReason::InvalidType },
            Rejection { field: Some("unknown_slot".into()), reason: RejectionReason::UnknownKey },
        ]);
        assert_eq!(fs::read_to_string(path).unwrap(), input);
    }

    #[test]
    fn heavy_override_scales_default_medium_and_preserves_explicit_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("machine-profile.toml");
        fs::write(&path, "heavy_slots = 1\n").unwrap();
        let profile = load_effective(Some(&path), 40 * GIB);
        assert_eq!(profile.medium_slots, sourced(2, ProfileSource::Default));
        assert_eq!(profile.instance_budget, sourced(74, ProfileSource::Default));

        fs::write(&path, "heavy_slots = 1\nmedium_slots = 10\ninstance_budget = 30\n").unwrap();
        let profile = load_effective(Some(&path), 40 * GIB);
        assert_eq!(profile.medium_slots, sourced(10, ProfileSource::File));
        assert_eq!(profile.instance_budget, sourced(30, ProfileSource::File));
    }

    #[test]
    fn reserve_override_reduces_default_instance_budget() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("machine-profile.toml");
        fs::write(&path, format!("reserve_bytes = {}\n", 30 * GIB)).unwrap();
        let profile = load_effective(Some(&path), 40 * GIB);
        assert_eq!(profile.reserve_bytes, sourced(30 * GIB, ProfileSource::File));
        assert_eq!(profile.heavy_slots, sourced(2, ProfileSource::Default));
        assert_eq!(profile.instance_budget, sourced(11, ProfileSource::Default));
    }

    #[test]
    fn missing_file_and_malformed_file_have_distinct_provenance() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("machine-profile.toml");
        let missing = load_effective(Some(&path), 40 * GIB);
        assert_eq!(missing.heavy_slots.source, ProfileSource::Default);
        assert!(missing.rejections.is_empty());
        assert!(!path.exists());

        fs::write(&path, "heavy_slots = [").unwrap();
        let malformed = load_effective(Some(&path), 40 * GIB);
        assert_eq!(malformed.heavy_slots.source, ProfileSource::RejectedFile);
        assert_eq!(malformed.rejections, [Rejection { field: None, reason: RejectionReason::InvalidToml }]);
    }
}

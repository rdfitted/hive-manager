//! Provider identity for role-contract second opinions.

use crate::cli::CliRegistry;
use crate::pty::AgentConfig;
use crate::review::action_monitor::Vendor;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum OpinionVendor {
    Known(Vendor),
    Cursor,
}

impl OpinionVendor {
    pub(super) fn parse(declared: &str) -> Option<Self> {
        if declared.trim().eq_ignore_ascii_case("cursor") {
            return Some(Self::Cursor);
        }
        Vendor::parse(declared).map(Self::Known)
    }

    pub(super) fn resolve(config: &AgentConfig) -> Option<Self> {
        if !config.cli.eq_ignore_ascii_case("cursor") {
            return Vendor::parse(&config.cli).map(Self::Known);
        }
        // Extra flags follow the typed model in the actual Cursor invocation.
        if config.flags.iter().any(|flag| {
            matches!(flag.as_str(), "--model" | "-m")
                || flag.starts_with("--model=") || flag.starts_with("-m=")
        }) {
            return None;
        }
        let model = config.model.as_deref().or(CliRegistry::default_model("cursor"))?;
        match CliRegistry::normalize_model("cursor", model) {
            "composer-2.5" | "composer-2.5-fast" => Some(Self::Cursor),
            model if model.starts_with("gemini-") => Some(Self::Known(Vendor::Agy)),
            model if model.starts_with("claude-") => Some(Self::Known(Vendor::Claude)),
            model if model.starts_with("gpt-") => Some(Self::Known(Vendor::Codex)),
            _ => None,
        }
    }
}

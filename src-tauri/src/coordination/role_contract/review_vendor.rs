//! Provider identity for role-contract second opinions.

use crate::cli::CliRegistry;
use crate::pty::AgentConfig;
use crate::review::action_monitor::Vendor;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) enum OpinionVendor {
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
        cursor_vendor(config.model.as_deref())
    }
}

fn cursor_vendor(model: Option<&str>) -> Option<OpinionVendor> {
    let model = model.or(CliRegistry::default_model("cursor"))?;
    use OpinionVendor::{Cursor, Known};
    match CliRegistry::normalize_model("cursor", model) {
        "composer-2.5" | "composer-2.5-fast" => Some(Cursor),
        model if model.starts_with("gemini-") => Some(Known(Vendor::Agy)),
        model if model.starts_with("claude-") => Some(Known(Vendor::Claude)),
        model if model.starts_with("gpt-") => Some(Known(Vendor::Codex)),
        _ => None,
    }
}

/// Snapshotted with the launch token, so a same-ID respawn cannot change an
/// already authenticated reply's vendor. Never accepted from an HTTP body.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub(crate) struct ReviewAuthor {
    pub(crate) incarnation: uuid::Uuid,
    pub(crate) vendor: OpinionVendor,
}

impl ReviewAuthor {
    pub(crate) fn from_launch(incarnation: uuid::Uuid, command: &str, args: &[&str]) -> Option<Self> {
        let adapter = crate::adapters::pty_submit_policy(command).adapter?;
        let vendor = if adapter == "cursor" {
            let mut models = args.iter().enumerate().filter_map(|(index, arg)| {
                match *arg {
                    "--model" | "-m" => Some(args.get(index + 1).copied()),
                    inline => inline.strip_prefix("--model=").or_else(|| inline.strip_prefix("-m=")).map(Some),
                }
            });
            let model = models.next().unwrap_or(Some(""))?;
            if models.next().is_some() {
                return None;
            }
            cursor_vendor((!model.is_empty()).then_some(model))?
        } else {
            OpinionVendor::parse(adapter)?
        };
        Some(Self { incarnation, vendor })
    }
}

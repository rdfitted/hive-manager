//! Verify subscription authentication without sending any evidence to the CLI.

use super::spawner::{MonitorLaunchCommand, MonitorRunOutput};
use super::vendor::Vendor;
use crate::adapters::wsl::is_parent_session_env;
use crate::transport::claude::client::require_subscription_env;
use serde_json::Value;
use std::io;

// Reviewers start in a fresh, empty app-data directory. Load only that
// project's settings to exclude user-configured providers or API-key helpers.
pub(super) const CLAUDE_SETTING_SOURCES: &str = "project";
pub(super) const CODEX_AUTH_CONFIG: [&str; 20] = [
    "-c",
    r#"model_provider="openai""#,
    "-c",
    r#"forced_login_method="chatgpt""#,
    "-c",
    r#"chatgpt_base_url="https://chatgpt.com/backend-api/""#,
    "-c",
    r#"openai_base_url="https://api.openai.com/v1""#,
    "-c",
    "mcp_servers={}",
    "-c",
    "features.plugins=false",
    "-c",
    "features.hooks=false",
    "-c",
    "features.apps=false",
    "-c",
    r#"web_search="disabled""#,
    "-c",
    r#"history.persistence="none""#,
];
pub(super) const CLAUDE_MCP_CONFIG: &str = r#"{"mcpServers":{}}"#;

pub(super) fn remove_reviewer_env(name: &str) -> bool {
    let key = name.to_ascii_uppercase();
    is_parent_session_env(&key)
        || key.starts_with("HIVE_")
        || key.starts_with("OTEL_")
        || key.starts_with("CLAUDE_CODE_DEBUG")
        || require_subscription_env([(key.as_str().into(), Default::default())]).is_err()
        || matches!(
            key.as_str(),
            "RUST_LOG"
                | "CODEX_LOG"
                | "CODEX_TRACE"
                | "ANTHROPIC_CUSTOM_HEADERS"
                | "CLAUDE_CODE_OAUTH_TOKEN"
                | "CODEX_API_KEY"
                | "OPENAI_API_KEY"
                | "OPENAI_BASE_URL"
                | "GEMINI_API_KEY"
                | "GOOGLE_API_KEY"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "GOOGLE_OAUTH_ACCESS_TOKEN"
                | "GOOGLE_GENAI_USE_VERTEXAI"
                | "GOOGLE_GENAI_USE_GCA"
        )
}

pub(super) fn subscription_probe(spec: &MonitorLaunchCommand) -> io::Result<MonitorLaunchCommand> {
    let args: Vec<&str> = match spec.reviewer_vendor {
        Vendor::Codex => CODEX_AUTH_CONFIG
            .into_iter()
            .chain(["login", "status"])
            .collect(),
        Vendor::Claude => vec![
            "--setting-sources",
            CLAUDE_SETTING_SOURCES,
            "--strict-mcp-config",
            "--mcp-config",
            CLAUDE_MCP_CONFIG,
            "auth",
            "status",
        ],
        Vendor::Agy => return Err(unavailable(Vendor::Agy)),
    };
    let mut probe = spec.clone();
    probe.args = args.into_iter().map(str::to_owned).collect();
    probe.stdin.clear();
    Ok(probe)
}

pub(super) fn verify_subscription(output: &MonitorRunOutput) -> io::Result<()> {
    let vendor = output.reviewer_vendor;
    if output.exit_code != Some(0) {
        return Err(unavailable(vendor));
    }
    let verified = match vendor {
        Vendor::Codex => {
            output.stdout.trim() == "Logged in using ChatGPT"
                || output.stderr.trim() == "Logged in using ChatGPT"
        }
        Vendor::Claude => claude_subscription(&output.stdout),
        Vendor::Agy => false,
    };
    if verified {
        Ok(())
    } else {
        Err(unavailable(vendor))
    }
}

fn claude_subscription(stdout: &str) -> bool {
    let Ok(status) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    let plan = status["subscriptionType"].as_str().unwrap_or_default();
    status["loggedIn"] == true
        && status["authMethod"] == "claude.ai"
        && status["apiProvider"] == "firstParty"
        && matches!(
            plan.to_ascii_lowercase().as_str(),
            "pro" | "max" | "ultra" | "team" | "enterprise"
        )
        && (status["apiKeySource"].is_null() || status["apiKeySource"] == "none")
}

pub(super) fn unavailable(vendor: Vendor) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "{} reviewer has no verified subscription-only login",
            vendor.as_str()
        ),
    )
}

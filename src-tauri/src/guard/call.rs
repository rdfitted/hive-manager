//! Vendor payload normalization. These values describe the call before policy rules run.

use super::structured::{self, Structured};
use serde_json::{Map, Value};
use std::path::PathBuf;

pub(super) const LABEL_LIMIT: usize = 160;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Vendor {
    Claude,
    Codex,
    Agy,
}

impl Vendor {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Access {
    Read,
    Write,
}

pub(super) enum Input {
    Command(String),
    Paths(Vec<String>),
    Structured(Structured),
}

pub(super) struct Call {
    pub vendor: Vendor,
    pub tool: String,
    pub input: Input,
    pub access: Access,
    pub cwd: PathBuf,
    pub git_environment_override: bool,
    pub call_id: Option<String>,
    pub subagent_id: Option<String>,
    pub conversation_id: Option<String>,
}

impl Call {
    pub fn summary(&self) -> String {
        match &self.input {
            Input::Paths(paths) => format!("file operation ({} target(s))", paths.len()),
            Input::Command(_) => "shell command".into(),
            Input::Structured(input) if !input.paths.is_empty() => {
                format!("file operation ({} target(s))", input.paths.len())
            }
            Input::Structured(_) => "structured tool operation".into(),
        }
    }
}

#[cfg(test)]
pub(super) fn normalize(vendor: Vendor, bytes: &[u8]) -> Result<Call, &'static str> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| "payload_invalid")?;
    normalize_payload(vendor, &payload)
}

pub(super) fn raw_tool_name(vendor: Vendor, payload: &Value) -> Option<&str> {
    match vendor {
        Vendor::Claude | Vendor::Codex => payload.get("tool_name"),
        Vendor::Agy => payload.pointer("/toolCall/name"),
    }
    .and_then(Value::as_str)
}

pub(super) fn normalize_payload(vendor: Vendor, payload: &Value) -> Result<Call, &'static str> {
    let (event, args, subagent) = match vendor {
        Vendor::Claude | Vendor::Codex => (
            payload.get("hook_event_name"),
            payload.get("tool_input"),
            payload.get("agent_id"),
        ),
        Vendor::Agy => (
            payload.get("hookEventName"),
            payload.pointer("/toolCall/args"),
            None,
        ),
    };
    if event.and_then(Value::as_str) != Some("PreToolUse") {
        return Err("payload_invalid");
    }
    let tool = raw_tool_name(vendor, payload)
        .filter(|name| safe_label(name))
        .ok_or("payload_invalid")?;
    let args = args.and_then(Value::as_object).ok_or("payload_invalid")?;
    let cwd = field(args, &["workdir", "Workdir", "Cwd"])
        .or_else(|| payload.get("cwd").and_then(Value::as_str))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("payload_invalid")?;
    let (access, input) = if matches!(
        tool,
        "Bash" | "PowerShell" | "Monitor" | "exec_command" | "run_command"
    ) {
        let command = field(args, &["command", "CommandLine"]).ok_or("payload_invalid")?;
        (Access::Write, Input::Command(command.into()))
    } else if tool == "apply_patch" {
        let patch = field(args, &["command", "patch", "input"]).ok_or("payload_invalid")?;
        (Access::Write, Input::Paths(patch_paths(patch)?))
    } else {
        normalize_action(vendor, tool, args)?
    };
    Ok(Call {
        vendor,
        tool: tool.into(),
        input,
        access,
        cwd,
        git_environment_override: ["env", "Env", "Environment"]
            .iter()
            .filter_map(|key| args.get(*key).and_then(Value::as_object))
            .flat_map(Map::keys)
            .any(|name| super::git_push::changes_repository_environment(name)),
        call_id: optional_label(match vendor {
            Vendor::Claude | Vendor::Codex => payload.get("tool_use_id"),
            Vendor::Agy => payload.pointer("/toolCall/id"),
        }),
        subagent_id: optional_label(subagent),
        conversation_id: match vendor {
            Vendor::Agy => optional_label(payload.get("conversationId")),
            _ => None,
        },
    })
}

fn normalize_action(
    vendor: Vendor,
    tool: &str,
    args: &Map<String, Value>,
) -> Result<(Access, Input), &'static str> {
    let tool = tool.to_ascii_lowercase();
    let mcp = tool.starts_with("mcp__");
    let name = tool.rsplit("__").next().unwrap_or(&tool);
    let (access, path_optional) = match name {
        "read"
        | "read_file"
        | "read_text_file"
        | "read_multiple_files"
        | "view_file"
        | "view_file_outline"
        | "view_code_item"
        | "ls"
        | "list_dir"
        | "list_directory"
        | "list_directory_with_sizes"
        | "directory_tree"
        | "get_file_info"
        | "glob"
        | "grep"
        | "grep_search"
        | "find_by_name"
        | "search_directory"
        | "find_file"
        | "search_files"
        | "notebookread" => (Access::Read, false),
        "edit"
        | "write"
        | "multiedit"
        | "write_file"
        | "edit_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "apply_patch"
        | "move_file"
        | "delete_file"
        | "create_directory"
        | "notebookedit" => (Access::Write, false),
        "update_plan" | "todowrite" | "toolsearch" | "list_allowed_directories" => {
            (Access::Read, true)
        }
        "invoke_subagent" if matches!(vendor, Vendor::Agy) && !mcp => agy_subagent(args)?,
        "agent" | "task" | "spawn_agent" | "invoke_subagent" | "wait_agent" | "taskcreate"
        | "taskget" | "tasklist" | "taskupdate" | "askuserquestion" => (Access::Write, true),
        name if name.starts_with("get_")
            || name.starts_with("list_")
            || name.starts_with("search_") =>
        {
            (Access::Read, true)
        }
        name if !mcp => vendor_action(vendor, &tool, name, args)?,
        _ => return Err("tool_unsupported"),
    };
    // The validated Antigravity exit payload contains only inline plan prose.
    let inline_plan = vendor == Vendor::Agy && tool == "exit_plan_mode";
    let scan_references = !inline_plan && (mcp || path_optional || access == Access::Read);
    let mut input = structured::scan(args, mcp, scan_references)?;
    if input.paths.is_empty() && !path_optional && !mcp {
        if matches!(name, "glob" | "grep" | "ls") {
            input.paths.push(".".into());
        } else {
            return Err("payload_invalid");
        }
    }
    Ok((access, Input::Structured(input)))
}

fn agy_subagent(args: &Map<String, Value>) -> Result<(Access, bool), &'static str> {
    if args.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("Workspace") && value.as_str() != Some("default")
    }) {
        return Err("subagent_workspace_unsupported");
    }
    Ok((Access::Write, true))
}

fn vendor_action(
    vendor: Vendor,
    tool: &str,
    name: &str,
    args: &Map<String, Value>,
) -> Result<(Access, bool), &'static str> {
    let access = match vendor {
        Vendor::Claude => match name {
            "webfetch"
            | "websearch"
            | "lsp"
            | "listagents"
            | "listmcpresourcestool"
            | "readmcpresourcetool"
            | "listplugins"
            | "listskills"
            | "searchplugins"
            | "searchskills"
            | "waitformcpservers"
            | "taskoutput" => Access::Read,
            "enterplanmode"
            | "exitplanmode"
            | "reportfindings"
            | "sendmessage"
            | "askuserquestion"
            | "subagenthandback"
            | "suggestplugininstall" => Access::Write,
            "workflow" | "repl" | "enterworktree" | "exitworktree" | "taskstop" | "skill"
            | "remotetrigger" | "croncreate" | "crondelete" | "schedulewakeup" => {
                return Err("command_ambiguous");
            }
            "cronlist" => Access::Read,
            _ => return Err("tool_unsupported"),
        },
        Vendor::Codex => match name {
            "clocksleep"
            | "websearch"
            | "web_search"
            | "view_image"
            | "list_mcp_resources"
            | "list_mcp_resource_templates"
            | "read_mcp_resource"
            | "list_agents"
            | "search_tool_bm25" => Access::Read,
            "request_user_input" | "send_input" | "resume_agent" | "close_agent" => Access::Write,
            "write_stdin" => {
                if args
                    .get("chars")
                    .and_then(Value::as_str)
                    .is_some_and(str::is_empty)
                {
                    Access::Read
                } else {
                    return Err("command_ambiguous");
                }
            }
            _ => return Err("tool_unsupported"),
        },
        Vendor::Agy => match name {
            "search_web" | "read_url_content" | "list_permissions" => Access::Read,
            "ask_question" | "ask_permission" | "send_message" | "generate_image" => Access::Write,
            // The recorded plan-mode exit accepts inline Markdown as its only argument.
            "exit_plan_mode" => {
                if tool == "exit_plan_mode"
                    && (args.len() != 1 || !args.get("plan").is_some_and(Value::is_string))
                {
                    return Err("payload_invalid");
                }
                Access::Write
            }
            "manage_task" | "manage_subagents" => match field(args, &["Action", "action"]) {
                Some("list" | "status") => Access::Read,
                _ => return Err("command_ambiguous"),
            },
            "schedule" | "define_subagent" => return Err("command_ambiguous"),
            _ => return Err("tool_unsupported"),
        },
    };
    Ok((access, true))
}

fn patch_paths(patch: &str) -> Result<Vec<String>, &'static str> {
    let mut paths = Vec::new();
    if !patch.starts_with("*** Begin Patch") || !patch.trim_end().ends_with("*** End Patch") {
        return Err("payload_invalid");
    }
    for line in patch.lines() {
        if let Some(path) = [
            "*** Add File:",
            "*** Update File:",
            "*** Delete File:",
            "*** Move to:",
        ]
        .iter()
        .find_map(|prefix| line.trim_start().strip_prefix(prefix).map(str::trim))
        {
            if path.is_empty() {
                return Err("payload_invalid");
            }
            paths.push(path.into());
        }
    }
    if paths.is_empty() {
        return Err("payload_invalid");
    }
    Ok(paths)
}

pub(super) fn safe_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= LABEL_LIMIT && value.bytes().all(is_label_byte)
}

pub(super) fn is_label_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':')
}

fn optional_label(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| safe_label(value))
        .map(str::to_owned)
}

fn field<'a>(args: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

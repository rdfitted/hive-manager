//! Vendor payload normalization. These values describe the call before policy rules run.

use serde_json::{Map, Value};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug)]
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
    Action,
}

pub(super) struct Call {
    pub tool: String,
    pub input: Input,
    pub access: Access,
    pub cwd: PathBuf,
    pub subagent_id: Option<String>,
    pub conversation_id: Option<String>,
}

impl Call {
    pub fn summary(&self) -> String {
        match &self.input {
            Input::Paths(paths) => format!("file operation ({} target(s))", paths.len()),
            Input::Command(_) => "shell command".into(),
            Input::Action => "structured tool operation".into(),
        }
    }
}

pub(super) fn normalize(vendor: Vendor, bytes: &[u8]) -> Result<Call, &'static str> {
    let payload: Value = serde_json::from_slice(bytes).map_err(|_| "payload_invalid")?;
    let (event, tool, args, subagent) = match vendor {
        Vendor::Claude | Vendor::Codex => (
            payload.get("hook_event_name"),
            payload.get("tool_name"),
            payload.get("tool_input"),
            payload.get("agent_id"),
        ),
        Vendor::Agy => (
            payload.get("hookEventName"),
            payload.pointer("/toolCall/name"),
            payload.pointer("/toolCall/args"),
            None,
        ),
    };
    if event.and_then(Value::as_str) != Some("PreToolUse") {
        return Err("payload_invalid");
    }
    let tool = tool
        .and_then(Value::as_str)
        .filter(|name| safe_label(name))
        .ok_or("payload_invalid")?;
    let args = args.and_then(Value::as_object).ok_or("payload_invalid")?;
    let cwd = field(args, &["workdir", "Workdir", "Cwd"])
        .or_else(|| payload.get("cwd").and_then(Value::as_str))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("payload_invalid")?;
    let (access, input) = if matches!(tool, "Bash" | "exec_command" | "run_command") {
        let command = field(args, &["command", "CommandLine"]).ok_or("payload_invalid")?;
        (Access::Write, Input::Command(command.into()))
    } else if tool == "apply_patch" {
        let patch = field(args, &["command", "patch", "input"]).ok_or("payload_invalid")?;
        (Access::Write, Input::Paths(patch_paths(patch)?))
    } else {
        normalize_action(tool, args)?
    };
    Ok(Call {
        tool: tool.into(),
        input,
        access,
        cwd,
        subagent_id: subagent
            .and_then(Value::as_str)
            .filter(|value| safe_label(value))
            .map(str::to_owned),
        conversation_id: match vendor {
            Vendor::Agy => payload
                .get("conversationId")
                .and_then(Value::as_str)
                .filter(|value| safe_label(value))
                .map(str::to_owned),
            _ => None,
        },
    })
}

fn normalize_action(
    tool: &str,
    args: &Map<String, Value>,
) -> Result<(Access, Input), &'static str> {
    let name = tool.rsplit("__").next().unwrap_or(tool);
    let access = match name.to_ascii_lowercase().as_str() {
        "read"
        | "read_file"
        | "read_text_file"
        | "read_multiple_files"
        | "view_file"
        | "view_file_outline"
        | "view_code_item"
        | "list_dir"
        | "list_directory"
        | "list_directory_with_sizes"
        | "directory_tree"
        | "get_file_info"
        | "glob"
        | "grep"
        | "grep_search"
        | "find_by_name"
        | "search_files"
        | "notebookread" => Access::Read,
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
        | "notebookedit" => Access::Write,
        "update_plan" | "todowrite" | "toolsearch" | "list_allowed_directories" => {
            return Ok((Access::Read, Input::Action));
        }
        "agent" | "task" | "spawn_agent" | "invoke_subagent" | "wait_agent" | "taskcreate"
        | "taskget" | "tasklist" | "taskupdate" | "askuserquestion" => {
            return Ok((Access::Write, Input::Action))
        }
        name if name.starts_with("get_")
            || name.starts_with("list_")
            || name.starts_with("search_") =>
        {
            return Ok((Access::Read, Input::Action));
        }
        _ => return Err("tool_unsupported"),
    };
    let mut paths = Vec::new();
    for key in [
        "file_path",
        "FilePath",
        "AbsolutePath",
        "TargetFile",
        "absolute_path",
        "notebook_path",
        "path",
        "Path",
        "DirectoryPath",
        "SearchDirectory",
        "SearchPath",
        "BaseDir",
        "directory",
        "source",
        "destination",
        "paths",
        "TargetFiles",
    ] {
        if let Some(value) = args.get(key) {
            match value {
                Value::String(path) if !path.is_empty() => paths.push(path.clone()),
                Value::Array(items) => {
                    for item in items {
                        paths.push(
                            item.as_str()
                                .filter(|path| !path.is_empty())
                                .ok_or("payload_invalid")?
                                .into(),
                        );
                    }
                }
                _ => return Err("payload_invalid"),
            }
        }
    }
    if paths.is_empty() {
        if matches!(name.to_ascii_lowercase().as_str(), "glob" | "grep") {
            paths.push(".".into());
        } else {
            return Err("payload_invalid");
        }
    }
    Ok((access, Input::Paths(paths)))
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
    !value.is_empty()
        && value.len() <= 160
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b':'))
}

fn field<'a>(args: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

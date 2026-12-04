# Guard hook fixtures

## Claude Code 2.1.332

These files record `PreToolUse` stdin from Windows scratch sessions. The machine-specific paths were replaced. Replay harnesses can set `cwd` and `tool_input.file_path` to a temporary worktree.

| Fixture | Recorded call |
| --- | --- |
| `claude/read.json` | A parent `Read` using the invocation hook. |
| `claude/agent-start.json` | A parent `Agent` call that launched a native subagent. |
| `claude/agent-read.json` | The subagent's `Read`, with the parent's `session_id` and a distinct `agent_id`. |
| `claude/crash-read.json`, `claude/timeout-read.json`, `claude/malformed-read.json` | Parent calls that Claude allowed after synthetic hook failures under the default failure setting. |
| `claude/deny-read.json` | The parent call Claude blocked when the synthetic hook exited 2. |

The failure fixtures record the tool request. The synthetic scratch hook supplied the failure separately. The native subagent fixture was captured against the Claude service. The separate settings merge control used a scripted loopback provider to keep the scratch account credential-free.

## Native subagent coverage

| CLI | Coverage | Recorded child and replay result |
| --- | --- | --- |
| Claude Code | covered | `claude/agent-read.json` records the native Agent child's `Read`. The release guard allowed it and recorded the child's `agent_id` as `subagent_id`. |
| Codex | covered | `codex/agent-v2-shell.json` records a native child's `Bash` call in a per-process hook. The guard logged the child ID and denied a replayed write under protected session state. The original probe also recorded a denied shell call in `codex/agent-v2-denied-shell.json`. |
| Antigravity | covered | `agy/agent-start.json` establishes the seat's root conversation. `agy/agent-shell.json` records the native child's `run_command`. The guard logged the child's distinct conversation ID as `subagent_id` and denied the replayed protected-state write. |

Run `python -B src-tauri/src/guard/fixtures/replay.py <hive-guard-executable> --scratch <existing-scratch-directory>` with the built release guard. Replay retains the recorded tool inputs and child identifiers. It relocates fixture paths into temporary directories and checks the hook decisions against the recorded ledger rows.

The captured runs cover Claude Code's native Agent tool, Codex TUI and exec, and Antigravity's default native subagent workspace. This fixture gate does not cover Claude Workflow, the experimental Codex app-server path, or Antigravity's branch/shared subagent workspaces.

## Antigravity CLI 1.5.21 plan mode

| Fixture | Recorded call |
| --- | --- |
| `agy/plan-mode-exit.json` | The orchestrator profile starts in plan mode and calls `exit_plan_mode` with inline Markdown. The companion `neon-no-enter-tool.stream.ndjson` capture reported `NO_ENTER_TOOL`. There is no enter-plan-mode tool in these captures. |

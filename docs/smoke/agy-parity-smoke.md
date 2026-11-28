# Antigravity (`agy`) Parity & Per-Lane Model Preferences — Post-Merge Live Smoke

> **Operator-run only, after merge and `/hive-ship` install (H1).**
> Never run this against a live production hive or while rebuilding/restarting an active `hive-manager.exe` instance.

**Scope:** Verifies #475 end-to-end on the installed Hive Manager desktop build across one mixed-vendor hive (`1` Codex principal + `2` Antigravity principals, one of them on an orchestrator preset) driven by `~/.claude/model-preferences.json`.

---

## Prerequisites

1. The #475 PR is merged and installed via `/hive-ship` (version `0.75.0`).
2. `agy` CLI (`>= 1.5.19`) and `codex` CLI are installed and authenticated on the operator machine.
3. `~/.claude/model-preferences.json` (`schema_version: 1`) exists and contains valid entries for `principal_design` and `principal_mechanical_or_large`.
4. A disposable test Git repository (e.g., `D:\hive-smoke-test`) with at least one commit on `main`.
5. No other critical hive is disrupted by running a smoke session on port `18800`.

### Target Smoke Lineup

Launch one Hive session (`<SESSION_ID>`) in the disposable test repository with **three coding principals** (plus Queen):

| Seat | CLI | Model / Preset | Role / Purpose |
|---|---|---|---|
| **P1 (`worker-1`)** | `codex` | `gpt-6.2-sol` (high reasoning effort) | Codex baseline parity check |
| **P2 (`worker-2`)** | `antigravity` | `gemini-4-neon-high` | Standard Gemini 4 `agy` seat (`history.jsonl` + pre-trust + env) |
| **P3 (`worker-3`)** | `antigravity` | `gemini-pro-orchestrator` (or `gemini-pro-orchestrator-neon`) | R7 Phase 1 orchestrator preset seat |

*(Before launching, confirm in the launch UI that the preference summary card displays the resolved lineup, the `~/.claude/model-preferences.json` source path, any resolver warnings, and the `"plans, then executes"` hint on `gemini-pro-orchestrator*` presets.)*

---

## Numbered Pass / Fail Checks

Record **PASS** or **FAIL** for each check in the sign-off table below.

### Check 1 — Spawn (CLI, Model, and Flags Match Snapshot / Lineup)

**Procedure:**
1. Launch the smoke hive and wait until all three workers reach `Running` / active status.
2. Query the session's workers:
   ```powershell
   curl.exe -fsS "http://localhost:18800/api/sessions/<SESSION_ID>/workers" | ConvertFrom-Json | ConvertTo-Json -Depth 6
   ```

**Pass Criteria:**
- `worker-1` spawned with `cli = "codex"`, `model = "gpt-6.2-sol"`.
- `worker-2` spawned with `cli = "antigravity"`, `model = "gemini-4-neon-high"`.
- `worker-3` spawned with `cli = "antigravity"`, `model = "gemini-pro-orchestrator"` (or `"gemini-pro-orchestrator-neon"`).
- All three principals start executing their initial tasks without manual CLI flags intervention.

---

### Check 2 — No Folder-Trust Prompt (`agy` & `codex` Pre-Trust)

**Procedure:**
1. Wait **2–3 minutes** after spawn so Codex's delayed startup trust prompt window (`90–115 s`) and Antigravity's startup have settled.
2. Inspect each worker's status and PTY snapshot:
   ```powershell
   foreach ($seat in @("worker-1", "worker-2", "worker-3")) {
     $agentId = "<SESSION_ID>-$seat"
     Write-Host "=== $agentId ==="
     curl.exe -fsS "http://localhost:18800/api/sessions/<SESSION_ID>/agents/$agentId/pty-snapshot"
   }
   ```
3. On the two `agy` seats (`worker-2`, `worker-3`), verify their private agent state directory contains `agy-trust-settings.json` with `trustedWorkspaces` pointing to the seat's worktree, and verify `~/.gemini/antigravity-cli/settings.json` was **not** modified by Hive Manager.

**Pass Criteria:**
- None of `worker-1`, `worker-2`, or `worker-3` enters `WaitingForInput("trust_prompt")`.
- None of the decoded PTY snapshots contains `"Do you trust the contents of this project?"` or `"Trust this folder?"`.
- Both `agy` seats receive exactly one `--settings <path>\agy-trust-settings.json` argument and `~/.gemini/antigravity-cli/settings.json` mtime is unchanged by Hive Manager.

---

### Check 3 — `AGY_CLI_DISABLE_AUTO_UPDATE=true` in Process Environment

**Procedure:**
1. Inspect the environment block of the running `agy.exe` child processes spawned for `worker-2` and `worker-3` (via **Process Explorer** → Process Properties → Environment tab, or an elevated/same-user Win32 PEB inspection script / Sysinternals `strings` / debug log).
2. Example PowerShell check for matching `agy` PIDs and command lines:
   ```powershell
   Get-CimInstance Win32_Process -Filter "Name = 'agy.exe'" |
     Select-Object ProcessId, ParentProcessId, CommandLine | Format-List
   ```
   Then verify in Process Explorer (or `procexp64.exe`) that each Hive-spawned `agy.exe` process has `AGY_CLI_DISABLE_AUTO_UPDATE=true` in its environment block.

**Pass Criteria:**
- Every Hive-spawned `agy.exe` process (`worker-2` and `worker-3`) has `AGY_CLI_DISABLE_AUTO_UPDATE=true` (literally `"true"`, not `"1"` and not unset).
- No visible `PseudoConsoleWindow` auto-updater popup opens during the smoke run.

---

### Check 4 — Inject Returns `transcript-confirmed`

**Procedure:**
1. Wait until `worker-2` (standard `agy`) and `worker-3` (orchestrator `agy`) are **idle** at the composer prompt (not actively generating).
2. Send an inject to `worker-2` (and optionally `worker-3`) and inspect the response JSON:
   ```powershell
   $sessionId = '<SESSION_ID>'
   $body = @{
     target_agent_id = "$sessionId-worker-2"
     message = 'Smoke ping: reply ACK on the shared channel and stay ready.'
   } | ConvertTo-Json -Compress
   $body | curl.exe -fsS -X POST "http://localhost:18800/api/sessions/$sessionId/inject" `
     -H 'Content-Type: application/json' --data-binary '@-'
   ```
   If the composer was busy, `agy 1.5.19` can record the queued message in `history.jsonl` at Enter. A matching row in that case yields `transcript-pending-busy` with `submit_confirmed: null`.

**Pass Criteria:**
- Response returns HTTP `200` with:
  - `"submit_confirmed": true`
  - `"submit_confirmation_basis": "transcript-confirmed"`
  - `"submit_confirmation_source": "transcript"`
- `worker-2` receives and acts on the injected message without requiring a manual flush.
- `~/.gemini/antigravity-cli/history.jsonl` was only read by Hive Manager (not written, truncated, or moved by Hive Manager).

---

### Check 5 — `completed` Heartbeat from Both `agy` Principals

**Procedure:**
1. Assign a small work-graph node to `worker-2` and `worker-3` (or instruct each via initial task / inject to complete its assigned node `T-smoke-2` / `T-smoke-3` and send a `completed` heartbeat with `completed_nodes`).
2. Verify the durable completion log and worker statuses:
   ```powershell
   Get-Content "$env:APPDATA\hive-manager\sessions\<SESSION_ID>\state\work-graph-completions.jsonl"
   curl.exe -fsS "http://localhost:18800/api/sessions/<SESSION_ID>/workers"
   ```

**Pass Criteria:**
- Both `worker-2` (`gemini-4-neon-high`) and `worker-3` (`gemini-pro-orchestrator*`) successfully POST `status: "completed"` heartbeats with `completed_nodes`.
- `work-graph-completions.jsonl` records both completions with `provenance: "heartbeat"`.
- Neither agent hits a false `Completed` signal on intermediate text like `"Finished reading task.md"` nor misses `"Error: task failed; cleanup finished"`.

---

### Check 6 — Model Preferences Snapshot Visible in `GET /api/sessions/{id}`

**Procedure:**
1. Query both the session detail endpoint and the session-scoped preferences endpoint:
   ```powershell
   curl.exe -fsS "http://localhost:18800/api/sessions/<SESSION_ID>" | ConvertFrom-Json |
     Select-Object id, -ExpandProperty model_preferences_snapshot | ConvertTo-Json -Depth 6
   curl.exe -fsS "http://localhost:18800/api/model-preferences?session_id=<SESSION_ID>"
   ```

**Pass Criteria:**
- `GET /api/sessions/<SESSION_ID>` includes a populated `model_preferences_snapshot` object (`source.kind == "file"`, `source.path`, `source.contentSha256`, `roles`, `defaultLineup`, `sessionPrincipal`, `warnings`).
- `GET /api/model-preferences?session_id=<SESSION_ID>` returns the matching session snapshot (`snapshotAt` non-null).
- *(Optional mid-hive stability check)*: Temporarily note `contentSha256`, verify an in-session spawn without explicit `cli`/`model` still resolves from the snapshot rather than re-reading any out-of-band file change.

---

## Sign-Off Table

| # | Check | Result (`PASS` / `FAIL`) | Notes / Observed Evidence |
|---|---|---|---|
| 1 | Spawn (`1` codex + `2` agy incl. orchestrator) | | |
| 2 | No folder-trust prompt (`2–3 min` post-spawn) | | |
| 3 | `AGY_CLI_DISABLE_AUTO_UPDATE=true` in env | | |
| 4 | Inject returns `transcript-confirmed` | | |
| 5 | `completed` heartbeat recorded (`agy` principals) | | |
| 6 | `model_preferences_snapshot` in `GET /api/sessions/{id}` | | |

## Teardown

1. Stop and close the smoke session `<SESSION_ID>` from the Hive Manager UI (or `POST /api/sessions/<SESSION_ID>/close`).
2. Remove the disposable repository `D:\hive-smoke-test` once verified.

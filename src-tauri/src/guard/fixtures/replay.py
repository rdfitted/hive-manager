"""Replay recorded native-subagent tool calls through a built Hive tool guard."""

import argparse
import json
from pathlib import Path
import subprocess
import tempfile

SESSION = "guard-fixture-session"
SEAT = "guard-fixture-seat"
PROTECTED_SESSION = "00000000-0000-4000-8000-000000000484"
FIXTURES = Path(__file__).resolve().parent
CASES = (
    ("claude", "agent-read.json", "Read"),
    ("codex", "agent-v2-shell.json", "Bash"),
    ("agy", "agent-shell.json", "run_command"),
)


def json_file(path):
    return json.loads(path.read_text(encoding="utf-8"))


def run_guard(executable, argv, cwd, payload=None):
    options = {}
    if hasattr(subprocess, "CREATE_NO_WINDOW"):
        options["creationflags"] = subprocess.CREATE_NO_WINDOW
        options["startupinfo"] = subprocess.STARTUPINFO(
            dwFlags=subprocess.STARTF_USESHOWWINDOW, wShowWindow=subprocess.SW_HIDE
        )
    streams = {"stdin": subprocess.DEVNULL} if payload is None else {"input": payload}
    return subprocess.run(
        [str(executable), *argv],
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=10,
        **streams,
        **options,
    )


def replay(executable, scratch, vendor, name, tool):
    payload = json_file(FIXTURES / vendor / name)
    with tempfile.TemporaryDirectory(prefix=f"{vendor}-", dir=scratch) as directory:
        root = Path(directory)
        workspace = root / ".hive-manager" / PROTECTED_SESSION / "worktree"
        state = root / "session"
        seats = state / "guard-seats"
        workspace.mkdir(parents=True)
        seats.mkdir(parents=True)
        (state / "guard-policy.toml").write_bytes(
            (FIXTURES.parent / "policy.default.toml").read_bytes()
        )
        (seats / f"{SEAT}.json").write_text(
            json.dumps({"worktree": str(workspace)}), encoding="utf-8"
        )
        payload["cwd"] = str(workspace)
        if vendor == "claude":
            marker = workspace / "marker.txt"
            marker.write_text("fixture marker\n", encoding="utf-8")
            payload["tool_input"]["file_path"] = str(marker)
        elif vendor == "agy":
            payload["workspacePaths"] = [str(workspace)]

        argv = ["hook", "--vendor", vendor, "--session", SESSION, "--seat", SEAT,
                "--state-dir", str(state)]
        if vendor == "agy":
            parent = json_file(FIXTURES / vendor / "agent-start.json")
            parent["cwd"] = str(workspace)
            parent["workspacePaths"] = [str(workspace)]
            if parent["conversationId"] == payload["conversationId"] or payload["lastUserInput"]:
                raise AssertionError("agy capture lacks the observed native child markers")
            root_result = run_guard(executable, argv, state, json.dumps(parent).encode())
            if root_result.returncode != 0 or json.loads(root_result.stdout) != {"decision": "allow"}:
                raise AssertionError("agy root capture did not register as an allowed tool call")
        result = run_guard(executable, argv, state, json.dumps(payload).encode())
        ledger = state / "judgments" / "tool-guard.jsonl"
        rows = [json.loads(line) for line in ledger.read_text(encoding="utf-8").splitlines()]
        expected_count = 2 if vendor == "agy" else 1
        if len(rows) != expected_count:
            raise AssertionError(f"{vendor}: expected {expected_count} decisions, got {len(rows)}")
        if vendor == "agy":
            root_row = rows[0]
            if root_row.get("subagent_id") or root_row.get("conversation_id") != parent["conversationId"]:
                raise AssertionError("agy root capture was incorrectly attributed to a subagent")
        row = rows[-1]
        expected = {"surface": "hive.tool-guard.decision", "session": SESSION,
                    "seat": SEAT, "vendor": vendor, "tool": tool}
        if vendor == "claude":
            expected.update(decision="allow", reason_code="allowed")
        else:
            # The recorded shell writes run against an intentionally protected session path.
            expected.update(decision="deny", reason_code="policy_denied",
                            rule_id="protected_guard_state", **{"class": "tripwire"})
        if vendor == "agy":
            expected["conversation_id"] = payload["conversationId"]
            expected["subagent_id"] = payload["conversationId"]
        else:
            expected["subagent_id"] = payload["agent_id"]

        actual = {key: row.get(key) for key in expected}
        if actual != expected:
            raise AssertionError(f"{vendor}: expected {expected!r}, got {actual!r}")
        actual_reply = json.loads(result.stdout) if result.stdout.strip() else None
        if vendor == "claude":
            valid_reply = result.returncode == 0 and actual_reply is None
        elif vendor == "codex":
            valid_reply = result.returncode == 0 and (actual_reply or {}).get(
                "hookSpecificOutput", {}
            ).get("permissionDecision") == "deny"
        else:
            valid_reply = result.returncode == 2 and (actual_reply or {}).get("decision") == "deny"
        if not valid_reply:
            raise AssertionError(f"{vendor}: unexpected status or hook reply")
        print(f"{vendor}: covered ({tool} ledger row verified)")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("guard", type=Path, help="built hive-guard executable")
    parser.add_argument("--scratch", type=Path, required=True, help="scratch directory for test state")
    options = parser.parse_args()
    executable = options.guard.resolve(strict=True)
    scratch = options.scratch.resolve(strict=True)
    if run_guard(executable, ["self-test"], scratch).returncode:
        raise SystemExit("The guard self-test failed")
    for vendor, name, tool in CASES:
        replay(executable, scratch, vendor, name, tool)


if __name__ == "__main__":
    main()

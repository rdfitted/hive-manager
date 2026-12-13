"""Local replay must not inherit the GitHub credential or host daemon socket."""
import hashlib
import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("local_gate", Path(__file__).with_name("check.py"))
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)


class ReplayIsolationTests(unittest.TestCase):
    def test_actual_replay_disables_credential_fallback_and_daemon_mount(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "scripts").mkdir()
            config = {"repository": "owner/repo", "jobs": [{"workflow": "ci.yml", "job": "test"}],
                      "hosted_only": []}
            (root / "scripts/local-gate.json").write_text(json.dumps(config), encoding="utf-8")
            (root / "ci.yml").write_text("jobs: {}", encoding="utf-8")
            pr = {"head": {"sha": "abc", "repo": {"full_name": "owner/repo"}},
                  "base": {"sha": "base", "ref": "main", "repo": {"full_name": "owner/repo"}}}
            replay = []

            def run(args, cwd=None):
                if args[:3] == ["git", "status", "--porcelain"]:
                    return b""
                if args[:3] == ["git", "rev-parse", "HEAD"]:
                    return b"abc"
                if args[:3] == ["git", "rev-parse", "--absolute-git-dir"]:
                    return str(root / ".git").encode()
                if args[:2] == ["gh", "api"]:
                    return json.dumps(pr).encode()
                if args == ["act", "--version"]:
                    return b"act test"
                if args[:2] == ["act", "pull_request"]:
                    replay.append(args)
                    return b"Job succeeded"
                raise AssertionError(args)

            with patch.dict("os.environ", dict(ISOLATED_GATE_ENV, LOCAL_GATE_TEMP_DIR=str(root / "gate-tmp")), clear=False), \
                    patch.object(gate, "ROOT", root), patch.object(gate, "run", side_effect=run), \
                    patch.object(gate.shutil, "which", side_effect=lambda name: "act" if name == "act" else None), \
                    patch.object(gate, "snapshot_checkout", return_value=root), \
                    patch.object(gate, "ensure_disk_space"), \
                    patch.object(Path, "home", return_value=root), \
                    patch.object(sys, "argv", ["check.py", "--pr", "1"]):
                gate.main()
            self.assertEqual(len(replay), 1)
            args = replay[0]
            self.assertEqual(args[args.index("--secret") + 1], "GITHUB_TOKEN=")
            self.assertEqual(args[args.index("--env") + 1], "GITHUB_TOKEN=")
            self.assertEqual(args[args.index("--container-daemon-socket") + 1], "-")


    def test_snapshot_excludes_global_ignored_files_and_local_git_config(self):
        with tempfile.TemporaryDirectory() as temp:
            temp = Path(temp)
            source = temp / "source"
            source.mkdir()
            prefix = ["git", "-C", str(source)]
            gate.run(prefix + ["init"])
            gate.run(prefix + ["config", "user.name", "Gate Test"])
            gate.run(prefix + ["config", "user.email", "gate@example.invalid"])
            ignore = temp / "global-ignore"
            ignore.write_text(".private-token\n", encoding="utf-8")
            gate.run(prefix + ["config", "core.excludesFile", str(ignore)])
            (source / "tracked.txt").write_bytes(b"committed\n")
            gate.run(prefix + ["add", "tracked.txt"])
            gate.run(prefix + ["-c", "commit.gpgsign=false", "-c", "core.hooksPath=",
                               "commit", "-m", "fixture"])
            (source / ".private-token").write_text("not-a-real-secret", encoding="utf-8")
            self.assertEqual(gate.run(prefix + ["status", "--porcelain"]).strip(), b"")
            sha = gate.run(prefix + ["rev-parse", "HEAD"]).decode().strip()
            with patch.object(gate, "ROOT", source):
                snapshot = gate.snapshot_checkout(temp, sha, sha, "main", "owner/repo")
            self.assertFalse((snapshot / ".private-token").exists())
            self.assertEqual((snapshot / "tracked.txt").read_bytes(), b"committed\n")
            config = (snapshot / ".git/config").read_text()
            self.assertNotIn("excludesfile", config.lower())
            self.assertNotIn(str(ignore), config)


STARTUP = 'time="2026-11-25T15:22:10-05:00" level=info msg="Start server on http://192.168.1.100:40001"\n'
BIND_FAILURE = ("act failed\n" + STARTUP +
                'time="2026-11-25T15:22:10-05:00" level=fatal msg="listen tcp 192.168.1.100:40001: bind: '
                'Only one usage of each socket address (protocol/network address/port) is normally permitted."\n')


class ArtifactPortTests(unittest.TestCase):
    """Concurrent gates must not share act's default artifact-server port."""

    def replay(self, outcomes, ports=None):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / "scripts").mkdir()
            config = {"repository": "owner/repo", "jobs": [{"workflow": "ci.yml", "job": "test"}],
                      "hosted_only": []}
            (root / "scripts/local-gate.json").write_text(json.dumps(config), encoding="utf-8")
            (root / "ci.yml").write_text("jobs: {}", encoding="utf-8")
            pr = {"head": {"sha": "abc", "repo": {"full_name": "owner/repo"}},
                  "base": {"sha": "base", "ref": "main", "repo": {"full_name": "owner/repo"}}}
            replay = []

            def run(args, cwd=None):
                if args[:3] == ["git", "status", "--porcelain"]:
                    return b""
                if args[:3] == ["git", "rev-parse", "HEAD"]:
                    return b"abc"
                if args[:3] == ["git", "rev-parse", "--absolute-git-dir"]:
                    return str(root / ".git").encode()
                if args[:2] == ["gh", "api"]:
                    return json.dumps(pr).encode()
                if args == ["act", "--version"]:
                    return b"act test"
                if args[:2] == ["act", "pull_request"]:
                    replay.append(args)
                    outcome = outcomes.pop(0)
                    if isinstance(outcome, Exception):
                        raise outcome
                    return outcome
                raise AssertionError(args)

            free_port = patch.object(gate, "free_port", side_effect=ports) if ports else patch.object(gate, "free_port", wraps=gate.free_port)
            with patch.dict("os.environ", dict(ISOLATED_GATE_ENV, LOCAL_GATE_TEMP_DIR=str(root / "gate-tmp")), clear=False), \
                    patch.object(gate, "ROOT", root), patch.object(gate, "run", side_effect=run), \
                    patch.object(gate.shutil, "which", side_effect=lambda name: "act" if name == "act" else None), \
                    patch.object(gate, "snapshot_checkout", return_value=root), \
                    patch.object(gate, "ensure_disk_space"), \
                    patch.object(Path, "home", return_value=root), \
                    patch.object(sys, "argv", ["check.py", "--pr", "1"]), free_port:
                try:
                    gate.main()
                finally:
                    self.replayed = replay
                    report = root / ".git" / "local-gate-evidence.json"
                    self.evidence = json.loads(report.read_text(encoding="utf-8")) if report.exists() else None
                    log = self.evidence and self.evidence["jobs"][0].get("failed_attempt_log")
                    self.failed_attempt_text = Path(log).read_text(encoding="utf-8") if log else None
        return [int(args[args.index("--artifact-server-port") + 1]) for args in self.replayed]

    def test_replay_gets_an_os_assigned_artifact_server_port(self):
        self.assertEqual(len(self.replay([b"Job succeeded"])), 1)
        self.assertGreater(gate.free_port(), 0)

    def test_retries_once_with_a_new_port_on_a_bind_failure(self):
        self.assertEqual(self.replay([RuntimeError(BIND_FAILURE), b"Job succeeded"], ports=[40001, 40002]),
                         [40001, 40002])
        job = self.evidence["jobs"][0]
        self.assertEqual(job["failed_attempt_port"], 40001)
        self.assertTrue(self.failed_attempt_text.startswith("act failed"))
        self.assertEqual(job["failed_attempt_output_sha256"],
                         hashlib.sha256(self.failed_attempt_text.encode("utf-8")).hexdigest())

    def test_job_level_address_in_use_is_not_retried(self):
        # act logs the chosen port on every normal startup; an unrelated EADDRINUSE must not retry.
        failure = RuntimeError(STARTUP + "[CI/test]   | npm test: Error: listen EADDRINUSE: address already in use :::3000\n"
                               "[CI/test]   | listen tcp 127.0.0.1:3000: bind: address already in use\n")
        with self.assertRaises(RuntimeError):
            self.replay([failure, b"Job succeeded"], ports=[40001, 40002])
        self.assertEqual(len(self.replayed), 1)

    def test_job_output_that_quotes_the_listener_error_is_not_retried(self):
        quoted = "".join("[CI/test]   | " + line for line in BIND_FAILURE.splitlines(True)[1:])
        with self.assertRaises(RuntimeError):
            self.replay([RuntimeError(STARTUP + quoted), b"Job succeeded"], ports=[40001, 40002])
        self.assertEqual(len(self.replayed), 1)

    def test_listener_message_quoted_mid_log_is_not_retried(self):
        # e.g. a multi-line step name: later lines carry no job prefix, but the log goes on after them.
        mid_log = STARTUP + BIND_FAILURE.splitlines(True)[-1] + "[CI/test]   \u274c  Failure - Main Tests\n"
        with self.assertRaises(RuntimeError):
            self.replay([RuntimeError(mid_log), b"Job succeeded"], ports=[40001, 40002])
        self.assertEqual(len(self.replayed), 1)

    def test_bind_failure_on_a_different_port_is_not_retried(self):
        other = BIND_FAILURE.replace("40001", "40009")
        with self.assertRaises(RuntimeError):
            self.replay([RuntimeError(other), b"Job succeeded"], ports=[40001, 40002])
        self.assertEqual(len(self.replayed), 1)


ISOLATED_GATE_ENV = {
    "AGENT_SCRATCH_DIR": "",
    "LOCAL_GATE_TEMP_DIR": "",
    "ACT_ACTION_CACHE_DIR": "",
    "ACT_CACHE_SERVER_DIR": "",
    "LOCAL_GATE_MIN_FREE_GB": "",
    "LOCAL_GATE_HARD_MIN_FREE_GB": "",
}


class DiskHygieneTests(unittest.TestCase):
    """Local gate must stay off C:, clean up on failure/read-only files, and enforce low-disk guard."""

    def test_managed_gate_dir_cleans_readonly_files_and_tarballs_on_failure(self):
        import os
        import stat
        created = []
        with tempfile.TemporaryDirectory() as parent:
            with self.assertRaises(RuntimeError):
                with gate.managed_gate_dir(Path(parent)) as temp:
                    created.append(temp)
                    pack = temp / "checkout" / ".git" / "objects" / "pack"
                    pack.mkdir(parents=True)
                    ro = pack / "pack-test.pack"
                    ro.write_bytes(b"packdata")
                    os.chmod(ro, stat.S_IREAD)
                    act_tmp = temp / "act-tmp"
                    act_tmp.mkdir()
                    (act_tmp / "act123456789").write_bytes(b"tarball")
                    raise RuntimeError("simulated gate failure")
            self.assertEqual(len(created), 1)
            self.assertFalse(created[0].exists(), "gate temp dir must be deleted after failure")

    def test_gate_temp_parent_and_act_cache_args_honor_env(self):
        with tempfile.TemporaryDirectory() as scratch:
            env = dict(ISOLATED_GATE_ENV, AGENT_SCRATCH_DIR=scratch)
            with patch.dict("os.environ", env, clear=False):
                parent = gate.gate_temp_parent()
                self.assertEqual(parent, (Path(scratch) / "local-gate").resolve())
                self.assertTrue(parent.is_dir())
                cache_args = gate.act_cache_args()
                self.assertIn("--action-cache-path", cache_args)
                self.assertIn("--cache-server-path", cache_args)
                self.assertEqual(
                    Path(cache_args[cache_args.index("--action-cache-path") + 1]),
                    (Path(scratch) / "act-cache" / "actions").resolve(),
                )

    def test_replay_routes_act_temp_into_gate_dir_and_restores_env(self):
        import os
        with tempfile.TemporaryDirectory() as temp:
            temp_path = Path(temp)
            (temp_path / "checkout").mkdir()
            (temp_path / "checkout" / "ci.yml").write_text("jobs: {}", encoding="utf-8")
            (temp_path / "event.json").write_text("{}", encoding="utf-8")
            (temp_path / "empty").write_text("", encoding="utf-8")
            logs = temp_path / "logs"
            logs.mkdir()
            seen_temp = []
            orig_temp = os.environ.get("TEMP")

            def fake_run(args, cwd=None):
                seen_temp.append(os.environ.get("TEMP"))
                return b"Job succeeded"

            with patch.dict("os.environ", ISOLATED_GATE_ENV, clear=False), \
                    patch.object(gate, "run", side_effect=fake_run):
                gate.replay_jobs([{"workflow": "ci.yml", "job": "test"}], temp_path, logs)
            self.assertEqual(seen_temp, [str(temp_path / "act-tmp")])
            self.assertEqual(os.environ.get("TEMP"), orig_temp)

    def test_low_disk_guard_skips_janitor_above_20gb(self):
        with patch.dict("os.environ", ISOLATED_GATE_ENV, clear=False), \
                patch.object(gate, "disk_free_bytes", return_value=25 * 1024 ** 3), \
                patch.object(gate, "run_janitor") as janitor:
            gate.ensure_disk_space()
            janitor.assert_not_called()

    def test_low_disk_guard_runs_janitor_under_20gb_and_passes_above_10gb(self):
        with patch.dict("os.environ", ISOLATED_GATE_ENV, clear=False), \
                patch.object(gate, "disk_free_bytes", side_effect=[15 * 1024 ** 3, 22 * 1024 ** 3, 22 * 1024 ** 3]), \
                patch.object(gate, "run_janitor", return_value=True) as janitor:
            gate.ensure_disk_space()
            janitor.assert_called_once()

    def test_low_disk_guard_fails_fast_under_10gb_after_janitor(self):
        with patch.dict("os.environ", ISOLATED_GATE_ENV, clear=False), \
                patch.object(gate, "disk_free_bytes", side_effect=[8 * 1024 ** 3, 9 * 1024 ** 3]), \
                patch.object(gate, "run_janitor", return_value=True) as janitor:
            with self.assertRaises(SystemExit) as ctx:
                gate.ensure_disk_space()
            janitor.assert_called_once()
            self.assertIn("Refusing to start local gate", str(ctx.exception))

    def test_cleanup_run_containers_removes_job_service_volumes_and_network(self):
        with tempfile.TemporaryDirectory() as parent:
            snapshot = Path(parent) / "local-gate-run42" / "checkout"
            snapshot.mkdir(parents=True)
            expected_wd = gate._to_act_container_path(str(snapshot.resolve()))
            other_wd = gate._to_act_container_path(str((Path(parent) / "local-gate-other" / "checkout").resolve()))
            job_name = "act-CI-test-deadbeef"
            net_name = f"{job_name}-test-network"
            job_mounts = json.dumps([
                {"Type": "volume", "Name": job_name, "Destination": expected_wd},
                {"Type": "volume", "Name": f"{job_name}-env", "Destination": "/var/run/act"},
                {"Type": "volume", "Name": "act-toolcache", "Destination": "/opt/hostedtoolcache"},
            ])
            svc1_mounts = json.dumps([])
            svc2_mounts = json.dumps([])
            other_mounts = json.dumps([
                {"Type": "volume", "Name": "act-other-1234", "Destination": other_wd},
            ])
            step_mounts = json.dumps([
                {"Type": "volume", "Name": job_name, "Destination": "/github/workspace"},
            ])
            inspect_stdout = "\n".join([
                f"cid-job\t/{job_name}\t{expected_wd}\thost\t{job_mounts}",
                f"cid-svc1\t/{job_name}-postgres\t/\t{net_name}\t{svc1_mounts}",
                f"cid-step\t/act-step-action-9999\t/github/workspace\thost\t{step_mounts}",
                f"cid-foreign\t/debug-helper\t/data\t{net_name}\t{svc2_mounts}",
                f"cid-foreign-act\t/act-unrelated-helper\t/data\t{net_name}\t{svc2_mounts}",
                f"cid-other\t/act-other-1234\t{other_wd}\thost\t{other_mounts}",
            ]).encode("utf-8")

            calls = []

            def fake_run(cmd, **kwargs):
                calls.append(cmd)
                if cmd == ["docker", "ps", "-aq"]:
                    return type("R", (), {"returncode": 0, "stdout": b"cid-job\ncid-svc1\ncid-step\ncid-foreign\ncid-foreign-act\ncid-other\n"})()
                if cmd[:2] == ["docker", "inspect"]:
                    return type("R", (), {"returncode": 0, "stdout": inspect_stdout})()
                return type("R", (), {"returncode": 0, "stdout": b""})()

            with patch.object(gate.shutil, "which", return_value="docker"), \
                    patch.object(gate.subprocess, "run", side_effect=fake_run):
                gate._cleanup_run_containers(snapshot)

            self.assertIn(["docker", "rm", "-f", "-v", "cid-job", "cid-svc1", "cid-step"], calls)
            self.assertIn(["docker", "volume", "rm", "-f", job_name, f"{job_name}-env"], calls)
            self.assertIn(["docker", "network", "rm", net_name], calls)
            for cmd in calls:
                self.assertNotIn("cid-foreign", cmd[2:] if cmd[:2] == ["docker", "rm"] else [])
                self.assertNotIn("cid-foreign-act", cmd[2:] if cmd[:2] == ["docker", "rm"] else [])
                self.assertNotIn("cid-other", cmd[2:] if cmd[:2] == ["docker", "rm"] else [])
                self.assertNotIn("act-toolcache", cmd)

    def test_cleanup_run_containers_survives_partial_inspect_failure(self):
        import subprocess
        with tempfile.TemporaryDirectory() as parent:
            snapshot = Path(parent) / "local-gate-run99" / "checkout"
            snapshot.mkdir(parents=True)
            expected_wd = gate._to_act_container_path(str(snapshot.resolve()))
            job_name = "act-CI-test-cafebabe"
            job_mounts = json.dumps([
                {"Type": "volume", "Name": job_name, "Destination": expected_wd},
            ])
            inspect_stdout = f"cid-job\t/{job_name}\t{expected_wd}\thost\t{job_mounts}\n".encode("utf-8")

            calls = []
            stderr_modes = []

            def fake_run(cmd, **kwargs):
                calls.append(cmd)
                stderr_modes.append(kwargs.get("stderr"))
                if cmd == ["docker", "ps", "-aq"]:
                    return type("R", (), {"returncode": 0, "stdout": b"cid-gone\ncid-job\n"})()
                if cmd[:2] == ["docker", "inspect"]:
                    return type("R", (), {"returncode": 1, "stdout": inspect_stdout})()
                return type("R", (), {"returncode": 0, "stdout": b""})()

            with patch.object(gate.shutil, "which", return_value="docker"), \
                    patch.object(gate.subprocess, "run", side_effect=fake_run):
                gate._cleanup_run_containers(snapshot)

            self.assertEqual(stderr_modes[:2], [subprocess.DEVNULL, subprocess.DEVNULL])
            self.assertIn(["docker", "rm", "-f", "-v", "cid-job"], calls)
            self.assertIn(["docker", "volume", "rm", "-f", job_name], calls)

    def test_run_kills_descendant_holding_stdout_after_leader_exits(self):
        script = (
            "import subprocess, sys; "
            "subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])"
        )
        orig_join = gate.threading.Thread.join

        def fast_join(self, timeout=None):
            return orig_join(self, timeout=0.3 if timeout == 5.0 else timeout)

        with patch.object(gate.threading.Thread, "join", fast_join):
            with self.assertRaisesRegex(RuntimeError, "output stream did not close"):
                gate.run([sys.executable, "-c", script])


if __name__ == "__main__":
    unittest.main()

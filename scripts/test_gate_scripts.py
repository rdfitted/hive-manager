import contextlib
import hashlib
import io
import json
import os
import tempfile
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

import check
import smoke


class ReplayGateTests(unittest.TestCase):
    def test_list_needs_no_pr_or_gate(self):
        with patch.object(check, 'gate_executable') as gate, contextlib.redirect_stdout(io.StringIO()) as out:
            check.main(['--list'])
        self.assertIn('jobs', json.loads(out.getvalue()))
        gate.assert_not_called()

    def test_plain_checkout_hashes_original_act_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checkout = root / 'checkout'
            checkout.mkdir()
            logs = root / 'logs'
            logs.mkdir()
            workflow = b'on: pull_request\r\n'
            (checkout / 'job.yml').write_bytes(workflow)
            act_output = b'raw\x00\xff\r\nJob succeeded\r\n'
            jobs = [{'workflow': 'job.yml', 'job': 'test'}]
            with (patch.object(check, 'gate_executable', return_value=None),
                  patch.object(check, 'free_port', return_value=9000),
                  patch.object(check, 'run', return_value=act_output) as run,
                  contextlib.redirect_stdout(io.StringIO()) as out):
                evidence = check.replay_with_gate(jobs, root, logs, 'a' * 40)
            self.assertIn('no heavy gate taken', out.getvalue())
            self.assertEqual(run.call_count, 1)
            self.assertEqual(Path(evidence[0]['log']).read_bytes(), act_output)
            self.assertEqual(evidence[0]['output_sha256'], hashlib.sha256(act_output).hexdigest())
            self.assertEqual(evidence[0]['workflow_sha256'], hashlib.sha256(workflow).hexdigest())

    def test_gated_replay_launches_one_wrapper_and_reads_structured_evidence(self):
        process = MagicMock()
        process.__enter__.return_value = process
        process.stdout.read1.return_value = b''
        process.wait.return_value = 0
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            evidence = [{'output_sha256': 'unchanged'}]
            (root / 'replay-jobs.json').write_text(json.dumps(evidence), encoding='utf-8')
            with (patch.object(check, 'gate_executable', return_value='hive-guard.exe'),
                  patch.object(check.subprocess, 'Popen', return_value=process) as spawn,
                  patch.object(check, 'replay_jobs') as fallback,
                  contextlib.redirect_stdout(io.StringIO()) as out):
                self.assertEqual(check.replay_with_gate([], root, root, 'a' * 40), evidence)
                process.wait.return_value = process.returncode = 124
                with self.assertRaisesRegex(RuntimeError, 'Heavy gate replay failed'):
                    check.replay_with_gate([], root, root, 'a' * 40)
            self.assertIn('hive-guard heavy gate', out.getvalue())
            self.assertEqual(spawn.call_count, 2)  # Once for each invocation, even on failure.
            command = spawn.call_args.args[0]
            self.assertEqual(command[:5], ['hive-guard.exe', 'gate', 'run', 'heavy', '--'])
            self.assertEqual(command[-3:], ['--replay-jobs', str(root), 'a' * 40])
            fallback.assert_not_called()

    def test_installed_legacy_guard_is_unavailable(self):
        result = check.subprocess.CompletedProcess([], 2, b'')
        with (patch.object(check.shutil, 'which', return_value='hive-guard.exe'),
              patch.object(check.subprocess, 'run', return_value=result)):
            self.assertIsNone(check.gate_executable())


class FrontendGateTests(unittest.TestCase):
    def test_native_npm_resolution_failure_explains_ungated_fallback(self):
        with (patch.object(smoke, 'frontend_gate', return_value='hive-guard.exe'),
              patch.object(smoke, 'native_npm_command',
                           side_effect=smoke.CouldNotRun('npm-cli.js not found')),
              patch.object(smoke, 'run_tool', return_value=(0, 'ok')) as run,
              patch.dict(os.environ, {'NODE_OPTIONS': '--trace-warnings'}),
              contextlib.redirect_stderr(io.StringIO()) as errors):
            self.assertEqual(smoke.run_frontend_build(Path('.'), 99), (0, 'ok'))
        run.assert_called_once_with(
            ['npm', 'run', 'build'], Path('.'), 99,
            env_overrides={'NODE_OPTIONS': '--trace-warnings --max-old-space-size=6144'},
        )
        self.assertIn('npm-cli.js not found', errors.getvalue())
        self.assertIn('without a medium gate', errors.getvalue())

    def test_plain_and_gated_commands_keep_existing_node_options(self):
        for guard in (None, 'hive-guard.exe'):
            with (self.subTest(guard=guard),
                  patch.dict(os.environ, {'NODE_OPTIONS': '--trace-warnings --max-old-space-size=2048'}),
                  patch.object(smoke, 'frontend_gate', return_value=guard),
                  patch.object(smoke, 'native_npm_command', return_value=['node.exe', 'npm-cli.js', 'run', 'build']) as native,
                  patch.object(smoke, 'run_tool', return_value=(0, 'ok')) as run):
                self.assertEqual(smoke.run_frontend_build(Path('.'), 99), (0, 'ok'))
                options = {'NODE_OPTIONS': '--trace-warnings --max-old-space-size=2048 --max-old-space-size=6144'}
                if guard:
                    expected = [guard, 'gate', 'run', 'medium', '--', 'node.exe', 'npm-cli.js', 'run', 'build']
                    native.assert_called_once_with()
                else:
                    expected = ['npm', 'run', 'build']
                    native.assert_not_called()
                run.assert_called_once_with(expected, Path('.'), 99, env_overrides=options)

    def test_npm_shim_resolves_to_native_node_and_cli(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            npm = root / ('npm.cmd' if os.name == 'nt' else 'npm')
            node = root / ('node.exe' if os.name == 'nt' else 'node')
            cli = root / 'node_modules/npm/bin/npm-cli.js'
            cli.parent.mkdir(parents=True)
            for file in (npm, node, cli):
                file.touch()
            with patch.object(smoke.shutil, 'which', return_value=str(npm)):
                self.assertEqual(smoke.native_npm_command(), [str(node.resolve()), str(cli.resolve()), 'run', 'build'])

    def test_environment_merge_still_excludes_api_tokens(self):
        with patch.dict(os.environ, {'KEEP_ME': 'value', 'GITHUB_TOKEN': 'fixture'}):
            options = smoke._hidden({'NODE_OPTIONS': '--max-old-space-size=6144', 'GH_TOKEN': 'fixture'})
        self.assertEqual(options['env']['KEEP_ME'], 'value')
        self.assertEqual(options['env']['NODE_OPTIONS'], '--max-old-space-size=6144')
        self.assertNotIn('GH_TOKEN', options['env'])
        self.assertNotIn('GITHUB_TOKEN', options['env'])


if __name__ == '__main__':
    unittest.main()


class SmokeKillTreeTests(unittest.TestCase):
    """A gated build's child runs in its own process group; a timeout kills it too."""

    def test_timeout_kills_descendant_process_groups_not_our_own(self):
        listing = '\n'.join([
            ' 100 1 100',      # hive-guard (the smoke's child), its own session/group
            ' 200 100 200',    # node: the gate runner's child, process_group(0)
            ' 201 200 200',    # vite under node, same group
            ' 300 200 300',    # esbuild, a further group
            ' 999 1 999',      # unrelated process
            ' 50 1 77',        # the smoke itself, in group 77
        ])
        process = MagicMock(pid=100)
        result = MagicMock(stdout=listing)
        with (patch.object(smoke.os, 'name', 'posix'),
              patch.object(smoke.signal, 'SIGKILL', 9, create=True),
              patch.object(smoke.os, 'getpgrp', return_value=77, create=True),
              patch.object(smoke.os, 'killpg', create=True) as killpg,
              patch.object(smoke.subprocess, 'run', return_value=result)):
            smoke._kill_tree(process)
        killed = [call.args[0] for call in killpg.call_args_list]
        self.assertEqual(killed[0], 100)
        self.assertEqual(sorted(killed[1:]), [200, 300])
        self.assertNotIn(999, killed)
        self.assertNotIn(77, killed)
        process.kill.assert_called_once()

    def test_unreadable_process_table_still_kills_the_root_group(self):
        process = MagicMock(pid=100)
        with (patch.object(smoke.os, 'name', 'posix'),
              patch.object(smoke.signal, 'SIGKILL', 9, create=True),
              patch.object(smoke.os, 'getpgrp', return_value=77, create=True),
              patch.object(smoke.os, 'killpg', create=True) as killpg,
              patch.object(smoke.subprocess, 'run', side_effect=OSError('no ps'))):
            smoke._kill_tree(process)
        self.assertEqual([call.args[0] for call in killpg.call_args_list], [100])

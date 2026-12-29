#!/usr/bin/env python3
"""Focused runner tests: no Rust builds, npm installs, or gate receipts."""
import importlib.machinery
import importlib.util
import pathlib
import json
import os
import shutil
import time
import subprocess
import tempfile
import unittest
from unittest.mock import patch

loader = importlib.machinery.SourceFileLoader('final_head_gate', str(pathlib.Path(__file__).resolve().parents[1] / 'bin/check'))
spec = importlib.util.spec_from_loader(loader.name, loader)
gate = importlib.util.module_from_spec(spec)
loader.exec_module(gate)


# A stand-in process has a pid that reads as 1, and `killpg(1)` signals every process
# this user has. No test may reach that, whatever the script under test does.
real_killpg = os.killpg


def guarded_killpg(group, number):
    if type(group) is not int or group <= 1 or group == os.getpgrp():
        raise AssertionError(f'a test tried to signal process group {group!r}')
    real_killpg(group, number)


gate.os.killpg = guarded_killpg


class GateTests(unittest.TestCase):
    def test_only_a_real_child_group_is_ever_signalled(self):
        for pid in (1, 0, -1, True, None, '7', os.getpgrp(), unittest.mock.MagicMock()):
            with self.subTest(pid=pid), patch.object(gate.os, 'killpg') as kill:
                process = unittest.mock.MagicMock()
                process.pid = pid
                with self.assertRaisesRegex(RuntimeError, 'refusing to signal'):
                    gate.stop_process_group(process)
                kill.assert_not_called()

    def test_real_draft_commands_without_workspace_suite_or_skips(self):
        commands = dict(gate.COMMANDS)
        self.assertEqual(len(commands), len(gate.COMMANDS))
        self.assertTrue(all('--skip' not in command for _, command in gate.COMMANDS))
        self.assertFalse(any('test' in command and '--workspace' in command for _, command in gate.COMMANDS))

    def test_exact_non_test_commands(self):
        self.assertEqual([(label, argv) for label, argv in gate.COMMANDS
                          if argv[:2] != ['cargo', 'test'] and argv[:5] != ['npm', '--prefix', 'web', 'run', 'test']], [
            ('gate-tests', ['python3', '-B', 'scripts/test_final_head_gate.py']),
            ('fmt', ['cargo', 'fmt', '--all', '--', '--check']),
            ('check', ['cargo', 'check', '--locked', '--workspace']),
            ('clippy', ['cargo', 'clippy', '--locked', '--workspace', '--all-targets', '--', '-D', 'warnings']),
            ('deny', ['cargo', 'deny', 'check']),
            ('moq-check', ['cargo', 'check', '--locked', '-p', 'multiview-cli', '--features', 'moq-output,gpl-codecs']),
            ('moq-clippy', ['cargo', 'clippy', '--locked', '-p', 'multiview-cli', '--features', 'moq-output,gpl-codecs', '--all-targets', '--', '-D', 'warnings']),
            ('web-install', ['npm', '--prefix', 'web', 'ci']),
            ('web-lint', ['npm', '--prefix', 'web', 'run', 'lint']),
            ('web-build', ['npm', '--prefix', 'web', 'run', 'build']),
            ('probe-syntax', ['node', '--check', 'web/scripts/moq-cloudflare-probe.mjs']),
            ('android-resources', ['python3', '-B', 'clients/androidtv/scripts/check_android_resources.py', 'clients/androidtv/app/src']),
        ])

    def test_exact_rust_test_commands(self):
        self.assertEqual([(label, argv) for label, argv in gate.COMMANDS if argv[:2] == ['cargo', 'test']], [
            ('moq-test', ['cargo', 'test', '--locked', '-p', 'multiview-moq', '--lib']),
            ('moq-outputs-test', ['cargo', 'test', '--locked', '-p', 'multiview-cli', '--features', 'moq-output', '--lib', 'moq_outputs::']),
            ('outgoing-including-handshake-test', ['cargo', 'test', '--locked', '-p', 'multiview-cli', '--features', 'moq-output', '--lib', 'outgoing_']),
            ('handshake-test', ['cargo', 'test', '--locked', '-p', 'multiview-cli', '--features', 'moq-output', '--lib', 'pending_outgoing_handshake']),
            ('relay-url-test', ['cargo', 'test', '--locked', '-p', 'multiview-cli', '--features', 'moq-output', '--lib', 'relay_url_file']),
            ('authority-bridge-unit-test', ['cargo', 'test', '--locked', '-p', 'multiview-control', '--features', 'moq-transport', '--example', 'abr_authority']),
            ('native-h264-http-test', ['cargo', 'test', '--locked', '-p', 'multiview-cli', '--features', 'moq-output,gpl-codecs', '--lib', 'actual_h264_pipeline_http', '--', '--test-threads=1']),
        ])

    def test_exact_vitest_path_tuples(self):
        self.assertEqual([(label, argv) for label, argv in gate.COMMANDS if argv[:5] == ['npm', '--prefix', 'web', 'run', 'test']], [
            ('web-moq-abr', ['npm', '--prefix', 'web', 'run', 'test', '--', 'src/preview/moqAbr.test.ts', 'src/preview/MoqPlayerAbr.test.tsx', '--maxWorkers=2']),
            ('web-preview', ['npm', '--prefix', 'web', 'run', 'test', '--', 'src/preview/moqConnection.test.ts', 'src/preview/moqPlayback.test.ts', 'src/preview/moqLeaseApi.test.ts', 'src/preview/MoqSelection.test.tsx', 'src/preview/PreviewSurface.test.tsx', 'src/preview/capabilities.test.ts', 'src/preview/outputPlayback.test.ts', 'src/preview/diagnostics.test.ts', 'src/preview/PreviewDiagnostics.test.tsx', '--maxWorkers=2']),
        ])
        for _, argv in gate.COMMANDS:
            for token in argv:
                if token.endswith(('.test.ts', '.test.tsx')):
                    self.assertTrue((gate.ROOT / 'web' / token).is_file(), token)

    def test_missing_openssl_fails_preflight_before_commands(self):
        for args in (['bin/check'], ['bin/check', '--validate-only']):
            with self.subTest(args=args), patch.object(gate.sys, 'argv', args), patch.object(gate, 'validate', return_value=gate.git('rev-parse', 'HEAD')), patch.object(gate, 'select_variant', return_value={'variant': 'full', 'reason': 'test preflight', 'head': gate.git('rev-parse', 'HEAD')}), patch.object(gate, 'environment', return_value={'PATH': '/missing'}), patch.object(gate.shutil, 'which', return_value=None) as which, patch.object(gate, 'execute') as execute, patch.object(gate, 'resources') as resources:
                with self.assertRaisesRegex(RuntimeError, '^required native prerequisite unavailable: openssl executable on PATH$'):
                    gate.main()
                which.assert_called_once_with('openssl', path='/missing')
                execute.assert_not_called()
                resources.assert_not_called()

    def test_available_openssl_passes_preflight(self):
        with patch.object(gate.shutil, 'which', return_value='/usr/bin/openssl'):
            gate.prerequisites({'PATH': '/usr/bin'})

    def test_dirty_tree_rejected(self):
        with patch.object(gate, 'git', return_value=' M bin/check'):
            with self.assertRaisesRegex(RuntimeError, 'clean'):
                gate.validate()

    def test_changed_head_rejected(self):
        with patch.object(gate, 'git', side_effect=['', 'new']):
            with self.assertRaisesRegex(RuntimeError, 'HEAD changed'):
                gate.validate('old')

    def test_merge_head_accepted_without_historical_chain(self):
        with patch.object(gate, 'git', side_effect=['', 'merge-head']):
            self.assertEqual(gate.validate(), 'merge-head')

    def test_environment_bounded_and_target_override_rejected(self):
        with patch.dict(gate.os.environ, {}, clear=True):
            env = gate.environment()
            self.assertEqual(env['CARGO_BUILD_JOBS'], '2')
            self.assertEqual(env['CARGO_INCREMENTAL'], '0')
        for name in ('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR'):
            with patch.dict(gate.os.environ, {name: '/other-lane'}, clear=True):
                with self.assertRaises(RuntimeError):
                    gate.environment()

    def test_timeout_budgets_are_proportional(self):
        for label in ('gate-tests', 'fmt', 'deny', 'moq-test', 'moq-outputs-test',
                      'outgoing-including-handshake-test', 'handshake-test', 'relay-url-test',
                      'authority-bridge-unit-test', 'native-h264-http-test', 'web-install',
                      'web-moq-abr', 'web-preview', 'web-lint', 'web-build', 'probe-syntax', 'android-resources'):
            self.assertEqual(gate.command_timeout(label), 600)
        for label in ('check', 'clippy', 'moq-check', 'moq-clippy'):
            self.assertEqual(gate.command_timeout(label), 1200)
        self.assertTrue(all(gate.command_timeout(label) > 0 for label, _ in gate.COMMANDS))

    def test_no_historical_evidence_or_attempt_ledger(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            directory = pathlib.Path(tmp)
            with patch.object(gate, 'COMMANDS', []), patch.object(gate, 'validate'):
                gate.execute(directory, 'head', {})
            self.assertEqual(list(directory.iterdir()), [])

    def test_real_timeout_kills_owned_descendant_and_records_failure(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            directory = pathlib.Path(tmp)
            pidfile = directory / 'child.pid'
            code = ("import subprocess,time; p=subprocess.Popen(['python3','-c',"
                    "'import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(60)']); "
                    f"open({str(pidfile)!r}, 'w').write(str(p.pid)); time.sleep(60)")
            with patch.object(gate, 'COMMANDS', [('sleep', ['python3', '-c', code])]), patch.object(gate, 'validate'), patch.object(gate, 'resources', return_value=0), patch.object(gate, 'target_bytes', return_value=0), patch.object(gate, 'command_timeout', return_value=0.3):
                with self.assertRaisesRegex(RuntimeError, 'wall timeout'):
                    gate.execute(directory, 'head', gate.os.environ.copy())
            pid = int(pidfile.read_text())
            # A killed child can briefly remain a zombie until its reaper runs.
            stat = pathlib.Path(f'/proc/{pid}/stat')

            def gone_or_zombie():
                # The process can be reaped between an existence check and the
                # read. A vanished entry is the "gone" outcome, not an error.
                try:
                    return stat.read_text().split()[2] == 'Z'
                except (FileNotFoundError, ProcessLookupError):
                    return True

            deadline = time.monotonic() + 1
            while not gone_or_zombie() and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(gone_or_zombie())
            record = json.loads((directory / 'commands.jsonl').read_text())
            self.assertEqual(record['status'], 'failed')
            self.assertIn('wall timeout', record['error'])

    def test_low_disk_fails_closed(self):
        with patch.object(gate.shutil, 'disk_usage') as usage:
            usage.return_value.free = gate.MIN_FREE - 1
            with self.assertRaisesRegex(RuntimeError, 'floor'):
                gate.resources()

    def test_disk_floor_value_and_message(self):
        self.assertEqual(gate.MIN_FREE, 60 * gate.GIB)
        with patch.object(gate.shutil, 'disk_usage') as usage:
            usage.return_value.free = 59 * gate.GIB
            with self.assertRaisesRegex(RuntimeError, 'below 60 GiB floor'):
                gate.resources()

    def test_large_target_fails_closed(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            with patch.object(gate.shutil, 'disk_usage') as usage, patch.object(gate, 'target_bytes', return_value=gate.MAX_TARGET + 1):
                usage.return_value.free = gate.MIN_FREE
                with self.assertRaisesRegex(RuntimeError, 'bytes exceed .*20 GiB cap'): 
                    gate.resources()

    def test_target_walk_disappearing_file_is_the_only_ignored_error(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            root = pathlib.Path(tmp)
            vanished = root / 'temporary.rmeta'
            vanished.write_bytes(b'x' * 100)
            survivor = root / 'survivor'
            survivor.write_bytes(b'y' * 200)
            real_stat = gate.os.stat

            def racing_stat(path, **kwargs):
                if path == vanished.name:
                    vanished.unlink()
                return real_stat(path, **kwargs)

            with patch.object(gate, 'target_directories', return_value=[root]), patch.object(gate.os, 'stat', side_effect=racing_stat):
                measured = gate.target_bytes()
            self.assertGreaterEqual(measured, 200)
            self.assertFalse(vanished.exists())
            for error in (PermissionError('denied'), OSError('I/O failure')):
                with patch.object(gate, 'target_directories', return_value=[root]), patch.object(gate.os, 'stat', side_effect=error):
                    with self.assertRaises(type(error)):
                        gate.target_bytes()

    def test_target_walk_counts_nested_sparse_files_and_does_not_follow_links(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            root = pathlib.Path(tmp)
            nested = root / 'nested'
            nested.mkdir()
            sparse = nested / 'sparse'
            with sparse.open('wb') as output:
                output.truncate(gate.MAX_TARGET + 1)
            (root / 'link').symlink_to(root, target_is_directory=True)
            with patch.object(gate, 'target_directories', return_value=[root]):
                self.assertGreater(gate.target_bytes(), gate.MAX_TARGET)
            with patch.object(gate, 'target_directories', return_value=[root / 'link']):
                with self.assertRaises(OSError):
                    gate.target_bytes()

    def test_sampled_peak_never_shrinks_after_transient_growth(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            log = pathlib.Path(tmp) / 'sample.log'
            with patch.object(gate, 'resources', side_effect=[10, 100, 20]), patch.object(gate, 'target_bytes', return_value=15), patch.object(gate.subprocess, 'Popen') as start, patch.object(gate, 'stop_process_group'):
                start.return_value.wait.side_effect = [subprocess.TimeoutExpired('sample', 5), 0]
                gate.run_command(['sample'], log, {})
            self.assertIn('sampled_peak_bytes=100', log.read_text())
            self.assertIn('growth_bytes=5', log.read_text())

    def test_nonzero_command_fails_with_real_process(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            with patch.object(gate, 'resources', return_value=0):
                with self.assertRaisesRegex(RuntimeError, 'exited 7'):
                    gate.run_command(['python3', '-c', 'raise SystemExit(7)'], pathlib.Path(tmp) / 'failure.log', gate.os.environ.copy())

    def test_required_test_execution_rejects_zero_tests(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            log = pathlib.Path(tmp) / 'test.log'
            command = ['cargo', 'test', '--lib', 'absent']
            for text in ('', 'test result: ok. 0 passed; 0 failed; 20 filtered out;'):
                log.write_text(text)
                with self.assertRaisesRegex(RuntimeError, 'no passing Rust'):
                    gate.verify_test_execution(command, log)
            log.write_text('test result: ok. 1 passed; 0 failed; 20 filtered out;')
            gate.verify_test_execution(command, log)
            web = ['npm', '--prefix', 'web', 'run', 'test']
            for text in ('No test files found', ' Tests  0 passed (0)', ''):
                log.write_text(text)
                with self.assertRaisesRegex(RuntimeError, 'no passing browser'):
                    gate.verify_test_execution(web, log)
            log.write_text(' Tests  3 passed (3)')
            gate.verify_test_execution(web, log)

    def test_targeted_command_accepts_only_bounded_cargo_checks(self):
        for argv in (['cargo', 'test', '-p', 'multiview-config', 'audio'],
                     ['cargo', 'test', '--package=multiview-config', '--', '--config', '--workspace'],
                     ['cargo', 'check', '--workspace'], ['cargo', 'clippy', '-p', 'multiview-cli'],
                     ['cargo', 'build', '-p', 'multiview-cli']):
            self.assertEqual(gate.targeted_command(argv), argv)
        for argv, reason in ((['bash', '-c', 'cargo test'], 'cargo test, check, clippy or build'),
                             (['cargo'], 'cargo test, check, clippy or build'),
                             (['cargo', 'run'], 'cargo test, check, clippy or build'),
                             (['cargo', '+nightly', 'test', '-p', 'a'], 'cargo test, check, clippy or build'),
                             (['cargo', 'test'], 'name a package'),
                             (['cargo', 'test', '-p', 'a', '--workspace'], 'full suite'),
                             (['cargo', 'test', '-p', 'a', '--all'], 'full suite'),
                             (['cargo', 'check', '--target-dir', '/tmp/x'], '--target-dir'),
                             (['cargo', 'check', '--target-dir=/tmp/x'], '--target-dir'),
                             (['cargo', 'check', '--config', 'build.target-dir="/x"'], '--config'),
                             (['cargo', 'check', '--manifest-path', '/x/Cargo.toml'], '--manifest-path')):
            with self.assertRaisesRegex(RuntimeError, reason):
                gate.targeted_command(argv)

    def test_only_the_listed_standalone_crates_may_be_named_by_manifest(self):
        for manifest in gate.STANDALONE_MANIFESTS:
            self.assertTrue((gate.ROOT / manifest).is_file(), manifest)
            # Its output is sampled like every other target of this worktree.
            self.assertIn((gate.ROOT / manifest).parent / 'target', gate.target_directories())
            for argv in (['cargo', 'test', '--manifest-path', manifest, '--', '--test-threads=1'],
                         ['cargo', 'clippy', f'--manifest-path={manifest}', '--all-targets']):
                self.assertEqual(gate.targeted_command(argv), argv)
        good = gate.STANDALONE_MANIFESTS[0]
        for options in (['--manifest-path'], ['--manifest-path='],
                        ['--manifest-path', '--', good],
                        ['--manifest-path', '/x/Cargo.toml'],
                        ['--manifest-path', './' + good],
                        ['--manifest-path', str(gate.ROOT / good)],
                        ['--manifest-path', good.replace('tools/', 'tools/../tools/')],
                        ['--manifest-path', good, '--manifest-path', '/x/Cargo.toml'],
                        ['--manifest-path', good, '--manifest-path=/x/Cargo.toml']):
            with self.subTest(options=options), self.assertRaisesRegex(RuntimeError, '--manifest-path'):
                gate.targeted_command(['cargo', 'test', *options])
        # cargo's short form of the option, alone, attached or behind other flags.
        for options in (['-m', '/x/Cargo.toml'], ['-m/x/Cargo.toml'], ['-m=/x/Cargo.toml'],
                        ['-qm', '/x/Cargo.toml'], ['-vvm/x/Cargo.toml'], ['-m', good]):
            for command in gate.TARGETED:
                argv = ['cargo', command, '-p', 'multiview-config', *options]
                with self.subTest(argv=argv), self.assertRaisesRegex(RuntimeError, '^-m is refused'):
                    gate.targeted_command(argv)
        # An m in the value of another short option names no manifest.
        for options in (['-pmultiview-config'], ['-p', 'multiview-config', '-Fmoq-output', '-qj2']):
            argv = ['cargo', 'test', *options]
            self.assertEqual(gate.targeted_command(argv), argv)
        for options, reason in ((['--target-dir', '/tmp/x'], '--target-dir'), (['--workspace'], 'full suite')):
            with self.subTest(options=options), self.assertRaisesRegex(RuntimeError, reason):
                gate.targeted_command(['cargo', 'test', '--manifest-path', good, *options])

    def test_cargo_config_that_moves_output_is_refused(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            root = pathlib.Path(tmp) / 'above/checkout'
            home = pathlib.Path(tmp) / 'home'
            for folder in (root, home):
                folder.mkdir(parents=True)
            env = {'CARGO_HOME': str(home)}
            with patch.object(gate, 'ROOT', root):
                gate.cargo_config(env)
                for place in (root / '.cargo', root.parent / '.cargo', home):
                    place.mkdir(exist_ok=True)
                    for name in ('config.toml', 'config'):
                        config = place / name
                        for text in ('[build]\ntarget-dir = "../out"\n', 'build.build-dir = "/x"\n',
                                     'build = { target-dir = "/x" }\n', 'build = 5\n',
                                     'include = ["other.toml"]\n', 'not toml ['):
                            reason = 'unreadable' if text == 'not toml [' else 'can move build output'
                            with self.subTest(config=config, text=text):
                                config.write_text(text)
                                with self.assertRaisesRegex(RuntimeError, reason):
                                    gate.cargo_config(env)
                        config.write_text('[build]\njobs = 2\n[net]\nretry = 3\n')
                        gate.cargo_config(env)
                        config.unlink()
                # Cargo takes a relative home from the directory it starts in.
                (home / 'config.toml').write_text('build.target-dir = "/x"\n')
                with self.assertRaisesRegex(RuntimeError, 'can move build output'):
                    gate.cargo_config({'CARGO_HOME': '../../home'})

    def test_a_cargo_config_that_appears_later_stops_the_next_command(self):
        refused = RuntimeError('cargo configuration x can move build output')
        # `stop_process_group` is replaced as well: if the command did start, its
        # stand-in must not be signalled.
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp, \
                patch.object(gate, 'cargo_config', side_effect=refused), \
                patch.object(gate, 'resources', return_value=0), \
                patch.object(gate, 'stop_process_group'), \
                patch.object(gate.subprocess, 'Popen') as start:
            with self.assertRaisesRegex(RuntimeError, 'cargo configuration'):
                gate.run_command(['cargo', 'check'], pathlib.Path(tmp) / 'late.log', {})
            start.assert_not_called()

    def test_targeted_run_never_writes_gate_evidence(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            directory = pathlib.Path(tmp)
            with patch.object(gate, 'run_command') as run, patch.object(gate, 'verify_test_execution'):
                gate.execute_targeted(directory, ['cargo', 'check'], {})
                run.side_effect = RuntimeError('denied')
                with self.assertRaisesRegex(RuntimeError, 'denied'):
                    gate.execute_targeted(directory, ['cargo', 'check'], {})
            self.assertFalse((directory / 'commands.jsonl').exists())
            self.assertFalse((directory / 'variants.jsonl').exists())
            records = [json.loads(line) for line in (directory / 'targeted.jsonl').read_text().splitlines()]
            self.assertEqual([record['status'] for record in records], ['passed', 'failed'])

    def test_signal_while_spawning_still_stops_the_new_child(self):
        real, started = subprocess.Popen, []

        def spawn_then_signal(*args, **kwargs):
            started.append(real(*args, **kwargs))
            # Delivered before run_command holds the process it must stop.
            gate.signal.raise_signal(gate.signal.SIGTERM)
            return started[0]

        before = {name: gate.signal.getsignal(name) for name in gate.STOP_SIGNALS}
        try:
            with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
                for name in gate.STOP_SIGNALS:
                    gate.signal.signal(name, gate.interrupted)
                with patch.object(gate, 'resources', return_value=0), patch.object(gate, 'target_bytes', return_value=0), patch.object(gate.subprocess, 'Popen', side_effect=spawn_then_signal):
                    with self.assertRaisesRegex(RuntimeError, 'interrupted by SIGTERM'):
                        gate.run_command(['sleep', '60'], pathlib.Path(tmp) / 'spawn.log', None)
            self.assertIsNotNone(started[0].poll(), 'the new child was left running')
        finally:
            for name, handler in before.items():
                gate.signal.signal(name, handler)
            for process in started:
                process.kill()

    def test_low_disk_and_large_target_prevent_a_targeted_child(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            for free, used, reason in ((gate.MIN_FREE - 1, 0, 'floor'),
                                       (gate.MIN_FREE, gate.MAX_TARGET + 1, 'cap')):
                with patch.object(gate.shutil, 'disk_usage') as usage, patch.object(gate, 'target_bytes', return_value=used), patch.object(gate.subprocess, 'Popen') as start:
                    usage.return_value.free = free
                    with self.assertRaisesRegex(RuntimeError, reason):
                        gate.execute_targeted(pathlib.Path(tmp), ['cargo', 'check'], {})
                    start.assert_not_called()

    def test_no_success_record_or_next_command_after_failure(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            directory = pathlib.Path(tmp)
            with patch.object(gate, 'COMMANDS', [('first', ['false']), ('next', ['true'])]), patch.object(gate, 'validate'), patch.object(gate, 'run_command', side_effect=RuntimeError('failure')) as run:
                with self.assertRaises(RuntimeError):
                    gate.execute(directory, 'head', {})
                self.assertEqual(run.call_count, 1)
                records = [json.loads(line) for line in (directory / 'commands.jsonl').read_text().splitlines()]
                self.assertEqual([record['status'] for record in records], ['failed'])

    def test_head_change_after_command_not_recorded_as_success(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            directory = pathlib.Path(tmp)
            with patch.object(gate, 'COMMANDS', [('first', ['true'])]), patch.object(gate, 'validate', side_effect=['head', RuntimeError('HEAD changed')]), patch.object(gate, 'run_command'):
                with self.assertRaises(RuntimeError):
                    gate.execute(directory, 'head', {})
                records = [json.loads(line) for line in (directory / 'commands.jsonl').read_text().splitlines()]
                self.assertEqual([record['status'] for record in records], ['failed'])


LOCAL_GATE = pathlib.Path(os.environ.get('DSH_HOME', pathlib.Path.home() / '.dsh')) / 'skills/dsh-harness/scripts/local-gate.mjs'
GIT_ENV = {'GIT_AUTHOR_NAME': 't', 'GIT_AUTHOR_EMAIL': 't@example.invalid',
           'GIT_COMMITTER_NAME': 't', 'GIT_COMMITTER_EMAIL': 't@example.invalid',
           'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1'}


class DocsVariantTests(unittest.TestCase):
    """Issue #559: real temporary repositories; no Rust builds or npm installs."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(dir=gate.ROOT / 'target')
        self.repo = pathlib.Path(self._tmp.name)
        self.env = {**{k: v for k, v in os.environ.items() if not k.startswith(('GIT_', 'CARGO_'))}, **GIT_ENV}
        self.sh('git', 'init', '-q', '-b', 'main')
        # Git publishes a loose object with link() then unlink(). On some shared mounts (seen:
        # Docker Desktop `fakeowner`, issue #826) an open() of the new name can then briefly
        # fail with ENOENT, and `git commit` exits 128. rename() does not show this.
        self.sh('git', 'config', 'core.createObject', 'rename')
        (self.repo / 'bin').mkdir()
        (self.repo / 'scripts').mkdir()
        for relative in ('bin/check', 'scripts/classify.sh', 'scripts/check-inclusive-language.sh',
                         'scripts/check-markdown-links.sh'):
            shutil.copy2(gate.ROOT / relative, self.repo / relative)
        # A stub self-test: the real file would recurse into this test.
        (self.repo / 'scripts/test_final_head_gate.py').write_text('print("stub gate tests ok")\n')
        (self.repo / '.gitignore').write_text('/target\n')
        (self.repo / 'README.md').write_text('# fixture\n')
        (self.repo / 'lib.rs').write_text('fn main() {}\n')
        self.commit('base')
        self.sh('git', 'update-ref', 'refs/remotes/origin/main', 'HEAD')
        self.sh('git', 'checkout', '-q', '-b', 'feature')

    def tearDown(self):
        self._tmp.cleanup()

    def sh(self, *args, **kwargs):
        return subprocess.run(args, cwd=self.repo, env=self.env, check=True, capture_output=True,
                              text=True, **kwargs).stdout.strip()

    def commit(self, message):
        self.sh('git', 'add', '-A')
        self.sh('git', 'commit', '-q', '--allow-empty', '-m', message)
        return self.sh('git', 'rev-parse', 'HEAD')

    def select(self):
        return gate.select_variant(self.repo)

    def test_prose_only_range_selects_docs_and_pins_range(self):
        (self.repo / 'docs').mkdir()
        (self.repo / 'docs/ADR-9999.md').write_text('# decision\n')
        (self.repo / 'README.md').write_text('# fixture\nmore\n')
        head = self.commit('docs')
        base = self.sh('git', 'rev-parse', 'origin/main')
        selection = self.select()
        self.assertEqual(selection['variant'], 'docs', selection)
        self.assertEqual((selection['head'], selection['base'], selection['merge_base']), (head, base, base))
        self.assertEqual(selection['paths'], ['README.md', 'docs/ADR-9999.md'])
        self.assertEqual(selection['class'], 'R0')

    def test_code_and_spec_and_config_paths_select_full(self):
        for path, content in (('lib.rs', 'fn main() { }\n'), ('docs/api/openapi.md', '# spec\n'),
                              ('AGENTS.md', '# policy\n'), ('scripts/new.sh', 'true\n'),
                              ('crates/x/notes.txt', 'x\n'), ('web/logo.png', 'x')):
            with self.subTest(path=path):
                self.sh('git', 'checkout', '-q', '-B', 'feature', 'origin/main')
                target = self.repo / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_text(content)
                self.commit('change')
                self.assertEqual(self.select()['variant'], 'full')

    def test_changed_submodule_hidden_by_config_or_gitmodules_selects_full(self):
        # A gitlink change is invisible to a plain `git diff` when diff.ignoreSubmodules=all
        # or .gitmodules says ignore=all. The docs variant must still see it and fail upward.
        first, second = '1' * 40, '2' * 40
        base = self.sh('git', 'rev-parse', 'origin/main')
        for label in ('config', 'gitmodules'):
            with self.subTest(suppression=label):
                self.sh('git', 'checkout', '-q', '-B', 'feature', base)
                # Setup is committed on the merge base, so the range under test holds only the bump.
                self.sh('git', 'update-index', '--add', '--cacheinfo', f'160000,{first},sub')
                self.sh('git', 'commit', '-q', '-m', 'add submodule')
                self.sh('git', 'update-ref', 'refs/remotes/origin/main', 'HEAD')
                self.sh('git', 'checkout', '-q', '-B', 'feature', 'origin/main')
                if label == 'config':
                    self.sh('git', 'config', 'diff.ignoreSubmodules', 'all')
                else:
                    (self.repo / '.gitmodules').write_text(
                        '[submodule "sub"]\n\tpath = sub\n\tignore = all\n')
                    self.sh('git', 'add', '.gitmodules')
                    self.sh('git', 'commit', '-q', '-m', 'ignore submodule')
                    # The ignore lives inside the range; the gitlink bump below must still be seen.
                try:
                    self.sh('git', 'update-index', '--cacheinfo', f'160000,{second},sub')
                    (self.repo / 'README.md').write_text(f'# doc {label}\n')
                    self.commit('doc plus submodule bump')
                    selection = self.select()
                    self.assertEqual(selection['variant'], 'full', selection)
                    self.assertIn('sub', selection['paths'])
                finally:
                    # --unset fails on an absent key; clearing is best-effort, never a test error.
                    subprocess.run(['git', 'config', '--unset', 'diff.ignoreSubmodules'], cwd=self.repo,
                                   env=self.env, capture_output=True)
                self.sh('git', 'update-ref', '-d', 'refs/remotes/origin/main')
                self.sh('git', 'update-ref', 'refs/remotes/origin/main', base)

    def test_ci_prose_allowlist_mirror(self):
        for path in ('README.md', 'docs/a/b/c.md', 'docs/x.md', 'docs/img/a.png', 'notes.txt',
                     'crates/x/README.md', 'web/README.md', 'docs/runbooks/cast.md'):
            self.assertTrue(gate.ci_prose(path), path)
        for path in ('docs/api/x.md', 'docs/api/openapi.json', 'crates/x/notes.txt', 'web/logo.png',
                     'tools/x.md', 'lib.rs', 'Makefile', '.hidden.md', 'docs/.x.md', 'docs/api',
                     'docs/runbooks/conspect-mcp.md', 'docs/skills/conspect-control/SKILL.md'):
            self.assertFalse(gate.ci_prose(path), path)

    def test_docs_head_over_earlier_code_commit_selects_full(self):
        (self.repo / 'lib.rs').write_text('fn main() { }\n')
        self.commit('code')
        (self.repo / 'README.md').write_text('# docs after code\n')
        self.commit('docs')
        selection = self.select()
        self.assertEqual(selection['variant'], 'full')
        self.assertIn('lib.rs', selection['paths'])

    def test_ambiguity_fails_upward(self):
        cases = {
            'symlink': lambda: (self.repo / 'link.md').symlink_to('lib.rs'),
            'executable': lambda: (self.repo / 'README.md').chmod(0o755),
            'empty': lambda: None,
        }
        for name, mutate in cases.items():
            with self.subTest(case=name):
                self.sh('git', 'checkout', '-q', '-B', 'feature', 'origin/main')
                mutate()
                self.commit(name)
                self.assertEqual(self.select()['variant'], 'full')
        self.sh('git', 'update-ref', '-d', 'refs/remotes/origin/main')
        self.assertEqual(self.select()['variant'], 'full')

    def test_classifier_comes_from_merge_base_not_the_branch(self):
        (self.repo / 'README.md').write_text('# prose\n')
        self.commit('docs')
        # A working-tree classifier that answers R0 for everything is never consulted ...
        (self.repo / 'scripts/classify.sh').write_text('#!/bin/sh\necho R3\n')
        self.assertEqual(self.select()['variant'], 'docs')
        self.sh('git', 'checkout', '--', 'scripts/classify.sh')
        # ... and a branch that edits the classifier itself owes the full gate.
        classifier = self.repo / 'scripts/classify.sh'
        classifier.write_text(classifier.read_text().replace('*.md | *.txt', '*.rs | *.md | *.txt'))
        (self.repo / 'lib.rs').write_text('fn main() { }\n')
        self.commit('loosen classifier')
        self.assertEqual(self.select()['variant'], 'full')

    def test_full_variant_keeps_every_full_command(self):
        with tempfile.TemporaryDirectory(dir=gate.ROOT / 'target') as tmp:
            with patch.object(gate, 'validate'), patch.object(gate, 'run_command') as run, patch.object(gate, 'verify_test_execution'):
                gate.execute(pathlib.Path(tmp), 'head', {}, {'variant': 'full'})
            self.assertEqual([call.args[0] for call in run.call_args_list], [argv for _, argv in gate.COMMANDS])
        self.assertEqual([label for label, _ in gate.DOCS_COMMANDS],
                         ['gate-tests', 'inclusive-language', 'markdown-links'])

    def run_check(self):
        return subprocess.run(['python3', '-B', 'bin/check'], cwd=self.repo, env=self.env,
                              capture_output=True, text=True)

    def test_docs_variant_runs_prose_checks_and_records_auditable_receipt(self):
        (self.repo / 'README.md').write_text('# fixture\n[broken](missing.md)\n')
        self.commit('broken link')
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        (self.repo / 'README.md').write_text('# fixture\n[ok](lib.rs)\n')
        head = self.commit('fixed link')
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Gate variant: docs', result.stdout)
        directory = self.repo / 'target/main-draft-gate'
        receipt = json.loads((directory / 'variants.jsonl').read_text().splitlines()[-1])
        self.assertEqual((receipt['variant'], receipt['head'], receipt['status']), ('docs', head, 'passed'))
        self.assertEqual(receipt['paths'], ['README.md'])
        labels = [json.loads(line)['label'] for line in (directory / 'commands.jsonl').read_text().splitlines()
                  if json.loads(line)['head'] == head]
        self.assertEqual(labels, ['gate-tests', 'inclusive-language', 'markdown-links'])

    def test_validate_only_reports_variant_and_never_passes(self):
        (self.repo / 'README.md').write_text('# prose\n')
        self.commit('docs')
        result = subprocess.run(['python3', '-B', 'bin/check', '--validate-only'], cwd=self.repo,
                                env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('Gate variant: docs', result.stdout)
        self.assertIn('NO gate pass', result.stdout)
        self.assertFalse((self.repo / 'target/main-draft-gate/variants.jsonl').exists())

    def run_targeted(self, script, *argv):
        """Run the copied gate with a fake cargo that executes `script`."""
        tools = self.repo / 'target/tools'
        tools.mkdir(parents=True, exist_ok=True)
        cargo = tools / 'cargo'
        cargo.write_text('#!/bin/sh\n' + script)
        cargo.chmod(0o755)
        # A real host may be below the floor; only this disposable copy is relaxed.
        text = (self.repo / 'bin/check').read_text()
        (self.repo / 'bin/check').write_text(text.replace('MIN_FREE = 60 * GIB', 'MIN_FREE = 0'))
        env = {**self.env, 'PATH': f'{tools}:{self.env.get("PATH", os.environ["PATH"])}'}
        return subprocess.Popen(['python3', '-B', 'bin/check', 'run', '--', *argv], cwd=self.repo, env=env,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)

    def test_targeted_run_works_on_a_dirty_tree_and_reports_the_real_result(self):
        process = self.run_targeted('echo "test result: ok. 2 passed; 0 failed;"\n', 'cargo', 'test', '-p', 'a')
        output, _ = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 0, output)
        self.assertIn('2 passed', output)
        self.assertIn('NOT gate evidence', output)
        process = self.run_targeted('echo broken; exit 3\n', 'cargo', 'check')
        output, _ = process.communicate(timeout=60)
        self.assertNotEqual(process.returncode, 0)
        self.assertIn('broken', output)
        common = pathlib.Path(self.sh('git', 'rev-parse', '--path-format=absolute', '--git-common-dir'))
        self.assertFalse((common / 'dsh-local-gate').exists())

    def test_terminating_the_runner_stops_the_build_it_started(self):
        pidfile = self.repo / 'target/child.pid'
        process = self.run_targeted(f'sleep 60 & echo $! > {pidfile}.tmp; mv {pidfile}.tmp {pidfile}; wait\n',
                                    'cargo', 'check')
        deadline = time.monotonic() + 30
        while not pidfile.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        pid = int(pidfile.read_text())
        process.terminate()
        process.communicate(timeout=60)
        self.assertNotEqual(process.returncode, 0)

        def stopped():
            try:
                return pathlib.Path(f'/proc/{pid}/stat').read_text().split()[2] == 'Z'
            except (FileNotFoundError, ProcessLookupError):
                return True

        deadline = time.monotonic() + 2
        while not stopped() and time.monotonic() < deadline:
            time.sleep(0.02)
        self.assertTrue(stopped(), 'the build outlived its runner')

    def test_builds_in_two_worktrees_take_turns(self):
        # The fake build fails if another one is inside at the same moment.
        inside = self.repo / 'target/inside'
        script = (f'mkdir {inside} || exit 9\necho entered\nsleep 1\nrmdir {inside}\n')
        first = self.run_targeted(script, 'cargo', 'check')
        other = self.repo / 'target/other'
        self.sh('git', 'worktree', 'add', '-q', '--detach', str(other), 'HEAD')
        shutil.copy2(self.repo / 'bin/check', other / 'bin/check')
        env = {**self.env, 'PATH': f'{self.repo}/target/tools:{self.env.get("PATH", os.environ["PATH"])}'}
        second = subprocess.Popen(['python3', '-B', 'bin/check', 'run', '--', 'cargo', 'check'], cwd=other,
                                  env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        outputs = [process.communicate(timeout=60)[0] for process in (first, second)]
        self.assertEqual([first.returncode, second.returncode], [0, 0], outputs)
        waiting = [output for output in outputs if 'waiting for the build slot' in output]
        self.assertEqual(len(waiting), 1, outputs)
        self.assertIn('cargo check', waiting[0], 'it names what it waits for')

    def test_a_waiting_build_can_be_stopped_and_a_killed_holder_frees_the_slot(self):
        ready = self.repo / 'target/ready'
        holder = self.run_targeted(f'touch {ready}; exec sleep 60\n', 'cargo', 'check')
        deadline = time.monotonic() + 30
        while not ready.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        other = self.repo / 'target/other'
        self.sh('git', 'worktree', 'add', '-q', '--detach', str(other), 'HEAD')
        shutil.copy2(self.repo / 'bin/check', other / 'bin/check')

        def queued():
            env = {**self.env, 'PATH': f'{self.repo}/target/tools:{self.env.get("PATH", os.environ["PATH"])}'}
            process = subprocess.Popen(['python3', '-B', '-u', 'bin/check', 'run', '--', 'cargo', 'check'], cwd=other,
                                       env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            self.assertIn('waiting for the build slot', process.stdout.readline())
            return process

        waiting = queued()
        waiting.terminate()
        output, _ = waiting.communicate(timeout=30)
        self.assertNotEqual(waiting.returncode, 0)
        self.assertIn('interrupted by SIGTERM', output)
        waiting = queued()
        (self.repo / 'target/tools/cargo').write_text('#!/bin/sh\necho second ran\n')
        holder.terminate()
        holder.communicate(timeout=30)
        output, _ = waiting.communicate(timeout=60)
        self.assertEqual(waiting.returncode, 0, output)
        self.assertIn('second ran', output)

    def pre_push(self, sha):
        line = f'refs/heads/feature {sha} refs/heads/feature {"0" * 40}\n'
        return subprocess.run(['node', str(LOCAL_GATE), '--pre-push', 'origin'], cwd=self.repo,
                              env=self.env, input=line, capture_output=True, text=True)

    def test_hook_admits_docs_sha_and_rejects_code_sha_reusing_docs_stamp(self):
        if not LOCAL_GATE.is_file() or shutil.which('node') is None:
            self.skipTest(f'push hook not installed here: {LOCAL_GATE}')
        (self.repo / 'docs').mkdir()
        (self.repo / 'docs/ADR-9999.md').write_text('# decision\n')
        docs_sha = self.commit('docs')
        self.assertNotEqual(self.pre_push(docs_sha).returncode, 0)
        result = subprocess.run(['node', str(LOCAL_GATE), '-C', str(self.repo)], cwd=self.repo,
                                env=self.env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        common = pathlib.Path(self.sh('git', 'rev-parse', '--path-format=absolute', '--git-common-dir'))
        stamp = common / 'dsh-local-gate' / docs_sha
        self.assertEqual(json.loads(stamp.read_text()), {'head': docs_sha, 'command': 'bin/check'})
        self.assertEqual(self.pre_push(docs_sha).returncode, 0)
        # A post-stamp code commit has a new SHA: no stamp, and a copied docs stamp is refused.
        (self.repo / 'lib.rs').write_text('fn main() { }\n')
        code_sha = self.commit('code')
        self.assertNotEqual(self.pre_push(code_sha).returncode, 0)
        shutil.copy(stamp, common / 'dsh-local-gate' / code_sha)
        self.assertNotEqual(self.pre_push(code_sha).returncode, 0)
        self.assertEqual(gate.select_variant(self.repo)['variant'], 'full')


if __name__ == '__main__':
    unittest.main()

import contextlib
import io
import json
import subprocess
import tempfile
import unittest
from unittest.mock import MagicMock as Mock, patch
from pathlib import Path

import ci_moq_probe as mp



# A minimal UI tree as uiautomator writes it to a file.
TREE = '<?xml version=\'1.0\' ?><hierarchy rotation="0"><node text="" content-desc="" bounds="[0,0][1080,2400]"/></hierarchy>'


class ReceiverProvenanceTest(unittest.TestCase):
    def test_receiver_digest_is_present_only_for_receiver_runs(self):
        with tempfile.TemporaryDirectory() as d, patch.dict(mp.os.environ, GITHUB_ACTIONS='true', HEAD_SHA='a' * 40), \
                patch.object(mp, 'collect', return_value={}), contextlib.redirect_stdout(io.StringIO()):
            root = Path(d)
            receiver = root / 'receiver-bin'
            receiver.write_bytes(b'abc')
            for mode, binary in [('receiver', receiver), ('sender', None)]:
                out = root / mode
                mp.run(root / 'probe', out, binary)
                record = json.loads((out / 'evidence/provenance.json').read_text())
                if binary is None:
                    self.assertNotIn('receiver_sha256', record)
                else:
                    self.assertEqual(record['receiver_sha256'],
                                     'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad')


class FakeUi:
    """`uiautomator dump` as a device under `adb shell` without a terminal really answers (lead, run 51926574209):
    `dump /dev/tty` prints only "UI hierchary dumped to: /dev/tty" (the XML goes to a terminal that is not there);
    `dump <file>` writes the tree to that file, read back with `cat`; `rm -f` removes it. [tree] is the screen now,
    or an error line such as "ERROR: could not get idle state." (then no file is written)."""

    def __init__(self, tree=TREE):
        self.tree = tree
        self.files = {}

    def __call__(self, a):
        """The shell output for [a] (the arguments after `shell`), or None when [a] is not a UI-dump command."""
        if a[:2] == ('rm', '-f'):
            for f in a[2:]:
                self.files.pop(f, None)
            return ''
        if a[:2] == ('uiautomator', 'dump'):
            target = a[2] if len(a) > 2 else '/sdcard/window_dump.xml'
            if self.tree.startswith('ERROR'):
                return self.tree + '\n'
            if target != '/dev/tty':
                self.files[target] = self.tree
            return f'UI hierchary dumped to: {target}\n'
        if a[0] == 'cat' and len(a) > 1 and a[1].endswith('.xml'):
            return self.files.get(a[1], f'cat: {a[1]}: No such file or directory\n')
        return None

class SummaryTest(unittest.TestCase):
    LINE = ('PUBLISH-SUMMARY result=PASS video_frames=240 idr=8 idr_with_sps=8 audio_frames=375 aac_frames=375 '
            'opus_frames=0 empty_frames=7 monotonic=true tracks=video,audio\n')

    def test_parses_last_summary(self):
        s = mp.parse_summary('noise\nPUBLISH-SUMMARY result=FAIL video_frames=0 idr=0 idr_with_sps=0 audio_frames=0 '
                             'aac_frames=0 opus_frames=0 empty_frames=0 monotonic=true tracks=\n' + self.LINE)
        self.assertEqual(s['result'], 'PASS')
        self.assertEqual(s['video_frames'], 240)
        mp.require_publish(s)

    def test_rejects_missing_sps_or_few_frames(self):
        s = mp.parse_summary(self.LINE.replace('idr_with_sps=8', 'idr_with_sps=7'))
        with self.assertRaises(Exception):
            mp.require_publish(s)
        s = mp.parse_summary(self.LINE.replace('aac_frames=375', 'aac_frames=10'))
        with self.assertRaises(Exception):
            mp.require_publish(s)
        with self.assertRaises(Exception):
            mp.parse_summary('READY port=4443')

    def test_status_requires_one_record_and_pass(self):
        ok = 'INSTRUMENTATION_STATUS: moq_play=rendered=90,rate3s=88\n' + ended('playsProbeOutput') + 'OK (1 test)\n'
        self.assertEqual(mp.parse_status(ok, 'moq_play', 'playsProbeOutput')['rate3s'], '88')
        with self.assertRaises(Exception):
            with contextlib.redirect_stderr(io.StringIO()):
                mp.parse_status(ok.replace('OK (1 test)', 'FAILURES!!!'), 'moq_play', 'playsProbeOutput')


class StagesTest(unittest.TestCase):
    def test_stages_in_order(self):
        out = ('INSTRUMENTATION_STATUS: moq_play_stage=lease\nINSTRUMENTATION_STATUS: moq_play_stage=dialled\n'
               'INSTRUMENTATION_STATUS: moq_publish_stage=lease\n')
        self.assertEqual(mp.stages(out, 'moq_play_stage'), ['lease', 'dialled'])


class FixtureTest(unittest.TestCase):
    def test_requires_access_unit_delimiters(self):
        frame = b'\x00\x00\x00\x01\x09\xf0\x00\x00\x00\x01\x65\x88'
        mp.require_aud(frame * 30)
        with self.assertRaises(Exception):
            mp.require_aud(b'\x00\x00\x00\x01\x65\x88' * 30)


def ended(method: str, code: int = 0) -> str:
    """The `am instrument -r` status block that ends [method] (0 passed); every real run prints it."""
    return f'INSTRUMENTATION_STATUS: test={method}\nINSTRUMENTATION_STATUS_CODE: {code}\n'


class LegsTest(unittest.TestCase):
    PLAY_OK = ('INSTRUMENTATION_STATUS: moq_play_stage=lease\nINSTRUMENTATION_STATUS: moq_play=rendered=90,rate3s=88\n'
               + ended('playsProbeOutput') + 'OK (1 test)\n')
    PUBLISH_OK = ('INSTRUMENTATION_STATUS: moq_publish=video_sent=200,audio_sent=400\n' + ended('publishesToProbe')
                  + 'OK (1 test)\n')
    PLAY_401 = ('INSTRUMENTATION_STATUS: moq_play_stage=lease\nINSTRUMENTATION_STATUS: stack=java.lang.IllegalStateException: '
                'no video ticket=secret123\nFAILURES!!!\n')
    SUMMARY_OK = ('PUBLISH-SUMMARY result=PASS video_frames=200 idr=7 idr_with_sps=7 audio_frames=400 aac_frames=400 '
                  'monotonic=true\n')

    class FakeProbe:
        def __init__(self, text): self.started, self._text = 0, text
        def text(self): return self._text

    def run_legs(self, outputs, summary, background=None):
        import tempfile
        from pathlib import Path
        calls, probe = [], self.FakeProbe(summary)

        def start():
            probe.started += 1
            calls.append('start')
            return 'f' * 64, ['ticket=a', 'ticket=b', 'ticket=c', 'ticket=d']

        def instrument(device, mode, fingerprint, tickets):
            calls.append((mode, tuple(tickets)))
            return outputs[mode]

        with tempfile.TemporaryDirectory() as d:
            logs = Path(d)
            try:
                return calls, mp.run_legs(object(), probe, start, logs, instrument, settle=0, background=background), None, \
                    {p.name: p.read_text() for p in logs.iterdir()}
            except mp.es.Fail as exc:
                return calls, None, exc, {p.name: p.read_text() for p in logs.iterdir()}

    def test_network_command_evidence_omits_unrelated_events_and_diagnostics(self):
        commands = [dict(event=name, started_ms=t, applied_ms=t + 20, exit=[0])
                    for name, t in [('network-off', 1000), ('network-on', 121013)]]
        events = [dict(event='home')] + [dict(row, diagnostic='private') for row in commands]
        _, result, exc, _ = self.run_legs({'play': self.PLAY_OK, 'publish': self.PUBLISH_OK}, self.SUMMARY_OK,
                                         background=lambda _: dict(events=events))
        self.assertIsNone(exc)
        self.assertEqual(result[3], commands)

    def test_background_requires_one_successful_command_per_network_transition(self):
        off = dict(event='network-off', exit=[0], started_ms=1000, applied_ms=1020)
        on = dict(off, event='network-on', started_ms=121000, applied_ms=121020)
        for events, label in [([on], 'network-off'), ([off, on, on], 'network-on'),
                              ([dict(off, exit=[1]), on], 'network-off'), ([off, dict(on, exit=[])], 'network-on')]:
            with self.subTest(events=events):
                _, result, exc, _ = self.run_legs({'play': self.PLAY_OK, 'publish': self.PUBLISH_OK}, self.SUMMARY_OK,
                                                 background=lambda _: dict(events=events))
                self.assertIsNone(result)
                self.assertIn(f'{label}: command success not recorded', str(exc))

    def test_required_background_events_fail_for_missing_or_failed_commands(self):
        required = ('lock', 'unlock', 'home', 'recents-swipe', 'activity-recreate', 'rotate', 'rotate-back',
                    'doze', 'doze-end', 'thermal-critical', 'thermal-reset', 'battery-12', 'battery-5',
                    'battery-1', 'battery-reset', 'saver-on', 'saver-off', 'call', 'call-end', 'network-off',
                    'network-on')
        good = [dict(event=name, exit=[0]) for name in required]
        self.assertEqual([], mp.network_command_failures(good, background=True))
        self.assertEqual([], mp.network_command_failures(good + [dict(event='low-storage', exit=[1])], background=True))
        for label in required:
            missing = [dict(e) for e in good if e['event'] != label]
            with self.subTest(missing=label):
                self.assertIn(f'{label}: command success not recorded',
                              mp.network_command_failures(missing, background=True))
            bad = [dict(e) for e in good if e['event'] != label]
            bad.append(dict(event=label, exit=[1]))
            with self.subTest(label=label):
                self.assertIn(f'{label}: command success not recorded', mp.network_command_failures(bad, background=True))

    def test_thermal_critical_requires_app_log_evidence_after_successful_command(self):
        event = [dict(event='thermal-critical', exit=[0], unix_ms=100_000)]
        self.assertEqual([], mp.thermal_effect_failures(
            '         100.500 1 2 I LiveService: device battery=100 plugged=false thermal=4 step=FULL warning=-\n', event))
        self.assertEqual(['thermal-critical: app log did not confirm thermal=4'],
                         mp.thermal_effect_failures(
                             '          99.000 1 2 I LiveService: device battery=100 plugged=false thermal=4 step=FULL warning=-\n',
                             event))
        self.assertEqual(['thermal-critical: app log did not confirm thermal=4'],
                         mp.thermal_effect_failures('', event))

    def test_probe_starts_after_boot_right_before_play_and_publish_uses_no_ticket(self):
        calls, result, exc, _ = self.run_legs({'play': self.PLAY_OK, 'publish': self.PUBLISH_OK}, self.SUMMARY_OK)
        self.assertIsNone(exc)
        self.assertEqual(calls, ['start', ('play', ('ticket=a', 'ticket=b', 'ticket=c', 'ticket=d')), ('publish', ())])
        self.assertEqual(result[0]['rendered'], '90')

    def test_failing_play_still_runs_publish_and_fails_the_run(self):
        calls, result, exc, logs = self.run_legs({'play': self.PLAY_401, 'publish': self.PUBLISH_OK}, self.SUMMARY_OK)
        self.assertEqual([c[0] for c in calls[1:]], ['play', 'publish'])
        self.assertIsNone(result)
        self.assertIn('play:', str(exc))
        self.assertNotIn('publish:', str(exc))
        self.assertNotIn('secret123', logs['play-instrumentation.log'])
        self.assertIn('publish-instrumentation.log', logs)

    def test_both_failing_and_no_summary_reports_all_three(self):
        _, _, exc, _ = self.run_legs({'play': self.PLAY_401, 'publish': 'FAILURES!!!'}, 'READY port=4443\n')
        self.assertTrue(all(k in str(exc) for k in ('play:', 'publish:', 'probe:')))

    def test_probe_verdict_fail_fails_even_when_the_app_passes(self):
        _, _, exc, _ = self.run_legs({'play': self.PLAY_OK, 'publish': self.PUBLISH_OK},
                                      self.SUMMARY_OK.replace('result=PASS', 'result=FAIL'))
        self.assertIn('probe:', str(exc))


class InstrumentArgsTest(unittest.TestCase):
    def test_publish_omits_the_empty_ticket_list_and_ends_with_the_runner(self):
        args = mp.instrument_args('publish', 'f' * 64, [])
        self.assertNotIn('moqTickets', args)
        self.assertNotIn('', args)
        self.assertEqual(args[-1], mp.es.TEST_APP_ID + '/androidx.test.runner.AndroidJUnitRunner')
        self.assertEqual(args[:4], ['am', 'instrument', '-w', '-r'])
        self.assertEqual(args[args.index('moqMode') + 1], 'publish')

    def test_play_passes_tickets_as_one_value(self):
        args = mp.instrument_args('play', 'f' * 64, ['ticket=a', 'ticket=b'])
        self.assertEqual(args[args.index('moqTickets') + 1], 'ticket=a,ticket=b')
        self.assertEqual(args[-1], mp.es.TEST_APP_ID + '/androidx.test.runner.AndroidJUnitRunner')

    def test_parse_status_needs_exactly_the_one_selected_test(self):
        ok = 'INSTRUMENTATION_STATUS: moq_play=rendered=90,rate3s=88\n' + ended('playsProbeOutput') + '\nOK (1 test)\n'
        self.assertEqual(mp.parse_status(ok, 'moq_play', 'playsProbeOutput')['rate3s'], '88')
        # A class run that also counted a skipped test, a failure, or a missing record never passes.
        for bad in (ok.replace('OK (1 test)', 'OK (2 tests)'),
                    ok.replace('OK (1 test)', 'FAILURES!!!\nTests run: 1,  Failures: 1'),
                    'OK (1 test)\n', ok + ok):
            with self.assertRaises(Exception):
                with contextlib.redirect_stderr(io.StringIO()):
                    mp.parse_status(bad, 'moq_play', 'playsProbeOutput')

    def test_each_leg_runs_only_its_own_method(self):
        play = mp.instrument_args('play', 'f' * 64, ['ticket=a'])
        publish = mp.instrument_args('publish', 'f' * 64, [])
        self.assertEqual(play[play.index('class') + 1], mp.TEST_CLASS + '#playsProbeOutput')
        self.assertEqual(publish[publish.index('class') + 1], mp.TEST_CLASS + '#publishesToProbe')
        for mode in ('background',):
            bg = mp.instrument_args(mode, 'f' * 64, [])
            self.assertEqual(bg[bg.index('class') + 1], mp.BG_CLASS + '#keepsPublishingThroughDeviceEvents')

    def test_refuses_an_argument_the_shell_would_split(self):
        with self.assertRaises(mp.es.Fail):
            mp.instrument_args('play', 'f f', [])


class DiagnosticsTest(unittest.TestCase):
    def test_variant_and_fault_lines_and_tagged_stages(self):
        out = ('INSTRUMENTATION_STATUS: moq_play_stage=gl-texture:first-rendered\n'
               'INSTRUMENTATION_STATUS: moq_play_variant=gl-texture:surface_frames=90,rendered=90\n'
               'INSTRUMENTATION_STATUS: moq_codec_fault=asserted:CodecFault(kind=CodecException, code=-1)\n'
               'INSTRUMENTATION_STATUS: moq_play=rendered=1\n')
        self.assertEqual(mp.stages(out, 'moq_play_stage'), ['gl-texture:first-rendered'])
        self.assertEqual(len(mp.diagnostics(out)), 2)
        self.assertTrue(mp.diagnostics(out)[1].startswith('moq_codec_fault: asserted:'))


class BackgroundTest(unittest.TestCase):
    def ticks(self, silent=()):
        ev = mp.bg_events(net_loss_s=60)
        off = next(t for t, l, _ in ev if l == 'network-off')
        lines = []
        for t in range(mp.bg_seconds(ev)):
            flowing = t >= 3 and not (off <= t < off + 70) and t not in silent
            lines.append(f'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},video={30 if flowing else 0},audio={47 if flowing else 0},leases=1')
        return '\n'.join(lines), ev

    def test_events_cover_the_owner_list_in_order(self):
        labels = [l for _, l, _ in mp.bg_events(60)]
        for want in ('lock', 'home', 'rotate', 'doze', 'thermal-critical', 'battery-12', 'low-storage', 'call', 'network-off', 'network-on'):
            self.assertIn(want, labels)
        times = [t for t, _, _ in mp.bg_events(60)]
        self.assertEqual(times, sorted(times))
        self.assertLess(labels.index('lock'), labels.index('network-off'))

    def test_verdict_passes_continuous_media_and_allows_only_the_network_gap(self):
        out, ev = self.ticks()
        v = mp.bg_verdict(out, ev, 60)
        self.assertEqual(v['silent_seconds'], [])
        self.assertTrue(v['recovered'])

    def test_verdict_names_a_silent_second_after_lock(self):
        lock = next(t for t, l, _ in mp.bg_events(60) if l == 'lock')
        out, ev = self.ticks(silent={lock + 2})
        self.assertEqual(mp.bg_verdict(out, ev, 60)['silent_seconds'], [lock + 2])

    def test_background_args_carry_class_and_seconds(self):
        args = mp.instrument_args('background', 'f' * 64, [])
        self.assertEqual(args[args.index('class') + 1], mp.BG_CLASS + '#keepsPublishingThroughDeviceEvents')
        self.assertEqual(int(args[args.index('moqSeconds') + 1]), mp.bg_seconds(mp.bg_events()))
        self.assertNotIn('moqTickets', args)


class ReceiverTest(unittest.TestCase):
    def test_network_cut_requires_both_streams_absent_inside_command_bounds(self):
        for duration in (120, 600):
            events = [dict(event='network-off', applied_ms=1500), dict(event='network-on', started_ms=1500 + duration * 1000)]
            for media in ((30, 47), (0, 47), (30, 0), (0, 0)):
                with self.subTest(duration=duration, media=media):
                    # Partial seconds at both edges are absent and must not count as a cut.
                    recv = {s: (30, 47) for s in range(2, duration + 1)}
                    recv[10] = media
                    self.assertEqual(bool(mp.network_gap_failures(recv, events)), media != (0, 0))
                    del recv[10]  # A missed tick alone is not evidence of disconnection.
                    self.assertTrue(mp.network_gap_failures(recv, events))
                    close = 'RECV-SESSION source=phone session=3 lease=fixture close unix_ms=10020 reason=timeout reserved_ms=-'
                    self.assertEqual(mp.network_gap_failures(recv, events, close), [])
                    self.assertTrue(mp.network_gap_failures(recv, events, close.replace('10020', '500')))
                    self.assertTrue(mp.network_gap_failures(recv, events, close.replace('close', 'open')))

    def test_export_removes_receiver_token_even_outside_ready_line(self):
        with tempfile.TemporaryDirectory() as d:
            receiver = mp.Receiver(None)
            receiver.token = 'synthetic_Only-Token0123456789012'
            receiver.log = Path(d) / 'raw.log'
            logs = Path(d) / 'logs'
            logs.mkdir()
            receiver.log.write_text(f'READY https=[::]:4446 token={receiver.token}\nretry {receiver.token}\n')
            receiver.export_log(logs)
            exported = (logs / 'receiver.log').read_text()
            self.assertNotIn(receiver.token, exported)
            self.assertIn('READY https=[::]:4446', exported)
            self.assertIn('retry <redacted>', exported)

    def test_longest_gap_and_recovery_per_event_from_receiver_seconds(self):
        base = 1_800_000_000
        lines = []
        for t in range(0, 60):
            silent = 22 <= t < 25 or t >= 50
            lines.append(f'RECV-SECOND unix_ms={(base + t) * 1000 + 300} session=1 video={0 if silent else 30} audio={0 if silent else 47} idr=1 bytes=9')
        secs = mp.receiver_seconds('\n'.join(lines))
        self.assertEqual(secs[base + 1], (30, 47))
        events = [dict(event='lock', unix_ms=(base + 20) * 1000), dict(event='home', unix_ms=(base + 40) * 1000),
                  dict(event='network-off', unix_ms=(base + 48) * 1000)]
        rows = mp.event_gaps(secs, events, window_s=12)
        gap = {k: rows[0][k] for k in ('event', 'longest_gap_s', 'recovered_after_s', 'still_silent_at_end')}
        self.assertEqual(gap, dict(event='lock', longest_gap_s=3, recovered_after_s=5, still_silent_at_end=False))
        self.assertEqual(rows[0]['audio_low_s'], 3)  # the 3 silent seconds also count as low
        self.assertEqual(rows[1]['longest_gap_s'], 0)
        self.assertTrue(rows[2]['still_silent_at_end'])

    def test_event_rates_count_stutter_not_only_silence(self):
        # Run 51786510274 around activity-recreate: no silent second, yet audio fell to 4 of ~47 frames.
        secs = {s: (30, 47) for s in range(90, 100)}
        secs.update({100: (23, 50), 101: (5, 4), 102: (6, 9), 103: (3, 16), 104: (35, 80), 105: (30, 47), 106: (30, 47)})
        r = mp.event_rates(secs, 100, 107)
        self.assertEqual(r['video_nominal'], 30)
        self.assertEqual((r['video_low_s'], r['audio_low_s']), (4, 3))
        self.assertEqual(r['worst'], dict(at_s=1, video=5, audio=4))
        self.assertEqual(r['steady_after_s'], 4)

    def test_lab_log_parsing(self):
        log = ('1798210000.100  1  2 I LiveLab : sent video=0 audio=3 t=0\n'
               '1798210002.100  1  2 I LiveLab : sent video=57 audio=90 t=2\n'
               '1798210010.500  3  4 I LiveAlert: posted by=watchdog\n')
        self.assertEqual(mp.sent_video(log), 57)
        self.assertEqual(mp.epoch_of(log, r'posted by=watchdog'), 1798210010.5)
        self.assertIsNone(mp.epoch_of(log, r'posted by=sticky-restart'))

    def test_require_kill_needs_the_watchdog_itself(self):
        good = dict(live_before_kill=True, killed=True, watchdog_posted_s=1.8, sticky_posted_s=1.2,
                    tap_resumed=False, tap_video=0, intent_after_tap='absent', tap_activity=mp.LIVE_ACTIVITY,
                    tap_via='notification', tap_says=dict(chip='Not live · nothing sent', banner='Broadcast ended just now'))
        late = dict(good, tap_says=dict(chip='Not live · nothing sent', banner='Broadcast ended 6 min ago · the app was closed · not live now'))
        lmk = dict(good, killed=False, watchdog_posted_s=None)
        self.assertEqual(mp.require_kill({'sigkill': good, 'lmk': lmk, 'late-tap': late}), [])
        self.assertEqual(mp.require_kill({'skipped': 'probe'}), [])
        self.assertTrue(any('late-tap' in msg for msg in mp.require_kill({'sigkill': good})))
        self.assertTrue(any('sigkill' in msg for msg in mp.require_kill({'late-tap': late})))
        aborted = mp.require_kill({'sigkill': good, 'lmk': dict(lmk, live_before_kill=False)})
        self.assertTrue(any('lmk: the lab never went live' in msg for msg in aborted))
        self.assertTrue(any('late-tap' in msg for msg in aborted))
        self.assertTrue(mp.require_kill({}))
        self.assertEqual(mp.require_kill({'sigkill': good, 'late-tap': late}), ['lmk: missing required kill round'])
        complete = {'sigkill': good, 'lmk': lmk, 'late-tap': late}
        # The sticky restart alone does not count: the watchdog must alert by itself.
        self.assertEqual(len(mp.require_kill(dict(complete, sigkill=dict(good, watchdog_posted_s=None)))), 1)
        self.assertEqual(len(mp.require_kill(dict(complete, sigkill=dict(good, watchdog_posted_s=6.0)))), 1)
        self.assertEqual(len(mp.require_kill(dict(complete, sigkill=dict(good, tap_resumed=None)))), 1)
        for change in (dict(tap_resumed=True, tap_video=40), dict(intent_after_tap='present'),
                       dict(intent_after_tap='unknown'), dict(tap_via='shell'), dict(tap_says={})):
            self.assertTrue(mp.require_kill(dict(complete, sigkill=dict(good, **change))), change)
        self.assertEqual(len(mp.require_kill(complete | {'late-tap': dict(late, tap_resumed=True)})), 1)
        self.assertEqual(len(mp.require_kill(complete | {'late-tap': dict(late, intent_after_tap='present')})), 1)
        self.assertEqual(len(mp.require_kill(complete | {'late-tap': dict(late, tap_says=dict(chip='Not live', banner='-'))})), 1)
        self.assertEqual(len(mp.require_kill(dict(complete, sigkill=dict(good, killed=False)))), 1)

    def test_lmk_without_a_kill_reads_not_tested(self):
        self.assertTrue(mp.round_verdict('lmk', True, False).startswith('not tested'))
        self.assertEqual(mp.round_verdict('lmk', True, True), 'checked')
        self.assertEqual(mp.round_verdict('sigkill', True, False), 'checked')

    def test_a_lab_that_never_goes_live_fails_fast_with_its_state(self):
        calls = []

        acks = []

        class Dev:
            def raw(self, *a, timeout=30):
                calls.append(a)
                if 'seq' in a:  # the lab acknowledges each op (ci_moq_probe.lab_op)
                    acks.append(f"I LiveLab : op={a[a.index('op') + 1]} ack={a[a.index('seq') + 1]}\n".encode())
                out = b'1798210000.100  1  2 I LiveLab : rig installed\n' + b''.join(acks) if 'logcat' in a and '-d' in a else b''
                if 'dumpsys' in a:
                    out = b'ServiceRecord{x studio.conspect.cast.tv/.live.service.LiveService}'
                return type('R', (), {'stdout': out, 'returncode': 0})()

        class Rx:
            token = 'T'
            def base(self): return 'https://[::1]:1'

        slept = []
        rounds = mp.kill_and_check_resume_offer(Dev(), 'fp', sleep=slept.append, receiver=Rx())
        self.assertEqual(list(rounds), ['sigkill'])           # later rounds skipped
        r = rounds['sigkill']
        self.assertFalse(r['live_before_kill']); self.assertIn('aborted', r)
        self.assertTrue(r['live_service_running']); self.assertEqual(r['lab_lines'], ['I LiveLab : rig installed'])
        self.assertLessEqual(sum(slept), mp.LIVE_WAIT_S)       # no kill, no 15 s alert wait
        self.assertFalse(any('kill' in a for a in calls if 'run-as' in a))
        bad = mp.require_kill(rounds)
        self.assertEqual(bad[:2], ['lmk: missing required kill round', 'late-tap: missing required kill round'])
        self.assertEqual(len(bad), 3); self.assertIn('never went live', bad[2]); self.assertIn('rig installed', bad[2])

    def test_exit_reason_takes_the_newest(self):
        dump = ('ApplicationExitInfo #0:\n  timestamp=2026-12-25 pid=123 realUid=10150 packageUid=10150 definingUid=10150 user=0\n'
                '  process=studio.conspect.cast.tv reason=2 (SIGNALED) subreason=0 (UNKNOWN) status=9\n'
                'ApplicationExitInfo #1:\n  process=studio.conspect.cast.tv reason=10 (USER_REQUESTED)\n')
        self.assertEqual(mp.exit_reason(dump), 'SIGNALED')
        self.assertIsNone(mp.exit_reason(''))

    def test_app_task_ids_from_stack_list(self):
        listing = ('RootTask id=1 bounds=[0,0][1080,2400] displayId=0 userId=0\n'
                   '  taskId=12: studio.conspect.cast.tv/.link.ShellActivity bounds=[0,0][1080,2400] userId=0 visible=true\n'
                   '  taskId=3: com.android.launcher3/.Launcher bounds=[0,0][1080,2400]\n')
        self.assertEqual(mp.app_task_ids(listing), ['12'])

    def test_ticks_with_the_real_lease_client_parse(self):
        # The real lease client has no probe counter and reports leases=-1 (run 51786510274 failed "no ticks").
        events = [(5, 'network-off', [])]
        out = '\n'.join(f'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},video=30,audio=47,leases=-1' for t in range(1, 40))
        v = mp.bg_verdict(out, events, 10)
        self.assertEqual(v['seconds'], 39)
        self.assertTrue(v['recovered'])

    def test_a_path_cut_a_little_before_its_scheduled_time_is_exempt(self):
        # Run 51873903508: ticks ran ~2 s ahead of the runner's schedule; path-dead-2 at 350 showed silent [348, 349].
        events = [(5, 'network-off', []), (350, 'path-dead-2', [])]
        out = '\n'.join(f'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},video={0 if t in (348, 349) else 30},audio=47,leases=-1'
                        for t in range(1, 400))
        self.assertEqual(mp.bg_verdict(out, events, 10)['silent_seconds'], [])
        # A silence well before any cut still counts.
        out2 = out.replace('t=300,video=30', 't=300,video=0')
        self.assertEqual(mp.bg_verdict(out2, events, 10)['silent_seconds'], [300])

    def test_real_ingest_line_with_source(self):
        line = ('RECV-SECOND unix_ms=7000 source=phone session=3 video=29 audio=47 idr=1 bytes=99 last_media_ms=12 '
                'longest_gap_ms=40 state=live degraded=-')
        self.assertEqual(mp.receiver_seconds(line), {7: (29, 47)})

    def test_receiver_rule_allows_only_the_network_gap(self):
        ok = dict(longest_gap_s=0, recovered_after_s=0, still_silent_at_end=False)
        rows = [dict(ok, event='lock'), dict(event='network-off', longest_gap_s=600, recovered_after_s=None,
                                              still_silent_at_end=True), dict(ok, event='network-on', longest_gap_s=8)]
        self.assertEqual(mp.require_receiver(rows), [])
        rows[0]['longest_gap_s'] = 4
        rows[2] = dict(event='network-on', longest_gap_s=31, recovered_after_s=31, still_silent_at_end=False)
        self.assertEqual(mp.require_receiver(rows), ['lock: receiver gap 4s', 'network-on: media back only after 31s'])

    def test_receiver_args_carry_base_source_and_token(self):
        r = mp.Receiver(None)
        args = mp.instrument_args('background', 'ab' * 32, [], r)
        self.assertIn('https://10.0.2.2:4446', args)
        self.assertEqual(args[args.index('moqSource') + 1], 'phone')
        self.assertEqual(args[args.index('moqToken') + 1], r.token)

    def test_two_sessions_in_one_second_are_summed(self):
        text = 'RECV-SECOND unix_ms=5000 session=1 video=10 audio=0\nRECV-SECOND unix_ms=5500 session=2 video=5 audio=20'
        self.assertEqual(mp.receiver_seconds(text), {5: (15, 20)})


class RedactTest(unittest.TestCase):
    def test_tickets_are_redacted(self):
        self.assertEqual(mp.redact('x ticket=abc123&y=1, ticket=zz'), 'x ticket=<redacted>&y=1, ticket=<redacted>')


if __name__ == '__main__':
    unittest.main()


class LiveScreensTest(unittest.TestCase):
    def test_recording_capture_error_fails_the_screens_leg(self):
        bad = mp.screens_failed({'live-recording-sending': {'state': 'OK', 'error': 'RuntimeError'}})
        self.assertIn('live-recording-sending: screenshot unavailable', bad)
        self.assertIn('live-preview: screenshot unavailable', bad)

    def test_skipped_without_receiver(self):
        self.assertIn('skipped', mp.live_screens(None, 'fp', None, Path('/nonexistent')))

    def test_required_captures_fail_when_missing_or_without_a_file(self):
        required = ('live-preview', 'live-camera-off', 'live-connecting', 'live-after-failed-start', 'live-sending',
                    'live-sending-muted', 'live-reconnecting', 'live-landscape', 'live-switched', 'live-tablet', 'live-font-2',
                    'live-tablet-landscape', 'live-font-2-landscape', 'live-interrupted', 'live-recording-sending')
        good = {name: dict(state='OK', file=f'screens/{name}.png') for name in required}
        self.assertEqual([], mp.screens_failed(good))
        self.assertEqual([], mp.screens_failed({'skipped': 'no receiver'}))
        for name in required:
            bad = dict(good)
            bad.pop(name)
            with self.subTest(missing=name):
                self.assertIn(f'{name}: screenshot unavailable', mp.screens_failed(bad))
            bad = dict(good, **{name: dict(state='OK', error='RuntimeError')})
            with self.subTest(error=name):
                self.assertIn(f'{name}: screenshot unavailable', mp.screens_failed(bad))

    def test_shots_taken_and_never_raise(self):
        import tempfile
        calls = []

        class Dev:
            def raw(self, *a, timeout=30):
                calls.append(a)
                out = b'LiveLab : rig source video=camera audio=mic iso=false\nLiveLab : sent video=5\n' if 'logcat' in a else b''
                return subprocess.CompletedProcess(a, 0, out, b'')

        class Rec:
            token = 't'
            def base(self): return 'https://[::1]:1'

        orig = mp.cc.screencap
        mp.cc.screencap = lambda d: (_ for _ in ()).throw(RuntimeError('no screen'))
        try:
            with tempfile.TemporaryDirectory() as d:
                out = Path(d) / 'screens'
                out.mkdir()
                r = mp.live_screens(Dev(), 'fp', Rec(), out, sleep=lambda s: None)
                self.assertTrue((Path(d) / 'stages-screens.json').is_file())
        finally:
            mp.cc.screencap = orig
        self.assertTrue(r['live'])
        self.assertEqual({'live-preview', 'live-camera-off', 'live-connecting', 'live-after-failed-start', 'live-sending',
                          'live-sending-muted', 'live-reconnecting', 'live-landscape', 'live-tablet', 'live-font-2',
                          'live-tablet-landscape', 'live-font-2-landscape', 'live-interrupted', 'live-recording-sending', 'live', 'source', 'fatal', 'missing_acks', 'real_source',
                          'failed-start-outcome', 'live-switch'}, set(r))
        self.assertEqual([], r['fatal'])
        self.assertEqual('RuntimeError', r['live-recording-sending']['error'])
        self.assertTrue(any('start' in a and ('--es', 'iso', '1') == a[-3:] for a in calls))
        # Every changed setting is put back.
        flat = [' '.join(map(str, a)) for a in calls]
        for undo in ('svc wifi enable', 'wm size reset', 'font_scale 1.0', 'user_rotation 0', 'pm grant'):
            self.assertTrue(any(undo in c for c in flat), undo)
        self.assertEqual('camera+mic', r['source'])
        self.assertEqual('RuntimeError', r['live-sending']['error'])
        self.assertTrue(any('op' in a and 'stop' in a for a in calls))


class LiveScreensCrashTest(unittest.TestCase):
    """Lead (run 51890651300): sending, muted and reconnecting were OK under a "keeps stopping" dialog. Any FATAL of
    ours in the leg fails that shot and every later one."""

    def test_a_fatal_fails_every_later_shot(self):
        import tempfile
        state = dict(crashed=False)

        class Dev:
            def raw(self, *a, timeout=30):
                text = ''
                if 'op' in a and 'mute' in a:
                    state['crashed'] = True  # the camera thread dies around the first mute
                if a[:2] == ('shell', 'logcat'):
                    text = 'LiveLab : rig source video=camera audio=mic iso=false\nLiveLab : sent video=5\n'
                    if state['crashed'] and 'AndroidRuntime:E' in a:
                        text += ('1.1 E AndroidRuntime: FATAL EXCEPTION: live-camera\n'
                                 '1.1 E AndroidRuntime: Process: studio.conspect.cast.tv, PID: 6821\n')
                return subprocess.CompletedProcess(a, 0, text.encode(), b'')

        class Rec:
            token = 't'
            def base(self): return 'https://[::1]:1'

        orig = mp.cc.screencap
        mp.cc.screencap = lambda d: (_ for _ in ()).throw(RuntimeError('no screen'))
        try:
            with tempfile.TemporaryDirectory() as d:
                out = Path(d) / 'screens'
                out.mkdir()
                r = mp.live_screens(Dev(), 'fp', Rec(), out, sleep=lambda s: None)
                self.assertTrue((Path(d) / 'stages-screens.json').is_file())
        finally:
            mp.cc.screencap = orig
        crashed = lambda k: any('crashed earlier' in w for w in r[k].get('why', []))
        self.assertFalse(crashed('live-sending'))
        for k in ('live-sending-muted', 'live-reconnecting', 'live-landscape', 'live-font-2'):
            self.assertEqual('FAILED', r[k]['state'], k)
            self.assertTrue(crashed(k), k)


class DeliveryTest(unittest.TestCase):
    def ticks(self, base, n, v=30, a=47, skip=()):
        return ''.join(f'INSTRUMENTATION_STATUS: moq_bg_tick=t={i},unix_ms={(base + i) * 1000 + 300},video={v},audio={a},leases=1\n'
                       for i in range(n) if i not in skip)

    def recv(self, base, n, v=30, a=47, short=None, skipped=0):
        out = ''
        for i in range(n):
            aa = a - (short or {}).get(i, 0)
            out += (f'RECV-SECOND unix_ms={(base + i) * 1000 + 600} source=phone session=1 video={v} audio={aa} idr=0 bytes=1 '
                    f'last_media_ms=1 longest_gap_ms=0 state=live degraded=- video_groups_skipped=0 video_units_skipped=0 '
                    f'audio_groups_skipped={1 if skipped else 0} audio_units_skipped={skipped}\n')
        return out

    def test_the_cut_is_excluded_and_counts_are_matched_per_second(self):
        events = [dict(event='network-off', unix_ms=1_000_050_000), dict(event='network-on', unix_ms=1_000_170_000)]
        out = self.ticks(1_000_000, 300)
        recv = ''.join(l for l in self.recv(1_000_000, 300).splitlines(True)
                       if not 1_000_050 <= int(l.split('unix_ms=')[1].split()[0]) // 1000 < 1_000_200)
        d = mp.delivery(out, recv, events, 120)
        self.assertTrue(d['judged'] and d['audio_ok'])
        self.assertEqual(d['audio_sent'], d['audio_received'])

    def test_a_shortfall_fails_and_says_how_many_were_skipped(self):
        d = mp.delivery(self.ticks(5, 200), self.recv(5, 200, short={10: 47, 11: 47}, skipped=40), [], 120)
        self.assertFalse(d['audio_ok'])
        self.assertEqual(40, d['skipped']['audio_units'])
        self.assertAlmostEqual(1 - 94 / 9400, d['audio_ratio'], places=3)

    def test_not_judged_without_wall_clock_ticks(self):
        d = mp.delivery('INSTRUMENTATION_STATUS: moq_bg_tick=t=1,video=1,audio=1,leases=1\n', self.recv(5, 3), [], 120)
        self.assertFalse(d['judged'])


class KillClockTest(unittest.TestCase):
    def row(self, **kw):
        r = dict(live_before_kill=True, killed=True, watchdog_posted_s=1.0, sticky_posted_s=2.0, tap_resumed=True,
                 alert_before_kill=False)
        r.update(kw)
        return r

    def test_an_alert_while_live_is_a_false_alarm(self):
        bad = mp.require_kill({'sigkill': self.row(alert_before_kill=True)})
        self.assertTrue(any('false alarm' in b for b in bad))

    def test_an_alert_before_the_kill_on_the_device_clock_fails(self):
        bad = mp.require_kill({'sigkill': self.row(watchdog_posted_s=-0.6)})
        self.assertTrue(any('before the kill' in b for b in bad))

    def test_device_now_falls_back_to_whole_seconds(self):
        self.assertEqual(1700000000.25, mp.device_now(lambda *a: '1700000000.25\n'))
        self.assertEqual(1700000000.0, mp.device_now(lambda *a: '1700000000.%N' if a[1].endswith('%N') else '1700000000'))


class RefillTest(unittest.TestCase):
    def test_forwards_each_new_ticket_once_and_refuses_odd_shapes(self):
        import tempfile
        calls = []

        class Dev:
            def raw(self, *a, timeout=30):
                calls.append(a)
                return subprocess.CompletedProcess(a, 0, b'', b'')

        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / 'tickets.txt.refill'
            f.write_text('4443 ticket=abc\n')
            r = mp.RefillForwarder(Dev(), f)
            self.assertEqual(1, r.forward_new())
            self.assertEqual(0, r.forward_new())
            f.write_text('4443 ticket=abc\n4443 ticket=def\n')
            self.assertEqual(1, r.forward_new())
            self.assertTrue(all('run-as' in c for c in calls))
            self.assertIn("'echo ticket=def >> files/moq-refill.txt'", calls[-1])
            f.write_text('4443 ticket=abc\n4443 ticket=def\n4443 ticket=x;rm\n')
            with self.assertRaises(Exception):
                r.forward_new()

    def test_renew_leg_runs_with_its_timeout_and_reports(self):
        self.assertEqual('renewsPlaybackLeasesWithoutGaps', mp.TEST_METHODS['renew'])
        args = mp.instrument_args('renew', 'f' * 64, [])
        self.assertIn(mp.TEST_CLASS + '#renewsPlaybackLeasesWithoutGaps', args)


class TickFormatTest(unittest.TestCase):
    def test_bg_verdict_reads_the_ticks_the_app_prints_since_unix_ms(self):
        # Run 51848850468 failed "no ticks": the regex predated the unix_ms field (21e8f13e). The app's real line:
        line = 'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},unix_ms=1798235228048,video=30,audio=47,leases=-1,audio_lag_ms=3,enc_busy=16'
        out = '\n'.join(line.format(t=t) for t in range(1, 40))
        v = mp.bg_verdict(out, mp.bg_events(), 120)
        self.assertEqual(39, v['seconds'])
        self.assertEqual([], v['silent_seconds'])


class ScreensFirstTest(unittest.TestCase):
    def test_a_failing_screenshot_leg_is_recorded_and_never_raised(self):
        import tempfile

        class Dev:
            def raw(self, *a, timeout=30):
                return subprocess.CompletedProcess(a, 0, b'', b'')

        class Rec:
            fingerprint = 'f' * 64

        orig = mp.live_screens
        mp.live_screens = lambda *a, **k: (_ for _ in ()).throw(RuntimeError('boom'))
        try:
            with tempfile.TemporaryDirectory() as d:
                r = mp.screens_first(Dev(), Rec(), Path(d))
                self.assertEqual({'error': 'RuntimeError', 'failed': ['screens leg raised RuntimeError']}, r)
                self.assertTrue((Path(d) / 'screens.json').exists())
        finally:
            mp.live_screens = orig


class DeadLinkTest(unittest.TestCase):
    def view(self, ms, leg, sending):
        return f'INSTRUMENTATION_STATUS: moq_bg_view=unix_ms={ms},leg={leg},sending={str(sending).lower()}'

    def test_state_change_is_timed_from_the_event_start(self):
        out = '\n'.join([self.view(1000, 'Live', True), self.view(11_800, 'Reconnecting', False),
                         self.view(30_000, 'Live', True), self.view(43_500, 'Reconnecting', False)])
        rows = mp.state_changes(out, [dict(event='path-dead-2', offset_ms=0, clock_error_ms=30, started_ms=10_000, unix_ms=10_050),
                                      dict(event='network-off', offset_ms=0, clock_error_ms=30, started_ms=40_000, unix_ms=40_100)])
        self.assertEqual([1800, 3500], [r['ms'] for r in rows])
        self.assertEqual([True, False], [r['ok'] for r in rows])
        self.assertEqual('Reconnecting', rows[0]['to'])

    def test_a_flip_after_path_restored_belongs_to_the_next_cut(self):
        # Run 51949868154: path-dead-2 was "left Sending after 33370 ms"; that flip was path-dead-5's.
        out = '\n'.join([self.view(1000, 'Live', True), self.view(45_400, 'Live', False)])
        ev = [dict(event='path-dead-2', offset_ms=0, clock_error_ms=10, started_ms=10_000, unix_ms=10_050),
              dict(event='path-restored-2', offset_ms=0, clock_error_ms=10, started_ms=12_000, unix_ms=12_050),
              dict(event='path-dead-5', offset_ms=0, clock_error_ms=10, started_ms=44_000, unix_ms=44_050)]
        rows = mp.state_changes(out, ev)
        self.assertEqual('never left Sending during the cut (the next flip came after path-restored)', rows[0]['why'])
        self.assertEqual((None, False), (rows[0]['ms'], rows[0]['ok']))
        self.assertEqual((1400, True), (rows[1]['ms'], rows[1]['ok']))

    def test_a_flip_stamped_just_before_the_host_event_is_immediate_not_the_next_flip(self):
        # Run 51904479070, network-off: device clock slightly behind the host's.
        out = '\n'.join([self.view(493_517, 'Live', True), self.view(520_496, 'Reconnecting', False),
                         self.view(641_268, 'Connecting', False), self.view(643_370, 'Live', True)])
        r = mp.state_changes(out, [dict(event='network-off', offset_ms=0, clock_error_ms=30, started_ms=520_520, unix_ms=520_568)])[0]
        self.assertEqual((True, 0, 'Reconnecting', True), (r['was_sending'], r['ms'], r['to'], r['ok']))

    def test_the_verdict_clock_is_the_command_start_and_the_host_part_is_shown(self):
        # Run 775f24d0 (path-dead-20, 2022 ms): the rule lands between the command's start and its return, so the
        # verdict keeps the stricter start; the time after the command returned is evidence beside it.
        out = '\n'.join([self.view(1_000, 'Live', True), self.view(11_800, 'Reconnecting', False)])
        r = mp.state_changes(out, [dict(event='path-dead-20', offset_ms=0, clock_error_ms=30, started_ms=9_700, applied_ms=10_000, unix_ms=10_050)])[0]
        self.assertEqual((2100, 1800, False), (r['ms'], r['ms_after_applied'], r['ok']))

    def test_a_flip_well_before_the_event_is_not_credited_to_it(self):
        out = '\n'.join([self.view(1_000, 'Live', True), self.view(9_000, 'Reconnecting', False), self.view(20_000, 'Live', True)])
        r = mp.state_changes(out, [dict(event='path-dead-5', offset_ms=0, clock_error_ms=30, started_ms=10_000, unix_ms=10_050)])[0]
        self.assertFalse(r['was_sending']); self.assertFalse(r['ok'])

    def test_no_state_change_or_not_sending_before_fails(self):
        rows = mp.state_changes(self.view(1000, 'Connecting', False), [dict(event='network-off', offset_ms=0, clock_error_ms=30, started_ms=5000, unix_ms=5000)])
        self.assertFalse(rows[0]['ok'])
        self.assertFalse(rows[0]['was_sending'])

    def test_path_dead_cuts_of_2_5_and_20_s_drop_and_restore_receiver_quic_and_are_allowed_gaps(self):
        ev = {label: (t, cmds) for t, label, cmds in mp.bg_events()}
        for secs in (2, 5, 20):
            t, cmds = ev[f'path-dead-{secs}']
            self.assertEqual(['__host__:iptables', '__host__:ip6tables'], [c[0] for c in cmds])
            self.assertIn(str(mp.PORT + 10), cmds[0])
            self.assertEqual('-I', cmds[0][1])
            self.assertEqual('-D', ev[f'path-restored-{secs}'][1][0][1])
            self.assertEqual(t + secs, ev[f'path-restored-{secs}'][0])
        self.assertEqual([], mp.require_receiver([dict(event='path-dead-20', longest_gap_s=25, still_silent_at_end=False)]))
        self.assertTrue(mp.require_receiver([dict(event='path-restored-5', longest_gap_s=99, still_silent_at_end=False)]))

    def test_the_2_s_cut_must_stay_on_the_same_connection(self):
        def tick(ms, stalls, rec, switches, redials):
            return (f'INSTRUMENTATION_STATUS: moq_bg_tick=t=1,unix_ms={ms},video=30,audio=47,leases=-1,audio_lag_ms=1,'
                    f'enc_busy=0,unconfirmed_video=0,unconfirmed_audio=0,stalls={stalls},stalls_recovered={rec},'
                    f'switches={switches},redials={redials}')
        events = [dict(event='path-dead-2', started_ms=10_000, unix_ms=10_000),
                  dict(event='path-restored-2', unix_ms=12_000),
                  dict(event='path-dead-5', started_ms=60_000, unix_ms=60_000),
                  dict(event='path-restored-5', unix_ms=65_000)]
        ok = '\n'.join([tick(9_000, 0, 0, 0, 0), tick(13_000, 1, 1, 0, 0), tick(59_000, 1, 1, 0, 0), tick(70_000, 2, 1, 1, 0)])
        rows = mp.path_cuts(ok, events)
        self.assertEqual(dict(cut_s=2, stalls=1, stalls_recovered=1, switches=0, redials=0, same_connection=True), rows[0])
        self.assertEqual(1, rows[1]['switches'])
        self.assertNotIn('same_connection', rows[1])
        bad = '\n'.join([tick(9_000, 0, 0, 0, 0), tick(13_000, 1, 0, 1, 0)])
        self.assertFalse(mp.path_cuts(bad, events)[0]['same_connection'])

    def test_unproven_steps_are_counted_outside_the_cuts(self):
        tick = 'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},unix_ms={ms},video=30,audio=47,stalls=0,stalls_recovered=0,switches=0,redials=0,unproven={u}'
        out = '\n'.join(tick.format(t=t, ms=t * 1000, u=u) for t, u in [(1, 0), (5, 2), (9, 9), (40, 10), (60, 13)])
        ev = [dict(event='path-dead-2', offset_ms=0, clock_error_ms=5, started_ms=6_000, unix_ms=6_000),
              dict(event='path-restored-2', offset_ms=0, clock_error_ms=5, started_ms=8_000, unix_ms=8_000)]
        self.assertEqual(7, mp.path_cuts(out, ev)[0]['unproven'])  # 2 -> 9 inside [6 s, 23 s]
        self.assertEqual(6, mp.unproven_outside_cuts(out, ev))     # 13 in all, 7 inside
        self.assertIsNone(mp.unproven_outside_cuts(out.replace(',unproven=', ',x='), ev))

    def test_unconfirmed_units_count_as_sent_and_are_reported(self):
        tick = 'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},unix_ms={ms},video=30,audio={a},leases=-1,audio_lag_ms=1,enc_busy=0,unconfirmed_video=0,unconfirmed_audio={u}'
        out = '\n'.join(tick.format(t=i, ms=1_000_000 + i * 1000, a=47 - (10 if i == 5 else 0), u=10 if i == 5 else 0)
                        for i in range(1, 20))
        recv = '\n'.join(f'RECV-SECOND unix_ms={1_000_000 + i * 1000} session=1 video=30 audio={37 if i == 5 else 47}'
                         for i in range(1, 20))
        d = mp.delivery(out, recv, [], 120)
        self.assertEqual(19 * 47, d['audio_sent'])
        self.assertEqual(19 * 47 - 10, d['audio_received'])
        self.assertEqual(10, d['unconfirmed_audio'])
        self.assertEqual(10, d['unconfirmed_audio_outside_cut'])


class CombinedTest(unittest.TestCase):
    """Probe-based combined round: sending, return playing and the ISO through a 15 s cut (lead, #1070)."""
    CLOCK = mp.clock_offset(lambda: 1.0055, iter([1.0, 1.011]).__next__, samples=1)
    EVENTS = [dict(event='network-off', unix_ms=60_000, **CLOCK, exit=[0]),
              dict(event='network-on', unix_ms=75_000, **CLOCK, exit=[0])]
    CLEAN = dict(gaps_over_100ms=0, regressions=0, repeats=0, video_packet_order_violations=0, audio_coverage_ok=True,
                 picture_span_us_floor=150_000_000)
    RECEIVER = {s: (30, 47) for s in range(76, 149)}

    def out(self, back=True):
        lines = []
        for s in range(0, 150):
            cut = 60 <= s < 75 or (not back and s >= 75)
            lines.append(f'INSTRUMENTATION_STATUS: moq_combined_tick=unix_ms={s * 1000 + 500},video={0 if cut else 30},'
                         f'audio=47,sending={str(not cut).lower()},return_playing={str(not cut).lower()},'
                         f'return_frames={0 if cut else 48000},iso=true,iso_problem=null')
        return '\n'.join(lines)

    def test_passes_when_everything_resumes_and_the_iso_is_frame_complete(self):
        v = mp.combined_verdict(self.out(), self.EVENTS, dict(self.CLEAN), self.RECEIVER)
        self.assertTrue(v['ok'], v['failures'])
        self.assertEqual((v['cut_ticks'], v['send_back_after_s'], v['return_back_after_s']), (15, 0, 0))

    def test_receiver_must_confirm_both_tracks_inside_post_cut_window(self):
        for receiver in ({}, {75: (30, 47)}, {76: (30, 0), 77: (0, 47)}, {119: (30, 47)}):
            v = mp.combined_verdict(self.out(), self.EVENTS, dict(self.CLEAN), receiver)
            self.assertEqual(v['failures'], ['receiver did not confirm audio and video after the cut'])

    def test_each_leg_must_recover_promptly_and_stay_back(self):
        for good in (range(145, 146), range(110, 150), range(78, 85), range(76, 149)):
            for leg, field in [('sending', 'audio=47'), ('sending', 'video=30'), ('return', 'return_frames=48000'),
                               ('receiver', None)]:
                with self.subTest(good=good, leg=leg, field=field):
                    lines = self.out().splitlines()
                    recv = dict(self.RECEIVER)
                    for s in range(75, 150):
                        if s not in good:
                            if field:
                                lines[s] = lines[s].replace(field, field.split('=')[0] + '=0')
                            else:
                                recv.pop(s, None)
                    if not field and good.stop == 149:
                        del recv[120]  # a missing receiver bucket is not evidence
                    v = mp.combined_verdict('\n'.join(lines), self.EVENTS, self.CLEAN, recv)
                    self.assertTrue(any(leg in f for f in v['failures']), v)

    def test_no_compressed_recovery_clock_or_abbreviated_tail(self):
        lines = self.out().splitlines()
        for ticks in (lines[:83], lines[:75] + lines[145:], lines[:90] + lines[100:]):
            self.assertFalse(mp.combined_verdict('\n'.join(ticks), self.EVENTS, self.CLEAN, self.RECEIVER)['ok'])

    def test_recovery_uses_elapsed_milliseconds_not_the_number_of_ticks(self):
        # Each tick takes 1.1 s after restore. Tick 28 is late despite its small index.
        lines = self.out().splitlines()
        for s in range(75, 150):
            lines[s] = lines[s].replace(str(s * 1000 + 500), str(75_500 + (s - 75) * 1100), 1)
            if s < 103:
                lines[s] = lines[s].replace('return_frames=48000', 'return_frames=0')
        recv = {s: (30, 47) for s in range(76, 156)}
        v = mp.combined_verdict('\n'.join(lines), self.EVENTS, self.CLEAN, recv)
        self.assertEqual(v['return_back_after_s'], 31)
        self.assertTrue(any('return' in f for f in v['failures']))
        self.assertTrue(any('ISO picture span' in f for f in v['failures']))

    def test_tick_evidence_must_be_present(self):
        for field in ('unix_ms=120500,', 'audio=47,', 'return_playing=true,', 'iso=true,'):
            lines = self.out().splitlines()
            lines[120] = lines[120].replace(field, '')
            self.assertFalse(mp.combined_verdict('\n'.join(lines), self.EVENTS, self.CLEAN, self.RECEIVER)['ok'], field)

    def test_jitter_can_skip_a_receiver_label_without_interrupting_recovery(self):
        def log(early=119_990, late=121_010, source='cam', session=1, video=31, extra=''):
            rows = [f'RECV-SECOND unix_ms={s * 1000 + 500} source=cam session=1 video=30 audio=47'
                    for s in self.RECEIVER if s not in (119, 120, 121)]
            rows.extend((f'RECV-SECOND unix_ms={early} source=cam session=1 video=30 audio=47',
                         f'RECV-SECOND unix_ms={late} source={source} session={session} video={video} audio=48', extra))
            return mp.receiver_seconds('\n'.join(rows))
        self.assertTrue(mp.combined_verdict(self.out(), self.EVENTS, self.CLEAN, log())['ok'])
        for recv in (log(early=119_500), log(source='other'), log(session=2), log(video=1),
                     log(extra='RECV-SECOND unix_ms=120500 source=cam session=1 video=0 audio=0')):
            self.assertFalse(mp.combined_verdict(self.out(), self.EVENTS, self.CLEAN, recv)['ok'])

    def test_iso_span_must_cover_the_actual_take(self):
        for span in (None, 1_000_000, 147_999_999):
            iso = dict(self.CLEAN)
            if span is None:
                del iso['picture_span_us_floor']
            else:
                iso['picture_span_us_floor'] = span
            v = mp.combined_verdict(self.out(), self.EVENTS, iso, self.RECEIVER)
            self.assertTrue(any('ISO picture span' in f for f in v['failures']), v)
        v = mp.combined_verdict(self.out(), self.EVENTS, dict(self.CLEAN, picture_span_us_floor=148_000_000), self.RECEIVER)
        self.assertTrue(v['ok'], v['failures'])

    def test_cut_without_sending_interruption_fails(self):
        v = mp.combined_verdict(self.out().replace('sending=false', 'sending=true'), self.EVENTS, dict(self.CLEAN), self.RECEIVER)
        self.assertEqual(v['failures'], ['no sending interruption observed inside the cut'])

    def test_unsuccessful_or_missing_cut_command_fails(self):
        for index in range(2):
            for codes in ([0, 1], [], None):
                events = [dict(e) for e in self.EVENTS]
                if codes is None:
                    del events[index]['exit']
                else:
                    events[index]['exit'] = codes
                v = mp.combined_verdict(self.out(), events, dict(self.CLEAN), self.RECEIVER)
                self.assertEqual(v['failures'], [f"{events[index]['event']}: command success not recorded"])

    def test_an_iso_picture_gap_fails(self):
        v = mp.combined_verdict(self.out(), self.EVENTS, dict(self.CLEAN, gaps_over_100ms=2), self.RECEIVER)
        self.assertEqual(v['failures'], ['ISO gaps_over_100ms=2'])

    def test_no_resume_or_no_file_fails(self):
        v = mp.combined_verdict(self.out(back=False), self.EVENTS, None, None)
        self.assertIn('sending never resumed after the cut', v['failures'])
        self.assertIn('return never resumed after the cut', v['failures'])
        self.assertIn('no ISO file', v['failures'])

    def test_the_iso_stopping_mid_take_fails(self):
        out = self.out().replace('unix_ms=30500,video=30,audio=47,sending=true,return_playing=true,return_frames=48000,iso=true',
                                 'unix_ms=30500,video=30,audio=47,sending=true,return_playing=true,return_frames=48000,iso=false')
        v = mp.combined_verdict(out, self.EVENTS, dict(self.CLEAN), None)
        self.assertIn('ISO not recording for a whole second after start', v['failures'])

    def test_instrument_args_select_the_combined_method(self):
        recv = type('R', (), dict(base=lambda self: 'https://10.0.2.2:4446', token='t0k'))()
        args = mp.instrument_args('combined', 'ab' * 32, [], recv)
        self.assertIn(mp.BG_CLASS + '#sendsPlaysAndRecordsThroughACut', args)
        self.assertEqual(args[args.index('moqSeconds') + 1], str(mp.COMBINED_S))

    def test_the_return_is_pinned_to_the_probe_not_the_receiver(self):
        """Run 51862616491: the combined return was pinned to the receiver's certificate and never played."""
        recv = type('R', (), dict(base=lambda self: 'https://10.0.2.2:4446', token='t0k'))()
        args = mp.instrument_args('combined', 'ab' * 32, [], recv, play_fingerprint='cd' * 32)
        self.assertEqual('cd' * 32, args[args.index('moqPlayFingerprint') + 1])
        self.assertEqual('ab' * 32, args[args.index('moqFingerprint') + 1])


class ScreenStateTest(unittest.TestCase):
    """Lead, after run 51856589238: a crash dialog was reported as a fine screenshot. Each capture is judged."""
    LIVE = mp.LIVE_ACTIVITY

    def sh(self, focus, resumed, pid):
        def run(*a, t=30):
            if a[:3] == ('dumpsys', 'window', 'windows'):
                return f'  mCurrentFocus=Window{{1 u0 {focus}}}\n'
            if a[:3] == ('dumpsys', 'activity', 'activities'):
                return f'  topResumedActivity=ActivityRecord{{2 u0 {resumed} t9}}\n' if resumed else ''
            if a[0] == 'pidof':
                return pid
            ui = self.ui(a)
            return '' if ui is None else ui
        return run

    def setUp(self):
        self.ui = FakeUi()

    def test_no_ui_dump_fails_and_is_never_read_as_no_crash(self):
        # Lead (run 51926574209): every dump held only the tty line, so the crash check never saw a tree. A failed
        # dump is named for what it was, and the previous screen's file can never stand in for it.
        base = self.sh(self.LIVE, self.LIVE, '4242')
        self.ui.files[mp.UI_DUMP_PATH] = TREE          # the previous screen's tree, still on the device
        self.ui.tree = 'ERROR: could not get idle state.'
        r = mp.screen_state(base, self.LIVE, '4242')
        self.assertEqual('FAILED', r['state'])
        self.assertEqual(['no UI dump: could not get idle state (the window kept changing)'], r['why'])
        self.assertEqual('', mp.ui_tree(r['ui_raw']))

    def test_the_tty_dump_the_harness_used_returns_no_tree(self):
        # The old call, against the device's real answer: only the message line. Caught here, not on the emulator.
        self.assertEqual('UI hierchary dumped to: /dev/tty\n', self.ui(('uiautomator', 'dump', '/dev/tty')))
        self.assertEqual('', mp.ui_tree(self.ui(('uiautomator', 'dump', '/dev/tty'))))
        self.assertTrue(mp.ui_tree(mp.ui_dump(lambda *a, t=30: self.ui(a))))

    def test_an_empty_dump_file_is_named(self):
        sh = lambda *a, t=30: '' if a[0] == 'cat' else self.ui(a)
        self.assertEqual('the dump file was empty', mp.ui_dump_failure(mp.ui_dump(sh)))

    def test_a_real_keeps_stopping_tree_is_a_crash(self):
        # A tree in the shape uiautomator writes for Android 15's "keeps stopping" dialog (package android, the
        # alertTitle text and the two buttons), over the live screen; the focus line names our activity.
        self.ui.tree = (
            "<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\">"
            '<node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="android" content-desc="" '
            'checkable="false" checked="false" clickable="false" enabled="true" focusable="false" focused="false" '
            'scrollable="false" long-clickable="false" password="false" selected="false" bounds="[63,1014][1017,1386]">'
            '<node index="0" text="Conspect keeps stopping" resource-id="android:id/alertTitle" class="android.widget.TextView" '
            'package="android" content-desc="" bounds="[126,1077][954,1149]" />'
            '<node index="1" text="App info" resource-id="android:id/aerr_app_info" class="android.widget.Button" '
            'package="android" content-desc="" bounds="[63,1191][1017,1288]" />'
            '<node index="2" text="Close app" resource-id="android:id/aerr_close" class="android.widget.Button" '
            'package="android" content-desc="" bounds="[63,1288][1017,1386]" />'
            '</node></hierarchy>')
        r = mp.screen_state(self.sh(self.LIVE, self.LIVE, '4242'), self.LIVE, '4242')
        self.assertEqual(['crash or ANR dialog has focus'], r['why'])
        self.assertEqual(4, r['ui_nodes'])

    def test_controls_missing_from_the_accessibility_tree_are_named(self):
        tree = '<hierarchy><node content-desc="Record ISO"/><node content-desc="Hold to stop live"/></hierarchy>'
        self.assertEqual(["control 'Switch' is not in the accessibility tree"],
                         mp.spoken_controls(tree, ['Record ISO', 'Hold to stop live', 'Switch']))
        self.assertEqual('', mp.ui_tree('ERROR: could not get idle state.'))

    def test_the_live_screen_with_its_pid_is_ok(self):
        r = mp.screen_state(self.sh(self.LIVE, self.LIVE, '4242\n'), self.LIVE, '4242')
        self.assertEqual(('OK', []), (r['state'], r['why']))

    def test_a_crash_dialog_fails(self):
        r = mp.screen_state(self.sh('Application Error: studio.conspect.cast.tv', 'com.google.android.apps.nexuslauncher/.NexusLauncherActivity', ''),
                            self.LIVE, '4242')
        self.assertEqual('FAILED', r['state'])
        self.assertTrue(any('crash' in w for w in r['why']))
        self.assertTrue(any('not ' + self.LIVE in w for w in r['why']))
        self.assertTrue(any('pid changed' in w for w in r['why']))

    def test_the_home_screen_fails(self):
        r = mp.screen_state(self.sh('com.google.android.apps.nexuslauncher/.NexusLauncherActivity',
                                    'com.google.android.apps.nexuslauncher/.NexusLauncherActivity', '4242'), self.LIVE, '4242')
        self.assertEqual('FAILED', r['state'])

    def test_a_restarted_process_fails(self):
        r = mp.screen_state(self.sh(self.LIVE, self.LIVE, '5000'), self.LIVE, '4242')
        self.assertEqual(['app pid changed (4242 -> 5000)'], r['why'])

    def test_a_keeps_stopping_dialog_seen_only_in_the_ui_text_fails(self):
        # Run 51890651300: no crash words in the focus line, the live screen resumed, the same pid; the dialog's text.
        base = self.sh(self.LIVE, self.LIVE, '4242')

        self.ui.tree = '<hierarchy><node text="Conspect keeps stopping" class="android.widget.TextView"/></hierarchy>'

        def run(*a, t=30):
            return base(*a, t=t)
        r = mp.screen_state(run, self.LIVE, '4242')
        self.assertEqual(['crash or ANR dialog has focus'], r['why'])

    def test_the_focus_from_plain_dumpsys_window_is_read(self):
        def run(*a, t=30):
            if a == ('dumpsys', 'window'):
                return '  mCurrentFocus=Window{9 u0 Application Not Responding: studio.conspect.cast.tv}\n'
            if a[:3] == ('dumpsys', 'activity', 'activities'):
                return f'  topResumedActivity=ActivityRecord{{2 u0 {self.LIVE} t9}}\n'
            return '4242' if a[0] == 'pidof' else ''
        self.assertEqual('FAILED', mp.screen_state(run, self.LIVE, '4242')['state'])

    def test_crash_on_screen_ignores_ordinary_text(self):
        self.assertFalse(mp.crash_on_screen('mCurrentFocus=Window{1 u0 x/.live.ui.LiveActivity}', '<node text="Sending camera + mic"/>'))
        self.assertTrue(mp.crash_on_screen('', '<node text="Conspect isn\'t responding"/>'))

    def test_screens_failed_collects_states_and_fatal(self):
        bad = mp.screens_failed({'live-preview': dict(state='FAILED', why=['crash or ANR dialog has focus']),
                                 'live-sending': dict(state='OK', why=[]), 'live': True,
                                 'fatal': ['E AndroidRuntime: FATAL EXCEPTION: main']})
        self.assertEqual('live-preview: crash or ANR dialog has focus', bad[0])
        self.assertEqual('FATAL EXCEPTION: E AndroidRuntime: FATAL EXCEPTION: main', bad[-1])

    def test_a_native_crash_is_named_with_its_thread_and_frames_and_another_process_is_foreign(self):
        log = ('  1798297477.900 18688 19601 F libc    : Fatal signal 11 (SIGSEGV), code 1 (SEGV_MAPERR), fault addr 0x7a '
               'in tid 19601 (live-camera), pid 18688 (studio.conspect.cast.tv)\n'
               '  1798297477.910 20003 20003 F DEBUG   :       #00 pc 00000000000c1a3c  /apex/libc.so (memcpy+12)\n'
               '  1798297477.900 900 901 F libc    : Fatal signal 6 (SIGABRT), code -1 in tid 901 (x), pid 900 (com.android.systemui)\n')
        foreign = []
        got = mp.fatal_lines(log, foreign)
        self.assertEqual('NATIVE CRASH SIGSEGV on thread live-camera', got[0])
        self.assertIn('memcpy', got[1])
        self.assertEqual(2, len(got))
        self.assertEqual(['com.android.systemui: native SIGABRT'], foreign)

    def test_run_51969933772_our_cut_name_and_no_backtrace(self):
        # The RED stress run: libc names the process by its 15-character tail, crash_dump could not read it, so
        # there is no DEBUG block and no tombstone. The verdict said only "the process changed".
        log = ('         1798303152.636 19433 19471 I LiveRig : lab restart encoder\n'
               '         1798303152.642 19433 19471 I LiveRig : lab restart iso\n'
               '--------- beginning of crash\n'
               '         1798303152.702 19433 22245 F libc    : Fatal signal 11 (SIGSEGV), code 2 (SEGV_ACCERR), fault addr '
               '0x7c66921600f0 in tid 22245 (live-camera), pid 19433 (onspect.cast.tv)\n'
               '         1798303152.970 22286 22286 E DEBUG   : failed to open directory /proc/22245/fd: No such file or directory\n'
               '         1798303152.970 22286 22286 F crash_dump64: crash_dump.cpp:638] failed to get process threads: No such file or directory\n')
        foreign = []
        got = mp.fatal_lines(log, foreign)
        self.assertEqual([], foreign)
        self.assertEqual('NATIVE CRASH SIGSEGV on thread live-camera', got[0])
        self.assertTrue(got[1].startswith('  native: no backtrace (crash_dump wrote none'), got)
        self.assertEqual({19433}, mp.app_pids(log))
        # Without our lines the pid is unknown; the cut name alone is still ours, another 15-character tail is not.
        self.assertTrue(mp.fatal_lines(log.split('--------- beginning of crash\n')[1]))
        other = []
        self.assertEqual([], mp.fatal_lines('  1.0 900 901 F libc    : Fatal signal 6 (SIGABRT), code -1 in tid 901 (x), '
                                            'pid 900 (ndroid.systemui)\n', other))
        self.assertEqual(['ndroid.systemui: native SIGABRT'], other)
        self.assertIn('NATIVE CRASH', mp.stress_verdict('19433', '22303', True, 100, 400,
                                                         [f for f in got if f.startswith('NATIVE CRASH')])[0])

    def test_stress_fails_on_a_native_crash_a_new_pid_an_unfinished_series_or_stopped_video(self):
        self.assertEqual([], mp.stress_verdict('10', '10', True, 100, 400, []))
        self.assertIn('NATIVE CRASH', mp.stress_verdict('10', '', True, 100, 400, ['NATIVE CRASH SIGSEGV on thread live-camera'])[0])
        self.assertIn('process changed', mp.stress_verdict('10', '11', True, 100, 400, [])[0])
        self.assertIn('did not finish', mp.stress_verdict('10', '10', False, 100, 400, [])[0])
        self.assertIn('no video', mp.stress_verdict('10', '10', True, 100, 100, [])[0])

    def test_fatal_lines_pick_the_exception_block(self):
        log = ('1.0 I ActivityManager: Start proc\n1.1 E AndroidRuntime: FATAL EXCEPTION: main\n'
               '1.1 E AndroidRuntime: java.lang.UnsupportedOperationException: TextureView doesn\'t support displaying a background drawable\n')
        lines = mp.fatal_lines(log)
        self.assertIn('FATAL EXCEPTION', lines[0])
        self.assertIn('UnsupportedOperationException', lines[1])

    def test_stress_round_requires_two_increasing_samples_after_completion(self):
        def sent(t, count):
            return f'{t}.000 10 11 I LiveLab: sent video={count} audio=99\n'

        pre = sent(1, 100) + sent(2, 300)
        done = f'3.000 10 11 I LiveLab: stress done n={mp.STRESS_RESTARTS}\n'
        for post, passes in (('', False), (sent(4, 400), False),
                             (sent(4, 400) + sent(6, 400), False),
                             (sent(4, 400) + sent(6, 460), True)):
            with self.subTest(post=post), tempfile.TemporaryDirectory() as tmp:
                device = Mock()
                device.raw.side_effect = lambda *a, **kw: subprocess.CompletedProcess(
                    a, 0, (pre + done + post if '-b' in a else sent(1, 100)).encode())
                sh = lambda command, *args: '10' if command == 'pidof' else done
                failures = mp.stress_round(device, Mock(), sh, Path(tmp), sleep=lambda _: None)
                self.assertEqual(passes, not failures, failures)


class FatalAttributionTest(unittest.TestCase):
    def test_another_process_is_reported_not_counted(self):
        log = ('1.0 E AndroidRuntime: FATAL EXCEPTION: SystemUIBg-1\n1.0 E AndroidRuntime: Process: com.android.systemui, PID: 1012\n'
               '1.0 E AndroidRuntime: java.lang.IllegalArgumentException: Unknown authority com.google.android.flipendo.api\n'
               '2.0 E AndroidRuntime: FATAL EXCEPTION: main\n2.0 E AndroidRuntime: Process: studio.conspect.cast.tv, PID: 77\n'
               '2.0 E AndroidRuntime: java.lang.IllegalStateException: ours\n')
        foreign = []
        ours = mp.fatal_lines(log, foreign)
        self.assertTrue(any('ours' in l for l in ours))
        self.assertFalse(any('flipendo' in l for l in ours))
        self.assertEqual(1, len(foreign))
        self.assertIn('com.android.systemui', foreign[0])


class ScreenSaysTest(unittest.TestCase):
    def test_an_away_alert_over_the_live_screen_is_seen(self):
        rec = f'  NotificationRecord(0x0abc: pkg={mp.es.APP_ID} user=UserHandle{{0}} id=1072 tag=null importance=4 key=0|x)'
        self.assertTrue(mp.away_alert_shown(rec))
        self.assertFalse(mp.away_alert_shown(rec.replace('id=1072', 'id=1070')))
        self.assertFalse(mp.away_alert_shown(rec.replace(mp.es.APP_ID, 'com.other')))

    def test_a_shot_must_say_the_state_its_name_claims(self):
        says = dict(chip='Not live · nothing sent', pill='-', picture='shown')
        self.assertEqual([], mp.says_mismatch(says, dict(chip='^Not live')))
        self.assertTrue(mp.says_mismatch(says, dict(chip='^Sending')))
        self.assertEqual(['no screen state line'], mp.says_mismatch({}, dict(chip='^Sending')))
        self.assertTrue(mp.says_mismatch(dict(chip='Sending camera + mic', pill='-'), dict(chip='^Sending', pill='MUTED')))

    def test_a_past_outcome_next_to_sending_fails_any_shot(self):
        # Run 51873903508: the chip said Sending while the old "Didn't go live" banner stayed up.
        bad = mp.says_mismatch(dict(chip='Sending camera + mic', banner="Didn't go live · nothing was sent"), dict(chip='^Sending'))
        self.assertTrue(any('contradicts' in b for b in bad))
        self.assertEqual([], mp.says_mismatch(dict(chip='Sending camera + mic', banner='-'), dict(chip='^Sending')))
        self.assertEqual([], mp.says_mismatch(dict(chip='Not live', banner="Didn't go live · nothing was sent"),
                                              dict(chip='^Not live', banner="^Didn't go live")))


class OpenEveryScreenTest(unittest.TestCase):
    def dev(self, crash_on=None):
        state = {'screen': None, 'pid': '100', 'acks': ''}
        ui = FakeUi()

        class Dev:
            def raw(self, *a, timeout=30):
                out = ''
                if 'seq' in a:  # the lab acknowledges each op (ci_moq_probe.lab_op)
                    state['acks'] += f"I LiveLab : op={a[a.index('op') + 1]} ack={a[a.index('seq') + 1]}\n"
                if 'logcat' in a and '-s' in a and 'LiveLab:I' in a:
                    return subprocess.CompletedProcess(a, 0, state['acks'].encode(), b'')
                if a[:2] == ('shell', 'am') and 'start' in a:
                    name = a[a.index('screen') + 1] if 'open' in a else 'live'
                    state['screen'] = name
                    state['pid'] = str(int(state['pid']) + 1)
                elif a[:2] == ('shell', 'pidof'):
                    out = '' if state['screen'] == crash_on else state['pid']
                elif a[:4] == ('shell', 'dumpsys', 'activity', 'activities'):
                    act = dict(mp.SCREENS).get(state['screen'], '')
                    out = '' if state['screen'] == crash_on else f'topResumedActivity=ActivityRecord{{1 u0 {act} t1}}\n'
                elif a[:4] == ('shell', 'dumpsys', 'window', 'windows'):
                    out = 'mCurrentFocus=Window{1 u0 Application Error: x}\n' if state['screen'] == crash_on else 'mCurrentFocus=Window{1 u0 app}\n'
                elif ui(a[1:]) is not None:
                    out = ui(a[1:])
                elif 'logcat' in a and '-d' in a and crash_on:
                    out = 'E AndroidRuntime: FATAL EXCEPTION: main\n'
                return subprocess.CompletedProcess(a, 0, out.encode(), b'')
        return Dev()

    def test_all_screens_open(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            rows = mp.open_every_screen(self.dev(), Path(d), sleep=lambda s: None)
        self.assertEqual({n for n, _ in mp.SCREENS}, set(rows))
        self.assertTrue(all(r['state'] == 'OK' for r in rows.values()), rows)

    def test_a_crash_on_open_fails_the_run(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d, self.assertRaises(mp.es.Fail) as cm:
            mp.open_every_screen(self.dev(crash_on='live'), Path(d), sleep=lambda s: None)
        self.assertIn('live:', str(cm.exception))
        self.assertIn('FATAL EXCEPTION', str(cm.exception))


class IsoKillVerdictTest(unittest.TestCase):
    """#1070 (lead): a SIGKILL mid-take loses seconds of the ISO, never the take."""
    good = dict(gaps_over_100ms=0, regressions=0, repeats=0, video_packet_order_violations=0, picture_span_us_floor=24_000_000,
                audio_coverage_ok=True)

    def test_recovery_requires_positive_audio_coverage_evidence(self):
        for value in (False, None, 1):
            with self.subTest(value=value):
                self.assertIn('ISO audio coverage not confirmed', mp.iso_kill_verdict(
                    [dict(status='RECOVERED')], dict(self.good, audio_coverage_ok=value), 25))
        missing = self.good.copy()
        del missing['audio_coverage_ok']
        self.assertIn('ISO audio coverage not confirmed', mp.iso_kill_verdict([dict(status='RECOVERED')], missing, 25))

    def test_a_recovered_take_within_two_seconds_passes(self):
        self.assertEqual([], mp.iso_kill_verdict([dict(status='RECOVERED')], self.good, 25.5))

    def test_more_than_two_seconds_lost_fails(self):
        bad = mp.iso_kill_verdict([dict(status='RECOVERED')], self.good, 26.5)
        self.assertTrue(any('max loss' in b for b in bad))

    def test_no_take_a_wrong_status_or_a_bad_file_fails(self):
        self.assertTrue(mp.iso_kill_verdict([], None, 25))
        self.assertTrue(mp.iso_kill_verdict([dict(status='INTERRUPTED')], self.good, 25))
        self.assertTrue(mp.iso_kill_verdict([dict(status='RECOVERED')], dict(error='x'), 25))
        self.assertTrue(mp.iso_kill_verdict([dict(status='RECOVERED')], dict(self.good, gaps_over_100ms=1), 25))


class RealSourceTest(unittest.TestCase):
    """Lead: one round with the real camera and mic sending, video units counted at the receiver."""

    def test_proof_needs_camera_mic_and_units_at_the_receiver(self):
        secs = {100: (25, 47), 101: (30, 47), 120: (99, 99)}
        p = mp.real_source_proof('camera+mic', secs, 100, 110)
        self.assertEqual((55, 94, True), (p['receiver_video_units'], p['receiver_audio_units'], p['ok']))
        self.assertFalse(mp.real_source_proof('pattern+tone', secs, 100, 110)['ok'])
        self.assertFalse(mp.real_source_proof('camera+mic', {100: (0, 47)}, 100, 110)['ok'])

    def test_a_missing_proof_fails_the_screens_leg(self):
        self.assertTrue(mp.real_source_failed({'live': True}))
        self.assertEqual([], mp.real_source_failed({'real_source': dict(ok=True)}))
        self.assertEqual([], mp.real_source_failed({'skipped': 'no receiver'}))
        # Lead (#1070): the camera switch, proven or the leg fails.
        self.assertTrue(mp.switch_failed({'live': True}))
        self.assertTrue(mp.switch_failed({'live-switch': dict(ok=False, problems=['x'])}))
        # The five fast taps (lead) are part of the proof: a switch alone no longer passes.
        self.assertEqual([], mp.switch_failed({'live-switch': dict(ok=True), 'live-switch-taps': dict(ok=True)}))
        self.assertEqual([], mp.switch_failed({'skipped': 'no receiver'}))


class FaultRoundTest(unittest.TestCase):
    """Lead (run 51890651300): one source's throw fails that source only; the process and the other media go on."""

    def series(self, video, audio):
        return [(100.0 + 2 * i, v, a) for i, (v, a) in enumerate(zip(video, audio))]

    def test_the_other_medium_counting_and_the_faulted_one_back_passes(self):
        s = self.series([10, 20, 20, 25, 35, 45], [40, 90, 140, 190, 240, 290])
        self.assertEqual([], mp.fault_verdict('camera', 'video', s, 101.0, '42', '42', True))

    def test_a_stalled_other_medium_fails(self):
        s = self.series([10, 20, 30, 40, 50, 60], [40, 90, 90, 90, 140, 190])
        bad = mp.fault_verdict('camera', 'video', s, 101.0, '42', '42', True)
        self.assertTrue(any('audio stopped counting' in b for b in bad), bad)

    def test_the_faulted_medium_not_back_fails(self):
        s = self.series([10, 20, 20, 20, 20, 20], [40, 90, 140, 190, 240, 290])
        self.assertTrue(any('did not come back' in b for b in mp.fault_verdict('camera', 'video', s, 101.0, '42', '42', True)))

    def test_a_new_pid_or_a_fault_that_never_fired_fails(self):
        s = self.series([10, 20, 30, 40, 50, 60], [40, 90, 140, 190, 240, 290])
        self.assertTrue(any('pid changed' in b for b in mp.fault_verdict('iso', None, s, 101.0, '42', '77', True)))
        self.assertTrue(any('never fired' in b for b in mp.fault_verdict('iso', None, s, 101.0, '42', '42', False)))

    def test_iso_fault_requires_both_media_to_keep_counting(self):
        s = self.series([10, 20, 20, 30, 40, 50], [40, 90, 140, 190, 240, 290])
        self.assertTrue(any('video stopped counting' in b for b in mp.fault_verdict('iso', None, s, 101.0, '42', '42', True)))

    def test_sent_series_reads_lab_lines(self):
        log = '         1798257940.117  6821  6821 I LiveLab : sent video=1 audio=67 t=7\n'
        self.assertEqual([(1798257940.117, 1, 67)], mp.sent_series(log))


class ControlsLayoutTest(unittest.TestCase):
    """Lead (run 51904479070): landscape drew the five controls over each other and the screenshot passed. The app
    logs its own boxes and cut-off labels, which a UI dump cannot say."""
    LABELS = ['Record ISO', 'Mic on', 'Hold to stop live', 'Return off', 'Switch']

    def line(self, boxes, win=(0, 0, 2400, 1080)):
        parts = [f'win=[{win[0]},{win[1]}][{win[2]},{win[3]}]']
        parts += [f'{d}=[{a},{b}][{c},{e}]' + ('clipped' if cut else '') for d, (a, b, c, e), cut in
                  [(x[0], x[1], x[2] if len(x) > 2 else False) for x in boxes]]
        return '|'.join(parts)

    def test_a_clean_row_of_full_targets_passes(self):
        boxes = [(l, (100 + i * 300, 900, 268 + i * 300, 1068)) for i, l in enumerate(self.LABELS)]
        r = mp.controls_layout(self.line(boxes), self.LABELS, 420)
        self.assertEqual([], r['problems'])
        self.assertEqual([100, 900, 268, 1068], r['boxes']['Record ISO'])

    def test_the_landscape_pile_up_fails_with_overlap_and_size(self):
        boxes = [(l, (1960, 860 + i * 20, 2120, 1000 + i * 20)) for i, l in enumerate(self.LABELS)]
        r = mp.controls_layout(self.line(boxes), self.LABELS, 420)
        self.assertTrue(any('overlap' in p for p in r['problems']))

    def test_a_small_or_missing_or_offscreen_or_cut_control_fails(self):
        boxes = [('Record ISO', (0, 0, 100, 100)), ('Mic on', (300, 300, 420, 420), True), ('Switch', (2350, 900, 2600, 1068)),
                 ('Return off', (700, 300, 900, 500))]
        txt = ' | '.join(mp.controls_layout(self.line(boxes), self.LABELS, 420)['problems'])
        self.assertIn("'Record ISO' is", txt)            # 100 px at 420 dpi is under 48 dp (126 px)
        self.assertIn("'Hold to stop live' not on screen", txt)
        self.assertIn("'Switch' is outside the window", txt)
        self.assertIn("label 'Mic on' is cut off", txt)

    def test_a_line_from_another_process_or_rotation_is_stale(self):
        boxes = [(l, (100 + i * 300, 900, 268 + i * 300, 1068)) for i, l in enumerate(self.LABELS)]
        line = 'pid=111|disp=2400x1080|' + self.line(boxes)
        self.assertEqual([], mp.controls_layout(line, self.LABELS, 420, pid='111', display=(2400, 1080))['problems'])
        txt = ' | '.join(mp.controls_layout(line, self.LABELS, 420, pid='222', display=(1080, 2400))['problems'])
        self.assertIn('stale controls line (pid 111', txt)
        self.assertIn('stale controls line (display 2400x1080 is not 1080x2400)', txt)

    def test_a_label_on_two_controls_fails(self):
        boxes = [(l, (100 + i * 300, 900, 268 + i * 300, 1068)) for i, l in enumerate(self.LABELS)]
        line = self.line(boxes + [('Switch', (1700, 900, 1868, 1068))])
        self.assertIn("label 'Switch' is shown on more than one control", mp.controls_layout(line, self.LABELS, 420)['problems'])

    def test_label_text_under_the_floor_fails(self):
        # Lead: never under the 13 sp default (in dp, as drawn); a short form is reported, not failed.
        boxes = [(l, (100 + i * 300, 900, 268 + i * 300, 1068)) for i, l in enumerate(self.LABELS)]
        line = self.line(boxes).replace("Record ISO=[100,900][268,1068]", "Record ISO=[100,900][268,1068],dp=9.8") \
            .replace("Switch=[1300,900][1468,1068]", "Switch=[1300,900][1468,1068],dp=26.0,short")
        r = mp.controls_layout(line, self.LABELS, 420)
        self.assertEqual(["label 'Record ISO' is 9.8 dp, under 13 dp"], r['problems'])
        self.assertEqual(['Switch'], r['short'])

    def test_no_line_fails(self):
        self.assertIn('no controls line from the screen', mp.controls_layout('', self.LABELS, 420)['problems'])

    def test_the_last_controls_line_is_read_from_logcat(self):
        log = ('01-01 I LiveScreen: state chip=x|buttons=a\n01-01 I LiveScreen: controls win=[0,0][1,1]|a=[0,0][1,1]\n'
               '01-01 I LiveScreen: controls win=[0,0][9,9]|a=[0,0][9,9]\n')
        self.assertEqual('win=[0,0][9,9]|a=[0,0][9,9]', mp.controls_line(log))

    def test_density_override_wins(self):
        self.assertEqual(320, mp.device_density(lambda *a: 'Physical density: 420\nOverride density: 320\n'))
        self.assertEqual(420, mp.device_density(lambda *a: 'Physical density: 420\n'))


class FrameStagesTest(unittest.TestCase):
    """Lead (run 775f24d0): which stage of the frame path takes the time, and which encoder (software or not)."""

    def test_stages_add_up_over_the_leg(self):
        log = '\n'.join([
            '1.0 1 2 I LiveCamera: encoder c2.android.avc.encoder 640x360@30 software=true',
            '1.0 1 2 I LiveIso: encoder c2.android.avc.encoder 1280x720@30 software=true',
            '1.0 1 2 I LiveCamera: rate camera_fps=10.0 taken_fps=10.0 hand_max_ms=300 camera_gap_max_ms=310 stages=iso_copy=10/20.0/40.0;iso_no_input=2',
            '1.0 1 2 I LiveCamera: rate camera_fps=10.0 taken_fps=10.0 hand_max_ms=200 camera_gap_max_ms=210 stages=iso_copy=30/10.0/90.0',
            '1.0 1 2 I LiveCamera: rate camera_fps=10.0 taken_fps=10.0 hand_max_ms=3 camera_gap_max_ms=100',
        ])
        r = mp.frame_stages(log)
        self.assertEqual(3, r['periods'])
        self.assertEqual(300, r['hand_max_ms'])
        self.assertEqual(dict(n=40, avg_ms=12.5, max_ms=90.0), r['stages']['iso_copy'])
        self.assertEqual(dict(n=2), r['stages']['iso_no_input'])
        self.assertEqual(['c2.android.avc.encoder 1280x720@30 software=true', 'c2.android.avc.encoder 640x360@30 software=true'], r['encoders'])


class LateTapTest(unittest.TestCase):
    """Lead: a tap on "interrupted" after 5 min opens the preview and SAYS the broadcast ended."""

    def test_preview_that_says_ended_passes(self):
        r = dict(tap_activity=mp.LIVE_ACTIVITY, tap_says=dict(chip='Not live · nothing sent',
                 banner='Broadcast ended 6 min ago · the app was closed · not live now'))
        self.assertEqual([], mp.late_tap_problems(r))

    def test_a_silent_not_live_or_another_screen_fails(self):
        bad = mp.late_tap_problems(dict(tap_activity=mp.LIVE_ACTIVITY, tap_says=dict(chip='Not live · nothing sent', banner='-')))
        self.assertEqual(1, len(bad)); self.assertIn('does not say the broadcast ended', bad[0])
        self.assertEqual(3, len(mp.late_tap_problems(dict(tap_activity='x/.Home', tap_says={}))))


class LegLogcatTest(unittest.TestCase):
    """Lead (run 9e82f26c): stages-background.json repeated stages-screens.json. Each leg's read clears logcat."""

    def test_each_read_clears_so_the_next_leg_starts_empty(self):
        import tempfile
        buf = ['  1798281542.100  1  2 I LiveCamera: rate camera_fps=10.0 taken_fps=10.0 hand_max_ms=3 camera_gap_max_ms=100 stages=live_copy=10/1.0/2.0\n']
        calls = []

        class Dev:
            def raw(self, *a, timeout=30):
                calls.append(a)
                if a[:3] == ('shell', 'logcat', '-c'):
                    buf.clear()
                    return subprocess.CompletedProcess(a, 0, b'', b'')
                return subprocess.CompletedProcess(a, 0, ''.join(buf).encode(), b'')
        with tempfile.TemporaryDirectory() as d:
            mp.leg_logcat(Dev(), 'screens', Path(d))
            mp.leg_logcat(Dev(), 'background', Path(d))
            a = json.loads((Path(d) / 'stages-screens.json').read_text())
            b = json.loads((Path(d) / 'stages-background.json').read_text())
        self.assertEqual((1, 0), (a['periods'], b['periods']))
        self.assertEqual([1798281542.1, 1798281542.1], a['window'])
        self.assertIn('no camera rate lines', b['why'])


class ClockOffsetTest(unittest.TestCase):
    """Lead (run 9e82f26c): the device clock was ~0.8 s behind the host's; measure it around each event."""

    def view(self, ms, leg, sending):
        return f'INSTRUMENTATION_STATUS: moq_bg_view=unix_ms={ms},leg={leg},sending={str(sending).lower()}'

    def test_offset_is_device_minus_the_host_midpoint_and_the_tightest_sample_wins(self):
        host = iter([100.000, 100.300, 200.000, 200.020, 300.000, 300.100])   # round trips 300, 20, 100 ms
        dev = iter([99.0, 199.210, 299.3])
        r = mp.clock_offset(lambda: next(dev), now=lambda: next(host))
        self.assertEqual(dict(offset_ms=-800, clock_error_ms=10.0), r)

    def test_no_read_means_not_measured(self):
        def boom():
            raise RuntimeError('adb')
        self.assertEqual(dict(offset_ms=None, clock_error_ms=None), mp.clock_offset(boom, now=lambda: 1.0))

    def test_the_9e82f26c_flip_is_timed_on_one_clock(self):
        # Host network-off start 1798282190808; the device showed Reconnecting at its 1798282190291 while 800 ms
        # behind: on one clock the flip came 283 ms after the event, not 517 ms before it.
        out = '\n'.join([self.view(1798282100000, 'Live', True), self.view(1798282190291, 'Reconnecting', False)])
        r = mp.state_changes(out, [dict(event='network-off', started_ms=1798282190808, unix_ms=1798282190900,
                                        offset_ms=-800, clock_error_ms=12)])[0]
        self.assertEqual((True, 283, True), (r['was_sending'], r['ms'], r['ok']))

    def test_a_path_dead_flip_before_silent_ms_is_a_measurement_fault(self):
        # 450 ms (as read in 9e82f26c with the clocks mixed): AckWatch cannot call a link dead that fast.
        out = '\n'.join([self.view(1_000, 'Live', True), self.view(10_450, 'Reconnecting', False)])
        r = mp.state_changes(out, [dict(event='path-dead-2', started_ms=10_000, unix_ms=10_050, offset_ms=0, clock_error_ms=10)])[0]
        self.assertFalse(r['ok'])
        self.assertIn('measurement fault', r['why'])
        ok = mp.state_changes(out.replace('10450', '11300'), [dict(event='path-dead-2', started_ms=10_000, unix_ms=10_050,
                                                                   offset_ms=0, clock_error_ms=10)])[0]
        self.assertEqual((1300, True), (ok['ms'], ok['ok']))

    def test_an_unmeasured_or_loose_clock_fails(self):
        out = self.view(1_000, 'Live', True)
        self.assertEqual('network-off: clock not measured', mp.state_changes(out, [dict(event='network-off', started_ms=5000, unix_ms=5000)])[0]['why'])
        self.assertIn('error 140 ms > 100 ms', mp.clock_problem(dict(event='x', offset_ms=-800, clock_error_ms=140)))

    def test_delivery_and_combined_convert_the_device_clock(self):
        # Device 800 ms behind: a device tick at ...999.5 s belongs to host second 1000, where the receiver counted.
        tick = 'INSTRUMENTATION_STATUS: moq_bg_tick=t={t},unix_ms={ms},video=30,audio=47,leases=-1'
        out = '\n'.join(tick.format(t=i, ms=(1000 + i) * 1000 - 300) for i in range(1, 20))
        recv = '\n'.join(f'RECV-SECOND unix_ms={(1000 + i) * 1000 + 600} session=1 video=30 audio=47' for i in range(1, 20))
        self.assertEqual(1.0, mp.delivery(out, recv, [], 120, offset_ms=-800)['audio_ratio'])
        ev = [dict(event='network-off', unix_ms=60_800, offset_ms=-800, clock_error_ms=5.5, exit=[0]),
              dict(event='network-on', unix_ms=75_800, offset_ms=-800, clock_error_ms=5.5, exit=[0])]
        lines = [f'INSTRUMENTATION_STATUS: moq_combined_tick=unix_ms={s * 1000 + 500},video={0 if 60 <= s < 75 else 30},'
                 f'audio=47,sending={str(not 60 <= s < 75).lower()},return_playing=true,'
                 f'return_frames={0 if 60 <= s < 75 else 48000},iso=true,iso_problem=null'
                  for s in range(150)]
        v = mp.combined_verdict('\n'.join(lines), ev, dict(gaps_over_100ms=0, regressions=0, repeats=0,
                                video_packet_order_violations=0, audio_coverage_ok=True, picture_span_us_floor=150_000_000),
                                {s: (30, 47) for s in range(76, 150)})
        self.assertEqual((15, True), (v['cut_ticks'], v['ok']))
        v = mp.combined_verdict('\n'.join(lines), [dict(event='network-off', unix_ms=60_000)], None, None)
        self.assertIn('network-off: clock not measured', v['failures'])


class NotificationTapTest(unittest.TestCase):
    """Lead (run 9e82f26c): the late tap goes through the notification's own PendingIntent, from the shade."""
    SHADE = ('<?xml version=\'1.0\' ?><hierarchy rotation="0">'
             '<node index="0" text="" class="android.widget.FrameLayout" package="com.android.systemui" bounds="[0,0][1080,2400]">'
              '<node index="1" text="Broadcast interrupted · open Conspect" resource-id="android:id/title" '
             'class="android.widget.TextView" package="com.android.systemui" bounds="[189,640][700,700]"/>'
             '</node></hierarchy>')

    def test_the_title_is_found_and_tapped(self):
        ui, calls = FakeUi(self.SHADE), []

        def sh(*a, t=30):
            calls.append(a)
            r = ui(a)
            return '' if r is None else r
        self.assertEqual('notification', mp.tap_notification(sh, mp.INTERRUPTED_TITLE, sleep=lambda s: None))
        self.assertIn(('input', 'tap', '444', '670'), calls)

    def test_no_notification_is_said_and_fails_the_late_tap(self):
        ui = FakeUi(TREE)
        sh = lambda *a, t=30: ui(a) or ''
        via = mp.tap_notification(sh, mp.INTERRUPTED_TITLE, sleep=lambda s: None)
        self.assertTrue(via.startswith('not in the shade: no node'), via)
        bad = mp.late_tap_problems(dict(tap_via=via, tap_activity=mp.LIVE_ACTIVITY,
                                        tap_says=dict(chip='Not live', banner='Broadcast ended 6 min ago')))
        self.assertEqual(1, len(bad)); self.assertIn('tapped through the shell action instead', bad[0])


class IsoSoundHoleTest(unittest.TestCase):
    """Lead (run 9e82f26c): a 171 ms hole in the ISO sound passed because audio_coverage_ok bounds only the total."""

    def test_the_9e82f26c_combined_hole_fails(self):
        iso = dict(uncovered_audio_us=189459, audio_coverage_ok=True, audio_gap_count=2, max_audio_gap_us_ceil=170667,
                   leading_audio_gap_us_ceil=18792)
        self.assertEqual(1, len(mp.iso_sound_holes(iso)))
        v = mp.combined_verdict('', [], dict(gaps_over_100ms=0, regressions=0, repeats=0, **iso), None)
        self.assertTrue(any('ISO sound hole 171 ms' in f for f in v['failures']), v['failures'])

    def test_a_lead_in_only_or_no_mic_is_not_a_hole(self):
        self.assertEqual([], mp.iso_sound_holes(dict(audio_gap_count=1, max_audio_gap_us_ceil=6917, leading_audio_gap_us_ceil=6917)))
        self.assertEqual([], mp.iso_sound_holes(dict(audio_gap_count=None, max_audio_gap_us_ceil=None)))
        self.assertEqual([], mp.iso_sound_holes(dict(audio_gap_count=2, max_audio_gap_us_ceil=21333, leading_audio_gap_us_ceil=0)))


class PromiseTest(unittest.TestCase):
    """Lead: every startForegroundService start keeps the promise; nothing captured; the screen says what is missing."""
    LIVE_NOTE = f'  NotificationRecord(0x1: pkg={mp.es.APP_ID} user=UserHandle{{0}} id=1070 tag=null importance=2'

    def test_a_broken_promise_is_a_crash(self):
        log = ('E AndroidRuntime: android.app.RemoteServiceException$ForegroundServiceDidNotStartInTimeException: '
               'Context.startForegroundService() did not then call Service.startForeground()\n')
        r = mp.promise_check(None, log, '')
        self.assertEqual(1, len(r['crash']))
        self.assertTrue(mp.promise_check(None, '', self.LIVE_NOTE)['live_notification'])
        self.assertFalse(mp.promise_check(None, '', self.LIVE_NOTE.replace('id=1070', 'id=1072'))['live_notification'])

    def ok(self, **kw):
        base = dict(crash=[], live_notification=False, captured=False)
        return dict(base, **kw)

    def test_a_clean_round_passes_and_each_fault_is_named(self):
        preview = 'Camera preview is off after interruption'
        r = {'bad-start': self.ok(), 'resume-empty': self.ok(),
             'revoked-early-tap': self.ok(activity=mp.LIVE_ACTIVITY, says=dict(chip='Not live', picture=preview, banner='Broadcast ended just now')),
             'revoked-late-tap': self.ok(activity=mp.LIVE_ACTIVITY, says=dict(chip='Not live', picture=preview, banner='Broadcast ended 6 min ago')),
             'missing_acks': []}
        self.assertEqual([], mp.promise_problems(r))
        r['resume-empty'] = self.ok(crash=['ForegroundServiceDidNotStartInTimeException'], live_notification=True)
        r['revoked-early-tap'] = dict(r['revoked-early-tap'], captured=True, says={})
        bad = ' | '.join(mp.promise_problems(r))
        for want in ('resume-empty: crash', 'resume-empty: a live notification', 'revoked-early-tap: camera or mic opened',
                     'revoked-early-tap: the screen does not say', 'revoked-early-tap: the screen does not explain'):
            self.assertIn(want, bad)
        self.assertEqual([], mp.promise_problems({'skipped': 'x'}))


class IsoPcmTest(unittest.TestCase):
    """Lead item 3: the take's mic counters tell the encoder side (queue full) from the mic side (stamp gaps)."""

    def test_the_last_stats_line_wins(self):
        log = ('1.0 I LiveRig : iso stats in:10;dropped:0;video_out:9;audio_out:40;file_drops:0;pcm_in:50;pcm_dropped:0;pcm_gap_max_ms:21\n'
               '2.0 W LiveRig : iso stalled bytes=1 written=1 in:20;dropped:1;video_out:19;audio_out:80;file_drops:0;'
               'pcm_in:100;pcm_dropped:3;pcm_gap_max_ms:171;aac_dropped:7\n')
        r = mp.iso_pcm(log)
        self.assertEqual(dict(pcm_in=100, pcm_dropped=3, pcm_gap_max_ms=171, frames_in=20, frames_dropped=1,
                              audio_out=80, file_drops=0, aac_dropped=7), r)
        self.assertIsNone(mp.iso_pcm('nothing here\n'))
        # An older build without the mic counters: the fields are None, never a guess.
        self.assertIsNone(mp.iso_pcm('I LiveRig : iso stats in:1;dropped:0\n')['pcm_dropped'])
        self.assertIsNone(mp.iso_pcm('I LiveRig : iso stats in:1;dropped:0\n')['aac_dropped'])


class InstrumentResultTest(unittest.TestCase):
    """Run 51940751639: the background leg named the whole class and ended "OK (2 tests)" with nothing wrong. Each
    leg now names its one method, and the result is judged on three separate conditions."""
    M = 'keepsPublishingThroughDeviceEvents'

    @staticmethod
    def block(test, code):
        return (f'INSTRUMENTATION_STATUS: class={mp.BG_CLASS}\nINSTRUMENTATION_STATUS: numtests=1\n'
                f'INSTRUMENTATION_STATUS: test={test}\nINSTRUMENTATION_STATUS_CODE: {code}\n')

    def run_of(self, *ends, ok='OK (1 test)'):
        out = ''.join(self.block(t, 1) + self.block(t, 2) + self.block(t, c) for t, c in ends)
        return out + f'\nTime: 90\n\n{ok}\n\nINSTRUMENTATION_CODE: -1\n'

    def test_exactly_the_one_method_passing(self):
        self.assertEqual([], mp.instrument_result(self.run_of((self.M, 0)), self.M))

    def test_each_condition_has_its_own_message(self):
        # The 714f593c shape: the skipped combined test (-4) counted too.
        two = mp.instrument_result(self.run_of(('sendsPlaysAndRecordsThroughACut', -4), (self.M, 0), ok='OK (2 tests)'), self.M)
        self.assertEqual(["the instrumentation counted 2 tests, not the leg's 1",
                          'other tests ran in this leg: sendsPlaysAndRecordsThroughACut'], two)
        failed = mp.instrument_result(self.run_of((self.M, -2), ok='FAILURES!!!\nTests run: 1,  Failures: 1'), self.M)
        self.assertEqual(['the instrumentation did not end OK (FAILURES!!!)', f'{self.M} finished with status -2, not 0'], failed)
        skipped = mp.instrument_result(self.run_of((self.M, -4)), self.M)
        self.assertEqual([f'{self.M} finished with status -4, not 0'], skipped)
        self.assertEqual([f'{self.M} never finished'], mp.instrument_result('OK (1 test)\n', self.M))

    def test_every_leg_names_one_method(self):
        for mode in ('background', 'combined', 'play', 'publish', 'renew'):
            args = mp.instrument_args(mode, 'f' * 64, ['ticket=a'] if mode == 'play' else [])
            self.assertRegex(args[args.index('class') + 1], r'#\w+$')
        self.assertEqual(mp.BG_CLASS + '#keepsPublishingThroughDeviceEvents', mp.leg_test('background'))

    def test_the_714f593c_log_shape_with_the_real_markers(self):
        # Status code 2 is a progress report inside the test, never an end.
        out = self.block(self.M, 1) + self.block(self.M, 2) * 3 + self.block(self.M, 0) + '\nOK (1 test)\n'
        self.assertEqual([], mp.instrument_result(out, self.M))


class OrphanStagesTest(unittest.TestCase):
    """Run 51940751639: the pattern-source legs reported 0 periods; the encoder side's line now counts."""

    def test_encoder_side_lines_count_without_a_camera(self):
        log = ('1.0 1 2 I LiveStages: stages period_ms=5600 stages=iso_encode=150/30.0/949.0;live_queue=150/0.2/1.0\n'
               '7.0 1 2 I LiveStages: stages period_ms=5500 stages=iso_encode=150/10.0/100.0\n')
        r = mp.frame_stages(log)
        self.assertEqual(2, r['periods'])
        self.assertIsNone(r['hand_max_ms'])  # no camera, no hand time: never a made-up number
        self.assertEqual(dict(n=300, avg_ms=20.0, max_ms=949.0), r['stages']['iso_encode'])


class DeliveryEdgeTest(DeliveryTest):
    """Run 51940751639 (99.59 %): the 73 short audio units were the two ends, not the cuts: units sent before the
    receiver's first media and in the part second after its last line. Judged between them; the ends reported."""

    def test_the_ends_are_reported_not_counted(self):
        out = self.ticks(5, 200)
        # Receiver lines for seconds 6..203 of the sender's 5..204: one second missing at each end.
        recv = ''.join(l for l in self.recv(5, 200).splitlines(True)
                       if 6 <= int(l.split('unix_ms=')[1].split()[0]) // 1000 <= 203)
        d = mp.delivery(out, recv, [], 120)
        self.assertEqual(1.0, d['audio_ratio'])
        self.assertEqual(2, d['edge_seconds'])
        self.assertEqual(2 * 47, d['edge_audio_sent'])
        self.assertTrue(d['audio_ok'])

    def test_a_loss_inside_still_fails_and_a_long_dark_start_fails(self):
        d = mp.delivery(self.ticks(5, 200), self.recv(5, 200, short={50: 47, 51: 47}), [], 120)
        self.assertFalse(d['audio_ok'])
        # The receiver saw nothing for the first 10 s: an outage at the start, not a part second.
        recv = ''.join(l for l in self.recv(5, 200).splitlines(True) if int(l.split('unix_ms=')[1].split()[0]) // 1000 >= 15)
        d = mp.delivery(self.ticks(5, 200), recv, [], 120)
        self.assertEqual(10, d['edge_seconds'])
        self.assertFalse(d['audio_ok'])


class ReceiverSnapshotTest(unittest.TestCase):
    """moq-ingest 9b103427: snapshots are `<source>-<n>.y4m`, announced by RECV-SNAPSHOT lines; the shot uses the
    newest one written after it began (lead: the SENT picture, upright in portrait and landscape)."""
    LOG = ('RECV-SNAPSHOT unix_ms=1000 source=phone session=1 file=/w/snapshots/phone-1.y4m\n'
           'RECV-SNAPSHOT unix_ms=2000 source=other session=1 file=/w/snapshots/other-1.y4m\n'
           'RECV-SNAPSHOT unix_ms=3000 source=phone session=2 file=/w/snapshots/phone-2.y4m\n')

    def test_newest_after_the_shot(self):
        self.assertEqual('/w/snapshots/phone-2.y4m', mp.newest_snapshot(self.LOG, 'phone'))
        self.assertEqual('/w/snapshots/phone-2.y4m', mp.newest_snapshot(self.LOG, 'phone', after_ms=2500))
        self.assertIsNone(mp.newest_snapshot(self.LOG, 'phone', after_ms=3001))
        self.assertIsNone(mp.newest_snapshot('', 'phone'))

    def test_a_shot_keeps_the_raw_snapshot_and_a_png(self):
        import tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as d:
            d = Path(d); snaps = d / 'snapshots'; snaps.mkdir(); out = d / 'screens'; out.mkdir()
            f = snaps / 'phone-7.y4m'
            f.write_bytes(b'YUV4MPEG2 W2 H2 F1:1 Ip A1:1 C420jpeg\nFRAME\n' + bytes(6))

            class R:
                snapshots = snaps
                def text(self): return f'RECV-SNAPSHOT unix_ms={10 ** 13} source=phone session=1 file={f}\n'
            r = mp.receiver_frame(R(), out, 'live-sending', wait=lambda s: None)
            self.assertEqual('screens/live-sending-receiver.y4m', r['receiver_snapshot'])
            self.assertTrue((out / 'live-sending-receiver.y4m').exists())
            self.assertEqual('screens/live-sending-receiver.png', r['receiver_frame'])
            self.assertEqual((2, 2), mp.cc.png_stats((out / 'live-sending-receiver.png').read_bytes())[:2])
            # A torn snapshot is a recorded problem, never an exception that ends the leg.
            f.write_bytes(b'YUV4MPEG2 W2 H2 C420jpeg\nFRAME\n' + bytes(2))
            self.assertIn('unreadable snapshot', mp.receiver_frame(R(), out, 'torn', wait=lambda s: None)['receiver_frame'])

            class Outside(R):
                def text(self): return f'RECV-SNAPSHOT unix_ms={10 ** 13} source=phone session=1 file=/etc/passwd\n'
            self.assertIn('none', mp.receiver_frame(Outside(), out, 'x', wait=lambda s: None)['receiver_frame'])


class BatteryProofTest(unittest.TestCase):
    """Lead (run 51965818828): the battery legs must prove, from the app's own line, the level it saw, the step it
    chose and the warning it showed, and their withdrawal on power."""
    EV = [dict(event='battery-12', unix_ms=1_000_000, offset_ms=100), dict(event='battery-5', unix_ms=1_020_000, offset_ms=100),
          dict(event='battery-1', unix_ms=1_040_000, offset_ms=100), dict(event='battery-reset', unix_ms=1_060_000, offset_ms=100)]

    @staticmethod
    def line(t, pct, plugged, step, warn):
        return f'         {t:.3f}  1 2 I LiveService: device battery={pct} plugged={plugged} thermal=0 step={step} warning={warn}\n'

    def good(self):
        return (self.line(999.0, 100, 'false', 'FULL', '-') + self.line(1001.2, 12, 'false', 'LOWER_RESOLUTION', '12')
                + self.line(1021.1, 5, 'false', 'LOWEST_RESOLUTION', '5') + self.line(1041.3, 1, 'false', 'LOWEST_RESOLUTION', '1')
                + self.line(1061.0, 100, 'true', 'LOWEST_RESOLUTION', '-'))

    def test_the_whole_ladder_seen(self):
        rows, bad = mp.battery_proof(self.good(), self.EV)
        self.assertEqual([], bad)
        self.assertEqual([1.1, 1.0, 1.2, 0.9], [r['after_s'] for r in rows])

    def test_run_ab27082b_shape_fails(self):
        # The HAL property ignored 'dumpsys battery set level': the app saw 100 % and never stepped or warned.
        rows, bad = mp.battery_proof(self.line(999.0, 100, 'false', 'FULL', '-'), self.EV)
        self.assertEqual(4, len(bad))  # three levels never seen, and no plugged-in line after the reset
        self.assertIn('battery-12: the app never saw battery=12 plugged=False', bad[0])

    def test_a_wrong_step_or_warning_or_audio_only_fails(self):
        log = self.good().replace('battery=12 plugged=false thermal=0 step=LOWER_RESOLUTION warning=12',
                                  'battery=12 plugged=false thermal=0 step=LOWER_BITRATE warning=-')
        bad = mp.battery_proof(log, self.EV)[1]
        self.assertIn('battery-12: step LOWER_BITRATE, LOWER_RESOLUTION expected', bad)
        self.assertIn("battery-12: warning '-', '12' expected", bad)
        log = self.good().replace('battery=1 plugged=false thermal=0 step=LOWEST_RESOLUTION', 'battery=1 plugged=false thermal=0 step=AUDIO_ONLY')
        self.assertTrue(any('picture was taken away' in b for b in mp.battery_proof(log, self.EV)[1]))

    def test_run_51983225529_shape_a_step_held_from_heat_proves_nothing(self):
        # Lead: thermal-critical set LOWEST, the 60 s up-hold still held it when battery-12 came; the app's line
        # said LOWEST at 12 %, which "at least half size" accepted. The step before must be FULL, and 12 % exactly half.
        held = self.good().replace('battery=100 plugged=false thermal=0 step=FULL', 'battery=100 plugged=false thermal=0 step=LOWEST_RESOLUTION') \
            .replace('battery=12 plugged=false thermal=0 step=LOWER_RESOLUTION', 'battery=12 plugged=false thermal=0 step=LOWEST_RESOLUTION')
        bad = mp.battery_proof(held, self.EV)[1]
        self.assertIn('battery-12: step before was LOWEST_RESOLUTION, FULL expected: the battery did not cause the change', bad)
        self.assertIn('battery-12: step LOWEST_RESOLUTION, LOWER_RESOLUTION expected', bad)
        rows = mp.battery_proof(self.good(), self.EV)[0]
        self.assertEqual(['FULL', 'LOWER_RESOLUTION', 'LOWEST_RESOLUTION'], [r['step_before'] for r in rows[:3]])

    def test_battery_12_comes_after_heats_up_hold(self):
        ev = {label: at for at, label, _ in mp.bg_events()}
        self.assertGreaterEqual(ev['battery-12'] - ev['thermal-reset'], 60 + 10)

    def test_late_or_unrun_is_a_failure(self):
        late = self.good().replace('1001.200', '1005.900')
        self.assertTrue(any(b.startswith('battery-12: the app never saw') for b in mp.battery_proof(late, self.EV)[1]))
        self.assertIn('battery-reset: not run, the battery logic was not checked', mp.battery_proof(self.good(), self.EV[:3])[1])


class SizeHandoffTest(unittest.TestCase):
    def test_one_frame_interval_is_none_missing_and_more_fails(self):
        log = ('   10.000  1 2 I LiveRig: size step handed over in 420 ms gap_us=33333 forced=false\n'
               '   20.000  1 2 I LiveRig: size step handed over in 2000 ms gap_us=100000 forced=true\n')
        rows, bad = mp.size_handoffs(log)
        self.assertEqual([0, 2], [r['frames_missing'] for r in rows])
        self.assertEqual([False, True], [r['forced'] for r in rows])
        self.assertEqual(['size step at 20.000: 2 frame(s) missing across the hand-off (gap 100000 us, forced)'], bad)
        self.assertEqual(([], []), mp.size_handoffs(''))

    def test_a_kept_encoder_and_a_bitrate_in_place_are_reported_not_judged(self):
        log = ('   5.000  1 2 I LiveRig: step LOWER_BITRATE bitrate 900000 in place\n'
               '   9.000  1 2 W LiveRig: size step to 320x180 failed (no keyframe in 2000 ms); kept 640x360, retry in 10 s\n')
        rows, bad = mp.size_handoffs(log)
        self.assertEqual([], bad)
        self.assertEqual([900000, '640x360'], [rows[0]['bitrate_in_place'], rows[1]['kept']])


class OrientationTest(unittest.TestCase):
    """Lead (run 51973343466): the front preview was upside down while the sent picture was right."""
    W, H = 64, 36  # the sent frame; the picture (36 x 36 wide... a pillarboxed portrait 20 x 36) sits in the middle

    def scene(self, x, y):
        # Asymmetric: a bright roof band at the top, a tree on the left, a dark house on the right.
        if y < 8:
            return 230
        if x < 7:
            return 170
        if x > 12 and y > 20:
            return 40
        return 120

    def y4m(self):
        luma = bytearray(self.W * self.H)
        for y in range(self.H):
            for x in range(22, 42):
                luma[y * self.W + x] = self.scene(x - 22, y)
        return b'YUV4MPEG2 W64 H36 F30:1 C420\nFRAME\n' + bytes(luma) + bytes(self.W * self.H // 2)

    def screen(self, turn, mirror):
        # A 200 x 360 screen with the picture (20 x 36 scaled by 10) drawn turned/mirrored, as the phone shows it.
        import struct, zlib
        pw, ph = 20, 36
        g = [[self.scene(x, y) for x in range(pw)] for y in range(ph)]
        if mirror:
            g = [list(reversed(r)) for r in g]
        for _ in range(turn // 90):
            g = [list(r) for r in zip(*g[::-1])]
        gh, gw = len(g), len(g[0])
        w, h = 400, 400
        rows = b''
        for y in range(h):
            row = bytearray([0])
            for x in range(w):
                gy, gx = y // 10, x // 10
                v = g[gy][gx] if gy < gh and gx < gw else 0
                row += bytes([v, v, v])
            rows += bytes(row)
        def chunk(k, d):
            return struct.pack('>I', len(d)) + k + d + struct.pack('>I', zlib.crc32(k + d))
        png = b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0))
        return png + chunk(b'IDAT', zlib.compress(rows)) + chunk(b'IEND', b''), (0, 0, gw * 10, gh * 10)

    def test_the_expected_orientation_wins_and_an_upside_down_front_fails(self):
        png, box = self.screen(0, False)
        self.assertTrue(mp.orientation_proof(png, self.y4m(), box, front=False)['ok'])
        png, box = self.screen(0, True)
        self.assertTrue(mp.orientation_proof(png, self.y4m(), box, front=True)['ok'])
        # The run's front preview: mirrored and turned 180.
        png, box = self.screen(180, True)
        r = mp.orientation_proof(png, self.y4m(), box, front=True)
        self.assertFalse(r['ok'])
        self.assertEqual('mirror+180', r['best'])
        # A back preview shown mirrored fails too.
        png, box = self.screen(0, True)
        self.assertFalse(mp.orientation_proof(png, self.y4m(), box, front=False)['ok'])

    def test_the_bars_are_cut_and_a_box_off_screen_fails(self):
        _, _, luma = mp.y4m_luma(self.y4m())
        self.assertEqual((22, 0, 42, 36), mp.picture_area(luma, self.W, self.H))
        png, _ = self.screen(0, False)
        self.assertFalse(mp.orientation_proof(png, self.y4m(), (390, 390, 900, 900), front=False)['ok'])
        self.assertEqual(['no screen state line'], mp.says_mismatch({}, {}))


class UnseenPatternTest(unittest.TestCase):
    def test_patterns_that_no_run_has_hit_yet_match_the_apps_own_lines(self):
        # Lines as the app writes them (format strings in LiveService.kt, ShellActivity.kt, LiveLab.kt and
        # LiveServiceBackgroundTest.kt), with logcat's padded short tags.
        self.assertTrue(mp.ALERT_CORRECTED.search('  1.0  1 2 I LiveAlert: corrected to=STOPPED_BY_YOU sent=true'))
        self.assertFalse(mp.ALERT_CORRECTED.search('  1.0  1 2 I LiveAlert: posted by=watchdog'))
        self.assertEqual('late tap', mp.NOT_STARTED.search('  1.0  1 2 I LiveService: not started: late tap')[1])
        self.assertEqual('camera permission off',
                         mp.NOT_STARTED.search('  1.0  1 2 I LiveService: resume not started: camera permission off')[1])
        self.assertEqual('no_backup/iso-clips/ab12/incomplete.mp4', mp.NEEDS_REPAIR.search(
            '  1.0  1 2 I LiveLab : op=recover needs_repair bytes=1234 path=no_backup/iso-clips/ab12/incomplete.mp4')[1])
        self.assertEqual('no_backup/iso-clips/ab12/incomplete.mp4', mp.COMBINED_RAW.search(
            'INSTRUMENTATION_STATUS: moq_combined_iso_raw=path=no_backup/iso-clips/ab12/incomplete.mp4,bytes=99')[1])


class PaddedTagTest(unittest.TestCase):
    def test_lines_with_logcat_s_padded_short_tags_are_read(self):
        # Lead (run 51983225529): the step report was blind because logcat writes 'LiveRig : ' (tag padded to the
        # column) and the patterns wanted 'LiveRig: '. Every app line here is real logcat from that run.
        log = ('         1798308456.513 12539 12587 I LiveCamera: encoder c2.android.avc.encoder 320x180@30 software=true\n'
               '         1798308456.691 12539 12592 I LiveRig : size step handed over in 71 ms gap_us=33333 forced=false\n'
               '         1798308638.892 12539 12587 W LiveRig : size step to 640x360 failed (no keyframe in 2000 ms); kept 320x180, retry in 10 s\n'
               '         1798308640.000 12539 12587 I LiveRig : step LOWER_BITRATE bitrate 1500000 in place\n')
        rows, bad = mp.size_handoffs(log)
        self.assertEqual([], bad)
        self.assertEqual([1798308456.691, 1798308638.892, 1798308640.0], [r['at'] for r in rows])
        self.assertEqual(33333, rows[0]['gap_us'])
        enc = '         1798308268.484 12539 12587 I LiveCamera: encoder c2.android.avc.encoder 640x360@30 software=true\n'
        steps = mp.step_report(enc + log, {})
        self.assertEqual([33333], [r['gap_us'] for r in steps])
        self.assertEqual(['handoff'], [r['how'] for r in steps])
        # An encoder no line explains fails; a kept-old step and break then make are explained.
        more = ('         1798308636.884 12539 12587 I LiveCamera: encoder c2.android.avc.encoder 640x360@30 software=true\n'
                '         1798308638.892 12539 12587 W LiveRig : size step to 640x360 failed (no keyframe in 2000 ms); kept 320x180, retry in 10 s\n'
                '         1798308700.000 12539 12587 I LiveRig : size step to 640x360 break then make (one encoder instance)\n'
                '         1798308700.100 12539 12587 I LiveCamera: encoder c2.android.avc.encoder 640x360@30 software=true\n'
                '         1798308900.000 12539 12587 I LiveCamera: encoder c2.android.avc.encoder 320x180@30 software=true\n')
        steps = mp.step_report(enc + log + more, {})
        self.assertEqual(['handoff', 'kept_old', 'break_then_make', None], [r['how'] for r in steps])
        self.assertEqual(1, len(mp.step_problems(steps)))


class SwitchTapsTest(unittest.TestCase):
    def test_no_logcat_call_names_a_tag_twice(self):
        # Lead (run 51983225529): '-s LiveRig:I LiveRig:W' keeps only the last spec (W), so the I-level
        # "camera switched" line of the five taps was filtered out and the taps read as "0 switches".
        import re as _re
        src = (Path(__file__).parent / 'ci_moq_probe.py').read_text()
        for call in _re.findall(r"'logcat',[^)]*", src):
            tags = _re.findall(r"'([A-Za-z0-9_.]+):[VDIWEF*]'", call)
            self.assertEqual(len(tags), len(set(tags)), call)

    def test_five_fast_taps_must_give_one_switch(self):
        one = 'I LiveRig: camera switched front=false rotation=90 in 380 ms\n'
        self.assertTrue(mp.taps_proof(one, 5)['ok'])
        self.assertFalse(mp.taps_proof(one * 3, 5)['ok'])
        self.assertFalse(mp.taps_proof('', 5)['ok'])
        self.assertTrue(mp.taps_proof('W LiveRig: camera switch failed after 2000 ms; back to front=false\n', 5)['ok'])
        self.assertEqual(['fast taps on Switch: never tried'], mp.switch_failed({'live-switch': dict(ok=True)}))
        self.assertEqual([], mp.switch_failed({'live-switch': dict(ok=True), 'live-switch-taps': dict(ok=True)}))

    def test_a_fallback_or_a_slow_switch_on_the_emulator_is_not_a_proof(self):
        p = mp.switch_proof(None, None, {}, 0, 'W LiveRig: camera switch failed after 2000 ms; back to front=false\n')
        self.assertIn('the other camera could not start (fell back after 2000 ms)', p['problems'])
        p = mp.switch_proof(None, None, {}, 0, 'I LiveRig: camera switched front=true rotation=270 in 1400 ms\n')
        self.assertIn('switch took 1400 ms (emulator limit 1000 ms)', p['problems'])


class SaverAndStepsTest(unittest.TestCase):
    def test_saver_is_really_on_unplugged_and_off_after(self):
        ev = {label: cmds for _, label, cmds in mp.bg_events()}
        self.assertIn(['cmd', 'power', 'set-mode', '1'], ev['saver-on'])
        self.assertEqual(['dumpsys', 'battery', 'unplug'], ev['saver-on'][0])
        self.assertIn(['cmd', 'power', 'set-mode', '0'], ev['saver-off'])
        self.assertEqual(('saver-on',), mp.SAVER_EVENTS)

    def test_every_step_reports_its_gap_and_receiver_frames_missing(self):
        log = ('   100.000  1 2 I LiveCamera: encoder c2 640x360@30 software=true\n'
               '   200.400  1 2 I LiveCamera: encoder c2 320x180@30 software=true\n'
               '   200.900  1 2 I LiveRig: size step handed over in 500 ms gap_us=33333 forced=false\n'
               '   300.100  1 2 I LiveCamera: encoder c2 640x360@30 software=true\n')
        secs = {k: (30, 47) for k in range(90, 320)}
        secs[300] = (10, 47)
        rows = mp.step_report(log, secs)
        self.assertEqual([('320x180', 33333, 0), ('640x360', None, 20)],
                         [(r['size'], r['gap_us'], r['receiver_frames_missing']) for r in rows])


class SwitchProofTest(unittest.TestCase):
    """Lead (#1070): Switch through the real button, live: the picture changed, back within 1 s, sound never stops,
    the sent size kept, and the app says which side and turn."""

    @staticmethod
    def y4m(w, h, luma):
        return f'YUV4MPEG2 W{w} H{h} F30:1 C420jpeg\n'.encode() + b'FRAME\n' + bytes([luma]) * (w * h) + bytes(w * h // 2)

    LOG = 'I LiveRig: camera switched front=true rotation=270 in 412 ms\n'
    FLOW = {s: (30, 47) for s in range(100, 112)}

    def test_a_good_switch(self):
        r = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 160), self.FLOW, 100, self.LOG)
        self.assertTrue(r['ok'], r)
        self.assertEqual((True, 270, 412), (r['front'], r['sent_rotation'], r['switch_ms']))
        self.assertEqual(0, r['longest_video_gap_s'])

    def test_dominant_lead_cannot_hide_an_internal_hole(self):
        report = dict(audio_gap_count=2, max_audio_gap_us_ceil=100000, leading_audio_gap_us_ceil=100000)
        self.assertTrue(mp.iso_sound_holes(report))
        for gap in (25000, 25001, 80000, 100000):
            self.assertEqual(bool(mp.iso_sound_holes(dict(report, max_post_lead_audio_gap_us_ceil=gap))), gap > 25000)

    def test_a_one_second_gap_is_allowed_two_are_not(self):
        flow = dict(self.FLOW); flow[101] = (0, 47)
        self.assertTrue(mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 160), flow, 100, self.LOG)['ok'])
        flow[102] = (0, 47)
        r = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 160), flow, 100, self.LOG)
        self.assertFalse(r['ok']); self.assertIn('no picture for 2 s', ' '.join(r['problems']))

    def test_sound_must_never_stop(self):
        flow = dict(self.FLOW); flow[103] = (30, 0)
        r = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 160), flow, 100, self.LOG)
        self.assertFalse(r['ok']); self.assertIn('sound stopped at +[3]', ' '.join(r['problems']))

    def test_same_picture_other_size_or_no_log_fail(self):
        same = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 42), self.FLOW, 100, self.LOG)
        self.assertIn('did not change', ' '.join(same['problems']))
        size = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(4, 4, 160), self.FLOW, 100, self.LOG)
        self.assertIn('sent size changed', ' '.join(size['problems']))
        quiet = mp.switch_proof(self.y4m(8, 4, 40), self.y4m(8, 4, 160), self.FLOW, 100, '')
        self.assertIn('no camera switch', ' '.join(quiet['problems']))
        none = mp.switch_proof(None, self.y4m(8, 4, 160), self.FLOW, 100, self.LOG)
        self.assertFalse(none['ok']); self.assertIn('no receiver pictures', ' '.join(none['problems']))

    def test_the_probe_emulator_has_a_front_camera(self):
        import inspect
        src = inspect.getsource(mp)
        self.assertIn("'-camera-back', 'emulated', '-camera-front', 'emulated'", src)


class Y4mToPngTest(unittest.TestCase):
    """Lead, run 51949167076: the snapshot PNG is made in Python (no ffmpeg at the script tests)."""

    def test_colours_and_size(self):
        import zlib
        # 4x2, 4:2:0: left half white (Y 235, neutral chroma), right half black (Y 16).
        y = bytes([235, 235, 16, 16] * 2)
        png = mp.y4m_to_png(b'YUV4MPEG2 W4 H2 F30:1 Ip A1:1 C420jpeg\nFRAME\n' + y + bytes([128, 128]) + bytes([128, 128]))
        self.assertEqual((4, 2), mp.cc.png_stats(png)[:2])
        idat = png[png.index(b'IDAT') + 4:]
        raw = zlib.decompressobj().decompress(idat)
        self.assertEqual(bytes([0, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0]), raw[:13])

    def test_refuses_what_it_cannot_read(self):
        for bad in (b'nope', b'YUV4MPEG2 W4 H2 C444\nFRAME\n' + bytes(24), b'YUV4MPEG2 W3 H2\nFRAME\n' + bytes(9),
                    b'YUV4MPEG2 W4 H2\nFRAME\n' + bytes(5)):
            with self.assertRaises(ValueError):
                mp.y4m_to_png(bad)


class FullRateTest(unittest.TestCase):
    """Owner rule (#1156): heat and battery steps never lower the frame rate; judged at the receiver."""
    base = 1_800_000_000

    def test_rate_counts_only_elapsed_time_across_a_skipped_label(self):
        stamps = [s * 1000 + 990 for s in range(101, 110)] + [111_010] + [s * 1000 + 10 for s in range(112, 120)]
        events = [dict(event='lock', unix_ms=101_000)]
        def check(video, late):
            recv = mp.receiver_seconds('\n'.join(f'RECV-SECOND unix_ms={late if stamp == 111_010 else stamp} '
                                                 f'source=cam session=1 video={video if stamp == 111_010 else 30} audio=47'
                                                 for stamp in stamps))
            return mp.require_full_rate(recv, events, bounds=(101, 120))[1]
        self.assertEqual([], check(31, 111_010))
        self.assertTrue(check(1, 111_010))
        self.assertTrue(check(31, 111_600))
        # A quiet second is direct evidence, even with enough surplus frames to erase a total-count deficit.
        for row in ('RECV-SECOND unix_ms=110500 session=1 video=0 audio=0', ''):
            text = '\n'.join(f'RECV-SECOND unix_ms={s * 1000} session=1 video={60 if s == 111 else 30} audio=47'
                             for s in range(101, 120) if s != 110)
            self.assertTrue(mp.require_full_rate(mp.receiver_seconds(text + '\n' + row), events, bounds=(101, 120))[1])
        recv = mp.receiver_seconds('\n'.join(f'RECV-SECOND unix_ms={stamp} session=1 video=30 audio=47' for stamp in stamps))
        row = mp.event_gaps(recv, events, window_s=19)[0]
        self.assertEqual((0, 0, 0), (row['longest_gap_s'], row['video_low_s'], row['audio_low_s']))

    def test_recovery_settle_can_cross_the_next_event(self):
        events = [dict(event='path-restored-5', unix_ms=100_000), dict(event='home', unix_ms=130_000)]
        for back in (127, 128, 129, 130):
            recv = {s: (1 if s < back + 3 else 30, 47) for s in range(back, 150)}
            rows, bad = mp.require_full_rate(recv, events, bounds=(100, 150))
            self.assertEqual([], bad)
            self.assertEqual([], mp.require_receiver(mp.event_gaps(recv, events, window_s=20)))
            self.assertIn('home', [r['event'] for r in rows])
            recv[140] = (1, 47)
            self.assertTrue(mp.require_full_rate(recv, events, bounds=(100, 150))[1])
        late = {s: (30, 47) for s in range(131, 150)}
        self.assertTrue(mp.require_full_rate(late, events, bounds=(100, 150))[1])
        self.assertTrue(mp.require_receiver(mp.event_gaps(late, events, window_s=20)))
        self.assertTrue(mp.require_full_rate({130: (30, 47)}, events, bounds=(100, 150))[1])

    def test_entire_background_timeline_not_only_the_governor_steps(self):
        events = [dict(event=name, unix_ms=(self.base + t) * 1000 + 400, started_ms=(self.base + t) * 1000)
                  for t, name, _ in mp.bg_events(120)]
        end = events[-1]['unix_ms'] // 1000 + 58  # use actual ticks, not a fictitious extra two seconds
        recv = {s: (30, 47) for s in range(self.base + 5, end)}
        for e in events:
            s = e['unix_ms'] // 1000
            if e['event'].startswith('path-dead-') or e['event'] == 'network-off':
                duration = 120 if e['event'] == 'network-off' else int(e['event'].split('-')[-1])
                for k in range(s, s + duration + 5):
                    recv.pop(k)
        out = '\n'.join(f'INSTRUMENTATION_STATUS: moq_bg_tick=t={s - self.base},unix_ms={s * 1000 + 1250},video=30,audio=47,leases=1'
                        for s in range(self.base + 2, end + 1))
        bounds = mp.background_bounds(out, 1100)
        self.assertEqual(bounds, (self.base + 5, end))
        def check(data):
            return mp.require_full_rate(data, events, bounds=bounds)[1]
        self.assertEqual([], check(recv))
        names = mp.BG_FULL_RATE_EVENTS + mp.SAVER_EVENTS
        named_seconds = {s for event, following in zip(events, events[1:]) if event['event'] in names
                         for s in range(event['unix_ms'] // 1000, following['unix_ms'] // 1000)}
        trickle = {s: (v if s in named_seconds else 1, a) for s, (v, a) in recv.items()}
        self.assertEqual([], mp.require_full_rate(trickle, events, names=names)[1])
        self.assertTrue(check(trickle))
        for name in ('startup', 'lock', 'doze', 'thermal-reset', 'call', 'path-restored-5', 'network-on'):
            at = next((e['unix_ms'] // 1000 for e in events if e['event'] == name), self.base + 5)
            slow = dict(recv)
            for s in range(at + 6, at + 12):
                slow[s] = (1, 47)
            self.assertTrue(any(name in problem for problem in check(slow)), name)

    def events(self):
        return [dict(event='thermal-critical', unix_ms=(self.base + 0) * 1000), dict(event='thermal-reset', unix_ms=(self.base + 30) * 1000),
                dict(event='battery-12', unix_ms=(self.base + 60) * 1000), dict(event='battery-reset', unix_ms=(self.base + 80) * 1000)]

    def test_run_714f593c_shape_fails(self):
        # Run 714f593c: 15 fps through thermal-critical and battery-12, and the leg passed.
        secs = {self.base + t: (15 if t >= 2 else 30, 47) for t in range(0, 90)}
        rows, bad = mp.require_full_rate(secs, self.events())
        self.assertEqual([15, 15], [r['median_fps'] for r in rows])
        # Each event now fails twice: the old rate limit, and the frames missing beside it.
        self.assertEqual(4, len(bad))
        self.assertIn('thermal-critical: video at 15 fps', bad[0])
        self.assertIn('thermal-critical: 405 frames missing', bad[1])
        self.assertIn('battery-12: video at 15 fps', bad[2])
        self.assertIn('battery-12: 255 frames missing', bad[3])

    def test_full_rate_with_a_dip_at_the_rebuild_passes(self):
        # A dip inside the settle (the rebuild) passes; after the settle, 10 frames lost fail as frames missing,
        # though the old arrival limits alone would pass them (lead, run 51965818828).
        secs = {self.base + t: (30, 47) for t in range(0, 90)}
        secs.update({self.base: (4, 47), self.base + 1: (12, 47), self.base + 60: (0, 47), self.base + 64: (20, 47)})
        rows, bad = mp.require_full_rate(secs, self.events())
        self.assertEqual(['battery-12: 10 frames missing of 510 over 17 s'], bad)
        self.assertEqual([30, 30], [r['median_fps'] for r in rows])
        self.assertEqual(1, rows[1]['low_s'])
        secs[self.base + 64] = (30, 47)
        self.assertEqual([], mp.require_full_rate(secs, self.events())[1])

    def test_the_nearly_empty_levels_need_picture_and_sound(self):
        ev = [dict(event='battery-5', unix_ms=self.base * 1000), dict(event='battery-1', unix_ms=(self.base + 20) * 1000),
              dict(event='battery-reset', unix_ms=(self.base + 40) * 1000)]
        secs = {self.base + t: (30, 47 if t < 20 else 0) for t in range(0, 45)}
        rows, bad = mp.require_full_rate(secs, ev, names=('battery-5', 'battery-1'))
        self.assertEqual([47, 0], [r['audio_median'] for r in rows])
        self.assertEqual(1, len(bad))
        self.assertIn('battery-1: sound at 0 frames/s', bad[0])
        self.assertEqual(('thermal-critical', 'battery-12', 'battery-5', 'battery-1'), mp.BG_FULL_RATE_EVENTS)

    def test_run_51965818828_battery_12_names_frames_missing_and_the_cause(self):
        # The real seconds after battery-12's settle and the app's own lines from that window.
        b = 1798300000
        vid = [30, 18, 33, 19, 35, 22, 32, 29, 29, 30, 25, 34, 18, 36, 19, 37, 30]
        secs = {b + 313 + k: (v, 47) for k, v in enumerate(vid)}
        ev = [dict(event='battery-12', unix_ms=(b + 310) * 1000 + 850), dict(event='battery-5', unix_ms=(b + 330) * 1000 + 850)]
        log = ('         1798300310.872  1035  1188 E AndroidRuntime: Process: com.android.systemui, PID: 1035\n'
               '         1798300313.622 11243 16905 I LiveStages: stages period_ms=5551 stages=live_copy=165/0.1/6.4;live_no_input=1;live_queue=165/5.4/157.6\n'
               '         1798300319.176 11243 16905 I LiveStages: stages period_ms=5554 stages=live_copy=139/1.2/65.9;live_no_input=20;live_queue=139/13.4/131.3\n'
               '         1798300324.704 11243 16905 I LiveStages: stages period_ms=5527 stages=live_copy=169/0.4/21.8;live_no_input=5\n'
               '         1798300330.200 11243 16905 I LiveStages: stages period_ms=5500 stages=live_copy=165/0.1/0.3\n')
        rows, bad = mp.require_full_rate(secs, ev, names=('battery-12',), app_log=log)
        self.assertEqual(34, rows[0]['frames_missing'])
        self.assertEqual(5, rows[0]['low_s'])
        # No low second is made up by a neighbour (18 + 33 < 59): these frames were lost, not late.
        self.assertEqual(0, rows[0]['uneven_s'])
        self.assertEqual(['the encoder had no free input 26x (frames refused)',
                          'com.android.systemui crashed or died at -2.1 s (not ours)'], rows[0]['causes'])
        self.assertEqual(2, len(bad))
        self.assertIn('battery-12: 34 frames missing of 510 over 17 s (cause: the encoder had no free input 26x', bad[1])

    def test_late_frames_are_uneven_not_missing(self):
        secs = {self.base + t: (30, 47) for t in range(0, 90)}
        secs.update({self.base + 65: (12, 47), self.base + 66: (48, 47)})
        rows, bad = mp.require_full_rate(secs, self.events())
        self.assertEqual((0, 1, 1), (rows[1]['frames_missing'], rows[1]['uneven_s'], rows[1]['low_s']))
        self.assertEqual([], bad)

    def test_even_arrival_with_frames_missing_still_fails_and_a_cause_never_passes(self):
        secs = {self.base + t: (30, 47) for t in range(0, 90)}
        for t in range(63, 70):
            secs[self.base + t] = (28, 47)  # never under 80 %, never uneven: 14 frames lost all the same
        rows, bad = mp.require_full_rate(secs, self.events(), app_log='')
        self.assertEqual([0, 14], [r['frames_missing'] for r in rows])
        self.assertEqual(['battery-12: 14 frames missing of 510 over 17 s'], bad)

    def test_unrun_or_unseen_events_are_failures(self):
        rows, bad = mp.require_full_rate({}, self.events()[:2])
        self.assertEqual(['thermal-critical: no receiver seconds, the frame rate was not checked',
                          'battery-12: not run, the frame rate was not checked'], bad)


class FailedLegDiagnosticsTest(unittest.TestCase):
    def test_only_typed_records_survive_a_synthetic_instrumentation_failure(self):
        pressure = ('input_pressure n=3 queued=false age_us=923 '
                    'post_fanout_ingress_delta_us=33231 pts_delta_us=33333 admission_us=100')
        verdict = 'reject reason=sample index=0 video=true check=sync_flag'
        device = Mock()
        logs = Mock()
        device.shell.return_value = '\n'.join([
            f'  123.456  314  315 I LiveStages: {pressure}',
            f'  123.457  314  315 W IsoClipProbe: {verdict}',
            f'  123.458  314  315 I LiveStages: {pressure} ticket=FAKE_SECRET',
            '  123.459  314  315 W IsoClipProbe: reject reason=path FAKE_SECRET',
            f'  123.460  314  315 I OtherTag: {pressure}',
        ])
        try:
            try:
                raise RuntimeError('synthetic device failure')
            finally:
                mp.save_failed_leg_diagnostics(device, logs)
        except RuntimeError:
            pass
        device.shell.assert_called_once_with('logcat', '-d', '-t', '4000', '-v', 'epoch',
                                             'LiveStages:I', 'IsoClipProbe:W', '*:S')
        logs.__truediv__.assert_called_once_with('failed-leg-diagnostics.log')
        logs.__truediv__.return_value.write_text.assert_called_once_with(
            f'123.456 {pressure}\n123.457 {verdict}\n')

    def test_no_matching_records_means_no_new_artifact(self):
        device = Mock()
        device.shell.return_value = 'FAKE_SECRET'
        logs = Mock()
        mp.save_failed_leg_diagnostics(device, logs)
        logs.__truediv__.return_value.write_text.assert_not_called()

    def test_failed_leg_snapshot_survives_clear_and_excludes_raw_info(self):
        pressure = ('input_pressure n=3 queued=false age_us=923 '
                    'post_fanout_ingress_delta_us=33231 pts_delta_us=33333 admission_us=100')
        class Device:
            buffer = f'123.456 314 315 I LiveStages: {pressure}\n123.457 314 315 I LiveStages: ticket=FAKE_SECRET'

            def raw(self, *args, **kwargs):
                if '-c' in args:
                    self.buffer = ''
                return subprocess.CompletedProcess(args, 0, self.buffer.encode())

            def shell(self, *args):
                return self.buffer

        with tempfile.TemporaryDirectory() as folder:
            logs = Path(folder)
            device = Device()
            with self.assertRaisesRegex(RuntimeError, 'synthetic verdict failure'):
                try:
                    mp.leg_logcat(device, 'background', logs)
                    raise RuntimeError('synthetic verdict failure')
                finally:
                    mp.save_failed_leg_diagnostics(device, logs)
            self.assertFalse(device.buffer)
            self.assertFalse((logs / 'failed-leg-diagnostics.log').exists())
            self.assertEqual((logs / 'diagnostics-background.log').read_text(), f'123.456 {pressure}\n')

import contextlib
import io
import json
import tempfile
import unittest
from pathlib import Path

import ci_moq_probe as mp
from replay_moq_artifacts import events_from_log, replay


class ReplayTest(unittest.TestCase):
    def test_path_change_preserves_both_exit_codes_and_clock_measurement(self):
        event, = events_from_log('2026-12-01T12:00:00Z background event t=60s path-dead-wifi '
                                 'exit=[0, 1] offset_ms=-800 clock_error_ms=5.5')
        self.assertEqual([0, 1], event['exit'])
        self.assertEqual(-800, event['offset_ms'])
        self.assertEqual(5.5, event['clock_error_ms'])

    def test_replay_keeps_stored_command_timings(self):
        at = 1_796_126_400_000  # 2026-12-01T12:00:00Z; the event line is printed after the commands returned
        stored = dict(event='network-off', started_ms=at, applied_ms=at + 100, exit=[0])
        line = '2026-12-01T12:00:00.500000Z background event t=60s network-off exit=[0] offset_ms=0 clock_error_ms=10\n'
        results = 'job\tstep\t2026-12-01T12:10:00Z results: ' + json.dumps(dict(background=dict(events=[stored]))) + '\n'
        out = ''.join(f'INSTRUMENTATION_STATUS: moq_bg_view=unix_ms={at + ms},leg=a,sending={sending}\n'
                      for ms, sending in ((-1000, 'true'), (1200, 'false')))
        out += 'INSTRUMENTATION_STATUS: moq_bg_tick=t=1,video=30,audio=47,leases=1\n'
        timed_line = line.rstrip('\n') + f' started_ms={at} applied_ms={at + 100}\n'
        for source, log_text, record in (('failed run event line', timed_line, None),
                                         ('provenance', line, dict(background_network_commands=[stored])),
                                         ('results line', line + results, None)):
            with self.subTest(source), tempfile.TemporaryDirectory() as tmp:
                art = Path(tmp)
                (art / 'background-instrumentation.log').write_text(out)
                (art / 'run.txt').write_text(log_text)
                if record is not None:
                    (art / 'evidence').mkdir()
                    (art / 'evidence' / 'provenance.json').write_text(json.dumps(record))
                row, = replay(art, art / 'run.txt')['state_change']
                self.assertEqual((1200, 1100), (row['ms'], row.get('ms_after_applied')))

    def test_replays_each_leg_and_rejects_another_methods_pass(self):
        def log(leg, method):
            return (f'INSTRUMENTATION_STATUS: moq_{leg}=frames=100\n'
                    f'INSTRUMENTATION_STATUS: test={method}\n'
                    'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\n')

        with tempfile.TemporaryDirectory() as tmp:
            art = Path(tmp)
            legs = ('play', 'publish', 'renew')
            for leg in legs:
                (art / f'{leg}-instrumentation.log').write_text(log(leg, mp.TEST_METHODS[leg]))
            self.assertEqual({leg: {'frames': '100'} for leg in legs}, replay(art, None))

            (art / 'renew-instrumentation.log').write_text(log('renew', mp.TEST_METHODS['play']))
            with contextlib.redirect_stderr(io.StringIO()):
                result = replay(art, None)
            self.assertIn('instrumentation moq_renew failed', result['renew'])
            self.assertEqual({'frames': '100'}, result['play'])

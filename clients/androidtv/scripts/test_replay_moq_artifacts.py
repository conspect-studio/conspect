import contextlib
import io
import tempfile
import unittest
from pathlib import Path

import ci_moq_probe as mp
from replay_moq_artifacts import replay


class ReplayTest(unittest.TestCase):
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

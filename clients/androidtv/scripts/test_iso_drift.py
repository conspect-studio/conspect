import copy
import subprocess
import sys
import unittest
from pathlib import Path

from iso_drift import measure


class DriftTest(unittest.TestCase):
    def setUp(self):
        self.run_data = {
            'calibrated': True, 'continuous': True,
            'elapsed_us': 1800000000, 'elapsed_error_us': 0,
            'start': {'a_us': -1000, 'b_us': 2000, 'a_error_us': 10, 'b_error_us': 20},
            'end': {'a_us': 3000, 'b_us': -3000, 'a_error_us': 20, 'b_error_us': 40},
        }

    def test_signed_b_minus_a_and_worst_case_uncertainties(self):
        report = measure(self.run_data)
        self.assertEqual(report['start'], {'offset_us': 3000, 'uncertainty_us': 30})
        self.assertEqual(report['end'], {'offset_us': -6000, 'uncertainty_us': 60})
        self.assertEqual(report['change_us'], -9000)
        self.assertEqual(report['drift_ppm'], '-5.000000')
        self.assertEqual(report['bounds_ppm'], ['-5.050000', '-4.950000'])
        self.assertTrue(report['within_endpoint_targets'])
        self.assertTrue(report['covers_30_minutes'])

    def test_reference_interval_error_and_outward_rounding(self):
        self.run_data.update(elapsed_error_us=1000)
        result = measure(self.run_data)
        self.assertEqual(result['bounds_ppm'], ['-5.050003', '-4.949997'])
        self.assertFalse(result['covers_30_minutes'])
        for key in ('start', 'end'):
            obs = self.run_data[key]
            obs['a_us'], obs['b_us'] = obs['b_us'], obs['a_us']
        self.assertEqual(measure(self.run_data)['bounds_ppm'], ['4.949997', '5.050003'])

    def test_zero_crossing_bounds_use_short_interval_on_both_sides(self):
        self.run_data.update(elapsed_us=3000001, elapsed_error_us=1)
        self.run_data['end'] = copy.copy(self.run_data['start'])
        self.assertEqual(measure(self.run_data)['bounds_ppm'], ['-20.000000', '20.000000'])

    def test_offset_and_uncertainty_are_separate_inclusive_limits(self):
        marker = self.run_data['end']
        marker.update(a_us=20000, b_us=0, a_error_us=19999, b_error_us=1)
        self.assertTrue(measure(self.run_data)['within_endpoint_targets'])
        marker['b_error_us'] += 1
        self.assertFalse(measure(self.run_data)['within_endpoint_targets'])
        marker.update(a_us=20001, b_error_us=0)
        self.assertFalse(measure(self.run_data)['within_endpoint_targets'])

    def test_missing_calibration_discontinuity_and_invalid_values_refuse_a_fit(self):
        for key, value in [('calibrated', False), ('continuous', False), ('continuous', 1),
                           ('elapsed_us', 0), ('elapsed_us', 1.5), ('elapsed_error_us', -1),
                           ('elapsed_error_us', 1800000000), ('extra', 'private')]:
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                measure(dict(self.run_data, **{key: value}))
        for value in (True, -1, 0.1, '5', None):
            with self.assertRaises(ValueError):
                measure(dict(self.run_data, start=dict(self.run_data['start'], b_error_us=value)))

    def test_cli_refuses_duplicate_fields_or_private_data_without_echo(self):
        import json
        valid = json.dumps(self.run_data)
        for data in ('{"continuous":false,' + valid[1:], 'private-path', ' ' * 4096 + valid):
            proc = subprocess.run([sys.executable, '-B', str(Path(__file__).with_name('iso_drift.py'))],
                                  input=data, text=True, capture_output=True)
            self.assertEqual(proc.returncode, 2)
            self.assertEqual(proc.stdout, '')
            self.assertNotIn('private-path', proc.stderr)
            self.assertNotIn('Traceback', proc.stderr)

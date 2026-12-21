import unittest

from inspect_iso_lab_key import level


class LabResultTests(unittest.TestCase):
    identity = ('INSTRUMENTATION_STATUS: class=studio.conspect.cast.tv.link.LabKeyProof\n'
                'INSTRUMENTATION_STATUS: test=hardwareLevelOnIsolatedDevice\n'
                'INSTRUMENTATION_STATUS: numtests=1\n')
    event = 'INSTRUMENTATION_STATUS: lab_key=b721d8a9,tee,opaque,verified,changed-rejected,deleted,stale-rejected\n'
    output = (identity + 'INSTRUMENTATION_STATUS_CODE: 1\n' + event + 'INSTRUMENTATION_STATUS_CODE: 2\n' +
              identity + 'INSTRUMENTATION_STATUS_CODE: 0\nINSTRUMENTATION_RESULT: stream=\n'
              'Time: 0.72\n\nOK (1 test)\n\nINSTRUMENTATION_CODE: -1\n')

    def test_only_hardware_categories_from_single_clean_run(self):
        self.assertEqual(level(self.output), 'tee')
        self.assertEqual(level(self.output.replace('tee', 'strongbox').replace('\n', '\r\n')), 'strongbox')

    def test_androidx_stream_continuation_belongs_to_start_only(self):
        stream = 'INSTRUMENTATION_STATUS: stream=\nstudio.conspect.cast.tv.link.LabKeyProof:\n'
        end = 'INSTRUMENTATION_STATUS: stream=.\n'
        text = stream + self.output.replace('INSTRUMENTATION_STATUS_CODE: 0', end + 'INSTRUMENTATION_STATUS_CODE: 0')
        self.assertEqual(level(text), 'tee')
        for bad in (text.replace('Proof:', 'Other:'), text.replace(end, stream), text.replace(end, end+'failure\n')):
            with self.assertRaises(ValueError):
                level(bad)

    def test_no_row_only_avd_or_ambiguous_results(self):
        for wrong in (self.event, self.output * 2, self.output.replace(self.event, self.event * 2),
                      self.output.replace(self.event, ''), self.output.replace('lab_key', 'offline_key'),
                      self.output.replace('tee', 'software'), self.output.replace('tee', 'unknown'),
                      self.output.replace('deleted,', ''), self.output.replace('numtests=1', 'numtests=2'),
                      self.output.replace('LabKeyProof', 'Other', 1), self.output.replace('OK (1 test)', 'OK (0 tests)'),
                      self.output.replace('CODE: 0', 'CODE: -3'), self.output.replace('CODE: -1', 'CODE: 0'),
                      self.output.replace(self.event, '').replace(self.identity, self.identity + self.event, 1),
                      self.output.replace('Time:', 'INSTRUMENTATION_RESULT: shortMsg=crash\nTime:'),
                      self.output + 'disconnected'):
            with self.assertRaises(ValueError):
                level(wrong)

import unittest

import ci_moq_probe as mp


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
        ok = 'INSTRUMENTATION_STATUS: moq_play=rendered=90,rate3s=88\nOK (1 test)\n'
        self.assertEqual(mp.parse_status(ok, 'moq_play')['rate3s'], '88')
        with self.assertRaises(Exception):
            mp.parse_status(ok.replace('OK (1 test)', 'FAILURES!!!'), 'moq_play')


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


class RedactTest(unittest.TestCase):
    def test_tickets_are_redacted(self):
        self.assertEqual(mp.redact('x ticket=abc123&y=1, ticket=zz'), 'x ticket=<redacted>&y=1, ticket=<redacted>')


if __name__ == '__main__':
    unittest.main()

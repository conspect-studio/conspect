import io
import unittest
from PIL import Image

if __package__:
    from .fast import Fast
else:
    from fast import Fast


def picture(color='white'):
    buf = io.BytesIO()
    Image.new('RGB', (1280, 720), color).save(buf, 'JPEG')
    return buf.getvalue()


class Model:
    model = 'fixture'
    provider = 'CPUExecutionProvider'
    words = 'Breaking News'

    def detect(self, rgb):
        return [dict(label=label, score=.9, box=[.1,.1,.4,.4]) for label in ('person', 'car')]

    def read(self, rgb):
        return [dict(text=self.words, score=.9, box=[.1,.7,.9,.8])]

    def describe(self, rgb):
        return 'A presenter'

    def faces(self, rgb):
        return [dict(label='face', score=.9, box=[.2,.2,.3,.3])]

    def masks(self, rgb):
        return [[0,0,1,0,1,1]]

    def logos(self, rgb):
        return []


class FastTests(unittest.TestCase):
    def setUp(self):
        self.model = Model()
        self.service = Fast(self.model, self.model, self.model)
        self.data = dict(source='a', actor='op', epoch='epoch', utc_ms=10, pts_ns='1',
                         options=dict(op='fast', profile='news', phrase='breaking NEWS', monitor=True, generation='a'))
        self.jpeg = picture()

    def send(self, pts=1, **options):
        self.data['options'].update(options)
        return self.service.handle(dict(self.data, pts_ns=str(pts)), self.jpeg)

    def test_fresh_evidence_and_latch(self):
        first = self.send()
        self.assertTrue(first['latest']['alert'])
        self.assertTrue(first['diagnostics']['fallback'])
        self.assertEqual(self.send(), {'error':'expired'})
        again = self.send(2)['latest']
        self.assertFalse(again['alert'])
        self.assertEqual(first['latest']['objects'][0]['track_id'], again['objects'][0]['track_id'])
        self.model.words = 'Weather'
        self.assertFalse(self.send(3)['latest']['alert'])
        self.model.words = 'breaking News'
        self.assertTrue(self.send(4)['latest']['alert'])
        self.data['epoch'] = 'new'
        self.assertTrue(self.send()['latest']['alert'])

    def test_scene_reset_and_manual_isolation(self):
        self.send()
        self.assertTrue(self.send(monitor=False)['latest']['alert'])
        self.jpeg = picture('black')
        self.assertIn('scene_cut', self.send(2, monitor=True)['latest']['events'])
        self.assertTrue(self.send(generation='next')['latest']['alert'])

    def test_profiles_and_limits(self):
        result = self.send(profile='people', phrase='')['latest']
        self.assertEqual([o['label'] for o in result['objects']], ['person','face'])
        self.assertFalse(result['text'])
        self.assertEqual(result['people_masks'], [[0,0,1,0,1,1]])
        self.assertEqual(self.send(2, profile='other'), {'error':'invalid'})
        for i in range(40):
            self.send(i+3, profile='live', generation=str(i))
        self.assertLessEqual(len(self.service.history), 16)
        with self.assertRaises(ValueError):
            self.service.handle(dict(self.data, pts_ns='99'), b'bad')

    def test_caption_is_separate(self):
        self.service = Fast(caption=self.model)
        self.assertEqual(self.send(profile='describe', monitor=False)['latest']['description'], 'A presenter')
        self.assertEqual(self.send(monitor=True), {'error':'invalid'})

    def test_identical_live_frame_reuses_only_visual_work(self):
        from unittest.mock import Mock
        self.model.detect = Mock(wraps=self.model.detect)
        self.send(profile='live', phrase='')
        repeat = self.send(2)
        self.assertTrue(repeat['diagnostics']['reused'])
        self.assertEqual(repeat['latest']['pts_ns'], '2')
        self.model.detect.assert_called_once()
        self.jpeg = picture('ivory')
        self.assertFalse(self.send(3)['diagnostics']['reused'])
        self.assertEqual(self.model.detect.call_count, 2)

    def test_pressure_sheds_before_decode(self):
        self.service.pressure = lambda: (True, 6000)
        self.assertEqual(self.service.handle(dict(self.data, pts_ns='99'), b'bad'), {'error':'busy'})

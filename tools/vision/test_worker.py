import struct
import tempfile
import unittest
from pathlib import Path

from tools.vision.store import Store
from tools.vision.worker import Service


class Fixture:
    VERSION = 'test'

    def describe(self, jpeg, labels, **options):
        assert jpeg == b'pixels'
        return {'summary': 'A green field', 'objects': []}

    def embed(self, text):
        return struct.pack('<f', 1.0) + bytes(3071 * 4)


class WorkerTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.store = Store(Path(temp.name) / 'test.db', 'test')
        self.addCleanup(self.store.close)
        self.service = Service(Fixture(), self.store)

    def ask(self, op, actor='a', source='cam', pts='9007199254740993', epoch='source:run:2', **options):
        if op == 'segment':
            options['epoch'] = options.pop('window')
        return self.service.handle(dict(actor=actor, source=source, epoch=epoch, pts_ns=pts,
                                        utc_ms=123, options=dict(op=op, **options)), b'pixels')

    def test_inspection_is_transient_and_handle_scoped(self):
        token = self.ask('inspect')['token']
        self.assertEqual(self.ask('search')['hits'], [])
        for scope in [{'actor': 'b'}, {'source': 'other'}]:
            self.assertEqual(self.ask('save', token=token, **scope)['error'], 'expired')
        saved = self.ask('save', token=token)['id']
        self.assertEqual(self.ask('save', token=token)['error'], 'expired')
        self.assertEqual(self.ask('get', id=saved)['pts_ns'], '9007199254740993')
        self.assertEqual(self.ask('get', source='other', id=saved)['error'], 'missing')
        self.assertEqual(self.ask('search', query='grass', semantic=True)['hits'][0]['id'], saved)

    def test_monitor_save_is_frame_bound_and_searchable(self):
        latest = dict(epoch='source:run:2', pts_ns='23', utc_ms=123, events=['motion'],
                      objects=[dict(label='person', track_id=7, score=.89, box=[.1,.2,.7,.8])],
                      text=[dict(text='Breaking news', score=.92, box=[0,.7,1,.9])])
        data = dict(actor='a', source='cam', epoch=latest['epoch'], pts_ns='22', utc_ms=123,
                    options=dict(op='save_fast', profile='news', latest=latest))
        self.assertEqual(self.service.handle(data, b''), {'error':'expired'})
        data['pts_ns'] = '23'
        saved = self.service.handle(data, b'')['id']
        self.assertEqual(self.service.handle(data, b''), {'error':'expired'})
        self.assertEqual(self.ask('search', query='breaking')['hits'][0]['id'], saved)
        self.assertEqual(self.ask('search', query='person', semantic=True)['hits'][0]['id'], saved)
        self.assertFalse(self.ask('search', source='other')['hits'])
        record = self.ask('get', id=saved)['record']
        self.assertEqual(record['objects'][0]['bbox'], [100,200,700,800])
        self.assertEqual(record['scene']['profile'], 'news')

    def test_segment_boundaries_and_clear(self):
        self.ask('inspect', save=True, pts='10')
        self.ask('inspect', save=True, pts='20')
        token = self.ask('inspect', pts='30')['token']
        result = self.ask('segment', first_pts_ns='9', end_pts_ns='20', **{'window':'source:run:2'})
        self.assertEqual([x['offset_ns'] for x in result['items']], ['1'])
        self.assertEqual(self.ask('clear')['deleted'], 2)
        self.assertEqual(self.ask('save', token=token)['error'], 'expired')

    def test_duplicate_sample_never_creates_two_rows(self):
        self.ask('inspect', save=True)
        self.assertEqual(self.ask('inspect', save=True)['error'], 'expired')
        self.assertEqual(len(self.ask('search')['hits']), 1)

    def test_reuse_identical_pixels_not_permissions_or_timestamps(self):
        from unittest.mock import Mock, patch
        self.service.models.describe = Mock(return_value={'summary':'verified'})
        describe = self.service.models.describe
        with patch('tools.vision.worker.time.monotonic', return_value=100) as clock:
            first = self.ask('inspect', pts='1')
            second = self.ask('inspect', pts='2')
            self.assertEqual(describe.call_count, 1)
            self.assertNotEqual(first['token'], second['token'])
            self.assertEqual(second['pts_ns'], '2')
            self.ask('inspect', pts='3', save=True)
            self.assertEqual(describe.call_count, 1)
            self.assertEqual(self.ask('search')['hits'][0]['pts_ns'], '3')
            clock.return_value = 401
            self.ask('inspect')
            self.assertEqual(describe.call_count, 2)
            self.ask('clear')
            self.ask('inspect')
            self.assertEqual(describe.call_count, 3)
            for change in [dict(actor='x'), dict(source='other'), dict(epoch='source:run:3'),
                           dict(language='fr'), dict(fields=True), dict(labels=['A','B']),
                           dict(labels=['B','A'])]:
                before = describe.call_count
                self.ask('inspect', **change)
                self.assertEqual(describe.call_count, before + 1)
            options = dict(op='inspect', labels=['B','A'])
            data = dict(source='cam', actor='a', epoch='source:run:2', pts_ns='6', utc_ms=123, options=options)
            self.service.handle(data, b'pixelS')
            self.assertEqual(describe.call_count, before + 2)

    def test_watch_reuses_only_the_same_embedding_input(self):
        from unittest.mock import Mock
        embed = self.service.models.embed = Mock(wraps=self.service.models.embed)
        for stamp in ['1', '2']:
            self.ask('inspect', save=True, pts=stamp)
        self.assertEqual(embed.call_count, 1)
        self.assertEqual(len(self.ask('search')['hits']), 2)
        self.ask('clear')
        self.ask('inspect', save=True, pts='3')
        self.assertEqual(embed.call_count, 2)
        self.ask('inspect', save=True, actor='other', pts='4')
        self.assertEqual(embed.call_count, 3)

    def test_ocr_mode_separates_cache_and_cannot_shorten_watch(self):
        from unittest.mock import Mock
        describe = self.service.models.describe = Mock(return_value={'summary': 'field'})
        self.ask('inspect')
        self.ask('inspect', skip_ocr=True)
        self.assertEqual(describe.call_count, 2)
        self.assertTrue(describe.call_args.kwargs['skip_ocr'])
        self.assertEqual(self.ask('inspect', skip_ocr=True, save=True)['error'], 'invalid')
        self.assertEqual(self.ask('inspect', skip_ocr=True, fields=True)['error'], 'invalid')
        self.ask('inspect', save=True)
        self.assertEqual(describe.call_count, 3)
        self.assertFalse(describe.call_args.kwargs['skip_ocr'])

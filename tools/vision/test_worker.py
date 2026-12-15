import struct
import tempfile
import unittest
from pathlib import Path

from tools.vision.store import Store
from tools.vision.worker import Service


class Fixture:
    VERSION = 'test'

    def __init__(self):
        self.calls = 0

    def describe(self, jpeg, labels, **options):
        self.calls += 1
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
        self.models = Fixture()
        self.service = Service(self.models, self.store)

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

    def test_exact_repeat_reuses_summary_without_retaining_pixels(self):
        first = self.ask('inspect')
        second = self.ask('inspect')
        self.assertEqual(self.models.calls, 1)
        self.assertEqual(first['record'], second['record'])
        self.assertEqual(len(self.service.descriptions), 1)
        self.assertNotIn(b'pixels', repr(self.service.descriptions).encode())

    def test_description_cache_is_source_scoped_and_cleared(self):
        self.ask('inspect')
        self.ask('inspect', source='other')
        self.assertEqual(self.models.calls, 2)
        self.ask('clear')
        self.ask('inspect')
        self.assertEqual(self.models.calls, 3)

    def test_description_cache_distinguishes_options_and_is_bounded(self):
        self.ask('inspect', labels=['ball'])
        self.ask('inspect', labels=['person'])
        self.ask('inspect', labels=['ball'], fields=True)
        self.ask('inspect', labels=['ball'], language='de')
        self.assertEqual(self.models.calls, 4)
        for index in range(20):
            self.ask('inspect', pts=str(index), labels=[f'label-{index}'])
        self.assertLessEqual(len(self.service.descriptions), 16)

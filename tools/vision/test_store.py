import struct
import tempfile
import unittest
from pathlib import Path

from tools.vision.store import Store


def vec(i=0):
    values = [0.0] * 3072
    values[i] = 1.0
    return struct.pack("<3072f", *values)


class StoreTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def test_api_and_isolation(self):
        db = Path(self.tmp.name) / "index.sqlite3"
        store = Store(db, "v1")
        row_id = store.add("cam-a", "e1", 100, 1000, {"summary": "Red car", "objects": ["car"]}, vec())
        store.add("cam-a", "e2", 50, 900, {"summary": "Blue bus"}, vec(1))
        store.add("cam-b", "e1", 0, 1000, {"summary": "Red car"}, vec())
        self.assertEqual(row_id, 1)
        self.assertEqual(store.search("cam-a", "", None)[0]["id"], 1)
        self.assertEqual(store.search("cam-a", "RED CAR", None)[0]["summary"], "Red car")
        self.assertEqual(store.search("cam-a", "", vec(), limit=1)[0]["summary"], "Red car")
        self.assertEqual(store.get("cam-a", row_id)["record"]["objects"], ["car"])
        self.assertEqual(store.segment("cam-a", "e1", 90, 110), [{"id": 1, "pts_ns": "100", "offset_ns": "10", "record": {"summary": "Red car", "objects": ["car"]}}])
        self.assertEqual(store.clear("cam-a"), 2)
        self.assertIsNone(store.get("cam-a", row_id))
        store.close()
        reopened = Store(db, "v1")
        self.assertEqual(reopened.search("cam-b", "", None)[0]["id"], 3)
        self.assertEqual(Store(db, "v2").search("cam-b", "", None), [])

    def test_bounds_and_vector_validation(self):
        store = Store(Path(self.tmp.name) / "bounded.sqlite3", "v1", max_rows=2)
        store.add("s", "e", 1, 1, {"summary": "old"}, vec())
        store.add("s", "e", 2, 2, {"summary": "middle"}, vec())
        store.add("s", "e", 3, 3, {"summary": "new"}, vec())
        self.assertEqual([x["summary"] for x in store.search("s", "", None)], ["new", "middle"])
        for invalid in (b"tiny", bytes(3072 * 4)):
            with self.assertRaises(ValueError):
                store.add("s", "e", 4, 4, {"summary": "bad"}, invalid)

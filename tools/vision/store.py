"""Bounded, source-isolated SQLite index for vision summaries and embeddings."""
from __future__ import annotations

import heapq
import json
import math
import os
import sqlite3
import struct
import sys
from pathlib import Path
from typing import Any

_DIM = 3072
_VECTOR_BYTES = _DIM * 4


class Store:
    """Single-process/single-thread local store. Vector values are float32 LE."""

    def __init__(self, path: Path, version: str, *, max_rows: int = 2048, max_bytes: int = 67108864):
        if max_rows < 1 or max_bytes < 65536:
            raise ValueError("max_rows must be positive and max_bytes at least 65536")
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        existed = self.path.exists()
        self.db = sqlite3.connect(self.path)
        if not existed:
            os.chmod(self.path, 0o600)
        self.db.execute("PRAGMA journal_mode=DELETE")
        self.db.execute("PRAGMA synchronous=FULL")
        self.db.execute("PRAGMA secure_delete=ON")
        self.version = str(version)
        self.max_rows = int(max_rows)
        self.max_bytes = int(max_bytes)
        self.db.execute("""CREATE TABLE IF NOT EXISTS records (
            id INTEGER PRIMARY KEY AUTOINCREMENT, version TEXT NOT NULL,
            source TEXT NOT NULL, epoch TEXT NOT NULL, pts_ns INTEGER NOT NULL,
            utc_ms INTEGER NOT NULL, summary TEXT NOT NULL, record TEXT NOT NULL,
            vector BLOB NOT NULL, created INTEGER NOT NULL DEFAULT (unixepoch()))""")
        columns = {row[1]: row[2] for row in self.db.execute("PRAGMA table_info(records)")}
        if columns.get("pts_ns") != "INTEGER":
            self.db.close()
            raise ValueError("Incompatible pre-release timeline schema; preserve and use a new index")
        self.db.execute("CREATE INDEX IF NOT EXISTS idx_lookup ON records(version, source, utc_ms DESC, id DESC)")
        self.db.execute("CREATE INDEX IF NOT EXISTS idx_segment ON records(version, source, epoch, pts_ns)")
        self.db.commit()
        self.page_size = self.db.execute("PRAGMA page_size").fetchone()[0]
        self.pages = self.max_bytes // self.page_size
        self.db.execute(f"PRAGMA max_page_count={self.pages}")
        if self.path.stat().st_size > self.max_bytes:
            raise ValueError("Index larger than configured limit")

    @staticmethod
    def _vector(vector: bytes) -> tuple[bytes, list[float]]:
        if not isinstance(vector, bytes) or len(vector) != _VECTOR_BYTES:
            raise ValueError("vector must be exactly 3072 little-endian float32 values")
        values = struct.unpack("<3072f", vector)
        if not all(map(math.isfinite, values)):
            raise ValueError("vector values must be finite")
        norm2 = sum(x * x for x in values)
        if not 0.99 <= norm2 <= 1.01:
            raise ValueError("vector must be unit-normalized")
        return vector, values

    @staticmethod
    def _decode(row: tuple[Any, ...], *, include_record: bool = False) -> dict[str, Any]:
        result = {"id": row[0], "source": row[1], "epoch": row[2], "pts_ns": str(row[3]), "utc_ms": row[4], "summary": row[5]}
        if include_record:
            result["record"] = json.loads(row[6])
        return result

    def add(self, source: str, epoch: str, pts_ns: int, utc_ms: int, record: dict, vector: bytes) -> int:
        if not isinstance(record, dict):
            raise ValueError("record must be a dict")
        vec, _ = self._vector(vector)
        encoded = json.dumps(record, ensure_ascii=False, separators=(",", ":"), allow_nan=False)
        summary = record.get("summary", "")
        if not isinstance(summary, str):
            raise ValueError("record summary must be a string")
        size = len(encoded.encode()) + len(summary.encode()) + len(vec)
        if size > min(256 * 1024, self.max_bytes // 2):
            raise ValueError("Metadata exceeds storage budget")
        with self.db:
            self._make_room(size)
            cur = self.db.execute("INSERT INTO records(version,source,epoch,pts_ns,utc_ms,summary,record,vector) VALUES(?,?,?,?,?,?,?,?)",
                                  (self.version, str(source), str(epoch), int(pts_ns), int(utc_ms), summary, encoded, vec))
            return int(cur.lastrowid)

    def _make_room(self, size: int) -> None:
        # Keep the free pages for reuse; no checkpoint, VACUUM or intermediate commit.
        self.db.execute("DELETE FROM records WHERE id IN (SELECT id FROM records ORDER BY id DESC LIMIT -1 OFFSET ?)", (self.max_rows - 1,))
        needed = math.ceil(size / self.page_size) + 4  # table + b-tree splits
        used = self.db.execute("PRAGMA page_count").fetchone()[0]
        while used + needed > self.pages + self.db.execute("PRAGMA freelist_count").fetchone()[0]:
            if not self.db.execute("DELETE FROM records WHERE id=(SELECT min(id) FROM records)").rowcount:
                break

    def search(self, source: str, query: str, vector: bytes | None, *, start_ms: int | None = None, end_ms: int | None = None, limit: int = 20) -> list[dict]:
        limit = max(0, min(int(limit), 1000))
        if limit == 0:
            return []
        columns = "id,source,epoch,pts_ns,utc_ms,summary"
        if vector is not None:
            columns += ",vector"
        sql = f"SELECT {columns} FROM records WHERE version=? AND source=?"
        args: list[Any] = [self.version, str(source)]
        if start_ms is not None:
            sql += " AND utc_ms>=?"
            args.append(int(start_ms))
        if end_ms is not None:
            sql += " AND utc_ms<=?"
            args.append(int(end_ms))
        sql += " ORDER BY utc_ms DESC, id DESC"
        q = query.casefold()
        rows = self.db.execute(sql, args)
        if vector is None:
            hits = []
            for row in rows:
                if len(hits) >= limit:
                    break
                if not q or q in row[5].casefold():
                    hits.append({**self._decode(row), "score": 0.0})
            return hits
        qbytes, qvalues = self._vector(vector)
        if sys.version_info >= (3, 12) and sys.byteorder == 'little':
            qvec = memoryview(qbytes).cast('f')
        else:
            qvec = None

        def candidates():
            for row in rows:
                if len(row[6]) != _VECTOR_BYTES:
                    continue
                if qvec is not None:
                    cosine = math.sumprod(qvec, memoryview(row[6]).cast('f'))
                else:
                    values = struct.unpack("<3072f", row[6])
                    cosine = sum(a * b for a, b in zip(qvalues, values))
                if not math.isfinite(cosine):
                    continue
                boost = 0.25 if q and q in row[5].casefold() else 0.0
                yield 0.75 * cosine + boost, row[4], row[0], row[:6]

        return [{**self._decode(r), "score": score} for score, _, _, r in heapq.nlargest(limit, candidates())]

    def contains(self, source: str, epoch: str, stamp: str) -> bool:
        return self.db.execute("SELECT 1 FROM records WHERE version=? AND source=? AND epoch=? AND pts_ns=? LIMIT 1",
                               (self.version, source, epoch, stamp)).fetchone() is not None

    def get(self, source: str, id: int) -> dict | None:
        row = self.db.execute("SELECT id,source,epoch,pts_ns,utc_ms,summary,record FROM records WHERE version=? AND source=? AND id=?", (self.version, str(source), int(id))).fetchone()
        return self._decode(row, include_record=True) if row else None

    def clear(self, source: str) -> int:
        with self.db:
            cur = self.db.execute("DELETE FROM records WHERE source=?", (str(source),))
        return cur.rowcount

    def segment(self, source: str, epoch: str, first_pts_ns: int, end_pts_ns: int) -> list[dict]:
        first, end = int(first_pts_ns), int(end_pts_ns)
        rows = self.db.execute("SELECT id,pts_ns,record FROM records WHERE version=? AND source=? AND epoch=? AND pts_ns>=? AND pts_ns<? ORDER BY pts_ns,id LIMIT 33", (self.version, str(source), str(epoch), first, end)).fetchall()
        return [{"id": r[0], "pts_ns": str(r[1]), "offset_ns": str(int(r[1]) - first), "record": json.loads(r[2])} for r in rows]

    def close(self) -> None:
        self.db.close()

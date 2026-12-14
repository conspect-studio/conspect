"""Bounded, source-isolated SQLite index for vision summaries and embeddings."""
from __future__ import annotations

import json
import math
import os
import sqlite3
import struct
from pathlib import Path
from typing import Any

_DIM = 3072
_VECTOR_BYTES = _DIM * 4


class Store:
    """Single-process/single-thread local store. Vector values are float32 LE."""

    def __init__(self, path: Path, version: str, *, max_rows: int = 2048, max_bytes: int = 67108864):
        if max_rows < 1 or max_bytes < 4096:
            raise ValueError("max_rows must be positive and max_bytes at least 4096")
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
            source TEXT NOT NULL, epoch TEXT NOT NULL, pts_ns TEXT NOT NULL,
            utc_ms INTEGER NOT NULL, summary TEXT NOT NULL, record TEXT NOT NULL,
            vector BLOB NOT NULL, created INTEGER NOT NULL DEFAULT (unixepoch()))""")
        self.db.execute("CREATE INDEX IF NOT EXISTS idx_lookup ON records(version, source, utc_ms DESC, id DESC)")
        self.db.execute("CREATE INDEX IF NOT EXISTS idx_segment ON records(version, source, epoch, pts_ns)")
        self.db.commit()

    @staticmethod
    def _vector(vector: bytes) -> tuple[bytes, list[float]]:
        if not isinstance(vector, bytes) or len(vector) != _VECTOR_BYTES:
            raise ValueError("vector must be exactly 3072 little-endian float32 values")
        values = list(struct.unpack("<3072f", vector))
        if any(not math.isfinite(x) for x in values):
            raise ValueError("vector values must be finite")
        norm2 = sum(x * x for x in values)
        if not 0.99 <= norm2 <= 1.01:
            raise ValueError("vector must be unit-normalized")
        return vector, values

    @staticmethod
    def _decode(row: tuple[Any, ...], *, include_record: bool = False) -> dict[str, Any]:
        result = {"id": row[0], "source": row[1], "epoch": row[2], "pts_ns": row[3], "utc_ms": row[4], "summary": row[5]}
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
        with self.db:
            cur = self.db.execute("INSERT INTO records(version,source,epoch,pts_ns,utc_ms,summary,record,vector) VALUES(?,?,?,?,?,?,?,?)",
                                  (self.version, str(source), str(epoch), str(int(pts_ns)), int(utc_ms), summary, encoded, vec))
            self._evict()
            return int(cur.lastrowid)

    def _evict(self) -> None:
        self.db.execute("DELETE FROM records WHERE id IN (SELECT id FROM records WHERE version=? ORDER BY id DESC LIMIT -1 OFFSET ?)", (self.version, self.max_rows))
        while self.path.stat().st_size > self.max_bytes:
            row = self.db.execute("SELECT id FROM records WHERE version=? ORDER BY id ASC LIMIT 1", (self.version,)).fetchone()
            if row is None:
                break
            self.db.execute("DELETE FROM records WHERE id=?", row)
            self.db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            self.db.commit()
            self.db.execute("VACUUM")

    def search(self, source: str, query: str, vector: bytes | None, *, start_ms: int | None = None, end_ms: int | None = None, limit: int = 20) -> list[dict]:
        limit = max(0, min(int(limit), 1000))
        sql = "SELECT id,source,epoch,pts_ns,utc_ms,summary,record,vector FROM records WHERE version=? AND source=?"
        args: list[Any] = [self.version, str(source)]
        if start_ms is not None:
            sql += " AND utc_ms>=?"; args.append(int(start_ms))
        if end_ms is not None:
            sql += " AND utc_ms<=?"; args.append(int(end_ms))
        rows = self.db.execute(sql, args).fetchall()
        if query:
            q = query.casefold()
            rows = [r for r in rows if q in r[5].casefold() or q in r[6].casefold()]
        if vector is None:
            rows.sort(key=lambda r: (r[4], r[0]), reverse=True)
            return [{**self._decode(r), "score": 0.0} for r in rows[:limit]]
        _, qvec = self._vector(vector)
        ranked = []
        for r in rows:
            _, candidate = self._vector(r[7])
            cosine = sum(a * b for a, b in zip(qvec, candidate))
            lexical = 1.0 if query and query.casefold() in (r[5] + " " + r[6]).casefold() else 0.0
            ranked.append((0.75 * cosine + 0.25 * lexical, r))
        ranked.sort(key=lambda x: (x[0], x[1][4], x[1][0]), reverse=True)
        return [{**self._decode(r), "score": float(score)} for score, r in ranked[:limit]]

    def get(self, source: str, id: int) -> dict | None:
        row = self.db.execute("SELECT id,source,epoch,pts_ns,utc_ms,summary,record FROM records WHERE version=? AND source=? AND id=?", (self.version, str(source), int(id))).fetchone()
        return self._decode(row, include_record=True) if row else None

    def clear(self, source: str) -> int:
        with self.db:
            cur = self.db.execute("DELETE FROM records WHERE version=? AND source=?", (self.version, str(source)))
        return cur.rowcount

    def segment(self, source: str, epoch: str, first_pts_ns: int, end_pts_ns: int) -> list[dict]:
        first, end = int(first_pts_ns), int(end_pts_ns)
        rows = self.db.execute("SELECT id,pts_ns,record FROM records WHERE version=? AND source=? AND epoch=? AND CAST(pts_ns AS INTEGER)>=? AND CAST(pts_ns AS INTEGER)<? ORDER BY CAST(pts_ns AS INTEGER),id", (self.version, str(source), str(epoch), first, end)).fetchall()
        return [{"id": r[0], "pts_ns": r[1], "offset_ns": str(int(r[1]) - first), "record": json.loads(r[2])} for r in rows]

    def close(self) -> None:
        self.db.close()

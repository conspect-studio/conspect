"""One private Unix socket, one offline request at a time. No media logs or files."""

import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import struct
import time
import unicodedata

import numpy as np

if __package__:
    from .inference import MODEL, RATE, Models, active_seconds, unit
else:
    from inference import MODEL, RATE, Models, active_seconds, unit

MAX_META = 4096
MAX_PCM = 15 * RATE * 2
MAX_NAMES = 64
MAX_TOTAL = 1024
ANON_TTL = 120
MATCH = 0.65
MARGIN = 0.10
CLUSTER = 0.52


def valid(value, size):
    return (isinstance(value, str) and value.isprintable() and value == value.strip()
            and 0 < len(value.encode()) <= size)


def normalized_name(name):
    if valid(name, 64):
        name = unicodedata.normalize('NFC', name)
        if valid(name, 64) and not re.fullmatch(r'unknown|speaker +\d+', name, re.I):
            return name
    return None


class Voices:
    def __init__(self, directory):
        db = directory / 'voices.sqlite3'
        if db.is_symlink() or (db.exists() and db.stat().st_mode & 0o077):
            raise PermissionError('Private voice database required')
        self.db = sqlite3.connect(db, timeout=0.2)
        db.chmod(0o600)
        self.db.execute('PRAGMA secure_delete=ON')
        self.db.execute('PRAGMA temp_store=MEMORY')
        self.db.execute('CREATE TABLE IF NOT EXISTS voice('
                        'source TEXT NOT NULL, name TEXT NOT NULL, embedding BLOB NOT NULL, '
                        'PRIMARY KEY(source,name)) WITHOUT ROWID')
        self.anonymous = {}

    def enrolled(self, source):
        rows = self.db.execute('SELECT name,embedding FROM voice WHERE source=? ORDER BY name',
                               (source,))
        return {name: unit(np.frombuffer(blob, '<f4')) for name, blob in rows}

    def enroll(self, source, name, vector):
        with self.db:
            current = self.enrolled(source)
            if any(n.casefold() == name.casefold() or v @ vector >= MATCH
                   for n, v in current.items()):
                return 'conflict'
            if len(current) >= MAX_NAMES or self.db.execute('SELECT count(*) FROM voice').fetchone()[0] >= MAX_TOTAL:
                return 'limit'
            self.db.execute('INSERT INTO voice VALUES(?,?,?)',
                            (source, name, vector.astype('<f4').tobytes()))
        self.anonymous.pop(source, None)
        return None

    def forget(self, source, name):
        with self.db:
            self.db.execute('DELETE FROM voice WHERE source=? AND name=?', (source, name))
        self.anonymous.pop(source, None)

    def expire(self):
        cutoff = time.monotonic() - ANON_TTL
        for source, entries in list(self.anonymous.items()):
            for n, (_, stamp) in list(entries.items()):
                if stamp <= cutoff:
                    del entries[n]
            if not entries:
                del self.anonymous[source]

    def identify(self, source, enrolled, vector):
        ranked = sorted(((float(v @ vector), name) for name, v in enrolled.items()), reverse=True)
        score = min(1.0, max(0.0, ranked[0][0])) if ranked else 0.0
        if score >= MATCH and (len(ranked) == 1 or score - ranked[1][0] >= MARGIN):
            return ranked[0][1], score, True

        self.expire()
        if source not in self.anonymous and len(self.anonymous) >= 64:
            return 'Unknown', score, False
        entries = self.anonymous.setdefault(source, {})
        best, n = max(((v @ vector, i) for i, (v, _) in entries.items()), default=(0, 0))
        if best < CLUSTER:
            if len(entries) >= 16:
                return 'Unknown', score, False
            n = next(i for i in range(1, 17) if i not in entries)
        entries[n] = (vector, time.monotonic())
        return f'Speaker {n}', score, False


class Service:
    def __init__(self, models, voices):
        self.models = models
        self.voices = voices

    def enrollment(self, samples, source, name):
        # Uniform non-overlapping windows, each 2.5–5 s. Reject ambiguous clips.
        vectors = []
        count = max(2, (len(samples) + RATE * 5 - 1) // (RATE * 5))
        for chunk in np.array_split(samples, count):
            if active_seconds(chunk) < 1:
                return 'insufficient_speech'
            if not self.models.ready():
                return 'busy'
            text, vector = self.models.infer(chunk)
            if len(text.split()) < 2 or any(vector @ v < CLUSTER for v in vectors):
                return 'insufficient_speech'
            vectors.append(vector)
        return self.voices.enroll(source, name, unit(np.mean(vectors, axis=0)))

    def handle(self, meta, pcm):
        start = time.monotonic()
        if not isinstance(meta, dict) or set(meta) - {'op', 'source', 'name'}:
            return {'error': 'invalid'}
        op, source = meta.get('op'), meta.get('source')
        name = normalized_name(meta.get('name'))
        sizes = {'list': (0, 0), 'forget': (0, 0), 'enroll': (5, 15), 'transcribe': (1, 6)}
        if not valid(source, 256) or not isinstance(op, str) or op not in sizes:
            return {'error': 'invalid'}
        low, high = sizes[op]
        if len(pcm) % 2 or not low * RATE * 2 <= len(pcm) <= high * RATE * 2:
            return {'error': 'invalid'}
        if op in ('enroll', 'forget') and not name:
            return {'error': 'invalid'}
        text, speaker, score, identified = '', 'Unknown', 0.0, False
        if op == 'forget':
            self.voices.forget(source, name)
        if pcm:
            samples = np.frombuffer(pcm, '<i2').astype(np.float32)
            if op == 'enroll':
                error = self.enrollment(samples, source, name)
                if error:
                    return {'error': error}
            elif (duration := active_seconds(samples)) >= 0.2:
                if not self.models.ready():
                    return {'error': 'busy'}
                text, vector = self.models.infer(samples)
                if text and duration >= 1:
                    speaker, score, identified = self.voices.identify(
                        source, self.voices.enrolled(source), vector)
        return dict(text=text, speaker=speaker, score=score, identified=identified,
                    provider=self.models.provider, model=MODEL,
                    names=list(self.voices.enrolled(source)),
                    ms=round((time.monotonic() - start) * 1000, 2))


def packet(conn, limit, deadline):
    def receive(size):
        data = bytearray()
        while len(data) < size:
            conn.settimeout(max(0, deadline - time.monotonic()))
            part = conn.recv(size - len(data))
            if not part:
                raise ValueError('Incomplete request')
            data.extend(part)
        return data

    size, = struct.unpack('>I', receive(4))
    if size > limit:
        raise ValueError('Invalid length')
    return receive(size)


def request(service, conn):
    try:
        deadline = time.monotonic() + 2.0
        meta = json.loads(packet(conn, MAX_META, deadline).decode('utf-8'))
        pcm = packet(conn, MAX_PCM, deadline)
    except (OSError, ValueError, RecursionError):
        result = {'error': 'invalid'}
    else:
        try:
            result = service.handle(meta, pcm)
        except Exception:
            # Never log audio, names, source IDs, embeddings or exception details.
            result = {'error': 'unavailable'}
    data = json.dumps(result, ensure_ascii=False, allow_nan=False).encode()
    conn.settimeout(1)
    conn.sendall(struct.pack('>I', len(data)) + data)


def main():
    parser = argparse.ArgumentParser()
    for flag in ('socket', 'models', 'state'):
        parser.add_argument('--' + flag, type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    args.state.mkdir(mode=0o700, exist_ok=True)
    for directory in (args.socket.parent, args.state):
        if (directory.is_symlink() or directory.stat().st_uid != os.getuid()
                or directory.stat().st_mode & 0o077):
            raise SystemExit('Private runtime and state directories required')
    with (args.state / 'worker.lock').open('a') as lock, socket.socket(socket.AF_UNIX) as server:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        service = Service(Models(args.models), Voices(args.state))
        if not args.socket.is_symlink() and args.socket.is_socket():
            args.socket.unlink()
        server.bind(str(args.socket))
        args.socket.chmod(0o600)
        server.listen(2)
        server.settimeout(1)
        while True:
            service.voices.expire()
            try:
                conn, _ = server.accept()
                with conn:
                    request(service, conn)
            except (TimeoutError, ConnectionError, BlockingIOError):
                continue


if __name__ == '__main__':
    main()

"""Local single-flight worker. No bearer tokens, web listener or media writes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import socketserver
import struct
import time
from collections import OrderedDict

if __package__:
    from .store import Store
else:
    from store import Store


def monitor_record(profile, latest):
    """Use the existing searchable observation schema, not a second history database."""
    def geometry(entry):
        return dict(score=entry['score'], bbox=[round(x * 1000) for x in entry['box']])

    objects = [dict(id=i, name=obj['label'], mask=[], attributes={'track': str(obj['track_id'])},
                    **geometry(obj)) for i, obj in enumerate(latest['objects'], 1)]
    text = [dict(string=line['text'], **geometry(line)) for line in latest['text']]
    events = latest['events']
    summary = '; '.join([f'Live monitor: {profile}', *events, *(s['string'] for s in text),
                        *(o['name'] for o in objects)])
    return dict(scene={'profile': profile}, events=events, objects=objects, text=text,
                classification=None, relations=[], summary=summary[:4000],
                ocr_skipped=latest.get('ocr_skipped', False))


class Service:
    def __init__(self, models, store):
        self.models = models
        self.store = store
        self.pending = OrderedDict()
        # At most one immutable prediction, never a JPEG, handle or timestamp.
        self.last_prediction = None
        self.last_embedding = None

    def save(self, item, actor):
        summary = item['record']['summary']
        key = (item['source'], actor, item['epoch'], summary)
        cached = self.last_embedding
        if cached and cached[0] > time.monotonic() and cached[1] == key:
            vector = cached[2]
        else:
            vector = self.models.embed(summary)
            self.last_embedding = (time.monotonic() + 60, key, vector)
        return self.store.add(item['source'], item['epoch'], int(item['pts_ns']), item['utc_ms'],
                              item['record'], vector)

    def handle(self, data, jpeg):
        source, actor, options = data['source'], data['actor'], data['options']
        op = options['op']
        now = time.monotonic()
        while self.pending and next(iter(self.pending.values()))[0] <= now:
            self.pending.popitem(last=False)
        if op == 'inspect':
            stamp = data['pts_ns']
            epoch = data['epoch']
            if options.get('save') and self.store.contains(source, epoch, stamp):
                return {'error': 'expired'}
            labels = options.get('labels', [])
            fields = options.get('fields', False)
            language = options.get('language') or 'en'
            skip_ocr = options.get('skip_ocr', False)
            if skip_ocr and (fields or options.get('save')):
                return {'error': 'invalid'}
            key = (source, actor, epoch, tuple(labels), fields, language, skip_ocr, hashlib.sha256(jpeg).digest())
            cached = self.last_prediction
            if cached and cached[0] > now and cached[1] == key:
                result = cached[2]
            else:
                result = self.models.describe(jpeg, labels, fields=fields, language=language, skip_ocr=skip_ocr)
                if not result['summary'].strip():
                    result['summary'] = 'No scene details detected'
                self.last_prediction = (time.monotonic() + 60, key, result)
            item = dict(source=source, epoch=epoch, pts_ns=stamp, utc_ms=data['utc_ms'], record=result)
            if options.get('save'):
                return dict(item, id=self.save(item, actor), token='')
            token = secrets.token_urlsafe(24)
            if len(self.pending) >= 16:
                self.pending.popitem(last=False)
            self.pending[token] = (time.monotonic() + 300, actor, item)
            return dict(item, token=token, id=None)
        if op == 'save_fast':
            latest = options['latest']
            if (jpeg or any(latest[k] != data[k] for k in ('epoch', 'pts_ns', 'utc_ms')) or
                    self.store.contains(source, data['epoch'], data['pts_ns'])):
                return {'error': 'expired'}
            record = monitor_record(options['profile'], latest)
            return dict(source=source, id=self.save(dict(data, record=record), actor))
        if op == 'save':
            token = options['token']
            found = self.pending.get(token)
            if not found or found[1] != actor or found[2]['source'] != source:
                return {'error': 'expired'}
            item = found[2]
            if self.store.contains(source, item['epoch'], item['pts_ns']):
                return {'error': 'expired'}
            saved = self.save(item, actor)
            del self.pending[token]
            return dict(source=source, id=saved)
        if op == 'search':
            query = options.get('query', '').strip()
            vector = self.models.embed(query) if query and options.get('semantic') else None
            hits = self.store.search(source, query, vector, start_ms=options.get('start_ms'),
                                     end_ms=options.get('end_ms'))
            return dict(source=source, hits=hits, model=self.models.VERSION)
        if op == 'get':
            row = self.store.get(source, options['id'])
            return dict(row, model=self.models.VERSION) if row else {'error': 'missing'}
        if op == 'clear':
            if self.last_embedding and self.last_embedding[1][0] == source:
                self.last_embedding = None
            if self.last_prediction and self.last_prediction[1][0] == source:
                self.last_prediction = None
            for token in [t for t, (_, _, item) in self.pending.items() if item['source'] == source]:
                del self.pending[token]
            return dict(source=source, deleted=self.store.clear(source))
        if op == 'segment':
            epoch = options['epoch']
            first, end = int(options['first_pts_ns']), int(options['end_pts_ns'])
            if not epoch.startswith('source:') or not -(2**63) <= first < end < 2**63:
                return {'error': 'invalid'}
            items = self.store.segment(source, epoch, first, end)
            if len(items) > 32:
                return {'error': 'narrow'}
            return dict(source=source, epoch=epoch, items=items, model=self.models.VERSION)
        return {'error': 'invalid'}


class Handler(socketserver.StreamRequestHandler):
    timeout = 4

    def handle(self):
        # Native inference cannot be safely interrupted in-process. On a hang,
        # the service manager restarts this process, not the switcher.
        signal.alarm(45)
        try:
            n, size = struct.unpack('!II', self.rfile.read(8))
            if n > 131072 or size > 4 * 1024 * 1024:
                return
            metadata = json.loads(self.rfile.read(n))
            if n > 16384 and (size or metadata['options']['op'] != 'save_fast'):
                return
            image = self.rfile.read(size)
            if len(image) != size:
                return
            result = self.server.service.handle(metadata, image)
            reply = json.dumps(result, separators=(',', ':'), ensure_ascii=False, allow_nan=False).encode()
            if len(reply) > 2 * 1024 * 1024:
                reply = b'{"error":"narrow"}'
        except Exception:
            # Do not disclose model output, input pixels, prompts, paths or SQLite details.
            reply = b'{"error":"worker"}'
        finally:
            signal.alarm(0)
        try:
            self.wfile.write(struct.pack('!I', len(reply)))
            self.wfile.write(reply)
        except OSError:
            pass


class Server(socketserver.UnixStreamServer):
    request_queue_size = 0

    def handle_error(self, request, client_address):
        # Disconnected readers are expected during navigation.
        pass


def main():
    from models import Models
    parser = argparse.ArgumentParser()
    parser.add_argument('--models', type=Path, required=True)
    parser.add_argument('--state', type=Path, required=True)
    parser.add_argument('--socket', type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    for path in [args.state, args.socket.parent]:
        path.mkdir(mode=0o700, parents=True, exist_ok=True)
        if path.is_symlink() or path.stat().st_uid != os.getuid() or path.stat().st_mode & 0o077:
            raise SystemExit('A private service directory is required')
    models = Models(args.models)
    store = Store(args.state / 'vision.db', models.VERSION)
    if args.socket.is_socket():
        with socket.socket(socket.AF_UNIX) as probe:
            probe.settimeout(1)
            try:
                probe.connect(str(args.socket))
            except ConnectionRefusedError:
                args.socket.unlink()
            else:
                raise SystemExit('Another worker is active')
    with Server(str(args.socket), Handler) as server:
        server.service = Service(models, store)
        try:
            server.serve_forever(poll_interval=30)
        finally:
            store.close()


if __name__ == '__main__':
    main()

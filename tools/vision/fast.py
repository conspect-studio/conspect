"""Resident fast Vision worker. No HTTP, database access or engine credentials."""
import argparse
from collections import OrderedDict, deque
import hashlib
import io
import math
import os
from pathlib import Path
import socket
import time

import cv2
import numpy as np
from PIL import Image

if __package__:
    from .worker import Handler, Server
else:
    from worker import Handler, Server


PROFILES = {'live', 'news', 'sport', 'people', 'compliance', 'describe'}


def decode(jpeg):
    if not 0 < len(jpeg) <= 4 * 1024 * 1024:
        raise ValueError('Invalid preview size')
    try:
        with Image.open(io.BytesIO(jpeg)) as image:
            if image.format != 'JPEG' or image.width * image.height > 4096 * 2160:
                raise ValueError('Invalid preview dimensions')
    except OSError as exc:
        raise ValueError('Invalid JPEG') from exc
    rgb = cv2.imdecode(np.frombuffer(jpeg, np.uint8), cv2.IMREAD_COLOR_RGB | cv2.IMREAD_IGNORE_ORIENTATION)
    if rgb is None:
        raise ValueError('Invalid JPEG')
    return rgb


def overlap(a, b):
    left, top = max(a[0], b[0]), max(a[1], b[1])
    right, bottom = min(a[2], b[2]), min(a[3], b[3])
    common = max(0, right - left) * max(0, bottom - top)
    union = sum((x[2]-x[0]) * (x[3]-x[1]) for x in (a, b)) - common
    return common / union if union > 0 else 0


def track(objects, previous, next_id):
    remaining = list(previous)
    for item in objects:
        candidates = [(overlap(item['box'], old['box']), i) for i, old in enumerate(remaining)
                      if old['label'] == item['label']]
        score, index = max(candidates, default=(0, 0))
        if score >= .4:
            item['track_id'] = remaining.pop(index)['track_id']
        else:
            item['track_id'] = next_id
            next_id += 1
    return next_id


def normalized(text):
    return ' '.join(text.casefold().split())


class Fast:
    def __init__(self, detector=None, reader=None, specialists=None, caption=None,
                 device='CPU', pressure=lambda: (False, None)):
        self.detector, self.reader = detector, reader
        self.specialists, self.caption = specialists, caption
        self.device, self.pressure = device, pressure
        self.history = OrderedDict()
        self.latencies = deque(maxlen=256)
        self.dropped = 0

    def handle(self, data, jpeg):
        start = time.monotonic()
        opts = data['options']
        profile, monitor = opts.get('profile'), opts.get('monitor', False)
        phrase = (opts.get('phrase') or '').strip()
        if (opts['op'] != 'fast' or profile not in PROFILES or len(phrase) > 256 or
                (profile == 'describe' and monitor)):
            return {'error': 'invalid'}
        busy, memory = self.pressure()
        if busy:
            self.dropped += 1
            return {'error': 'busy'}
        pts = int(data['pts_ns'])
        key = (data['source'], data['actor'], data['epoch'], opts.get('generation'), profile, phrase)
        previous = self.history.get(key) if monitor else None
        if previous and pts <= previous['pts']:
            return {'error': 'expired'}
        if previous and (start - previous['time'] > 3 or pts - previous['pts'] > 3_000_000_000):
            previous = None
        # Skip only exact repeats on the same timeline. Never extrapolate boxes
        # onto a different image or suppress OCR/phrase evaluation.
        digest = hashlib.sha256(jpeg).digest() if monitor else None
        reused = previous is not None and digest == previous['digest']
        rgb = decode(jpeg)
        # A tiny luminance signature is sufficient for change detection. Never retain the JPEG.
        signature = cv2.cvtColor(cv2.resize(rgb, (32, 18), interpolation=cv2.INTER_AREA), cv2.COLOR_RGB2GRAY)
        events, objects, text, models = [], [], [], []
        latest = {k: data[k] for k in ('epoch', 'pts_ns', 'utc_ms')}
        if previous:
            change = float(cv2.absdiff(signature, previous['signature']).mean())
            if change >= 42:
                events.append('scene_cut')
                previous = None
            elif change >= 6:
                events.append('motion')
            elif change < .5 and start - previous['last_change'] >= 3:
                events.append('possible_freeze')
        if profile == 'describe':
            models.append(self.caption)
            latest['description'] = self.caption.describe(rgb)[:2048]
        else:
            models.append(self.detector)
            if reused:
                detections = previous['detections']
            else:
                detections = self.detector.detect(rgb)[:64]
            objects = [obj.copy() for obj in detections]
            if profile == 'people':
                objects = [o for o in objects if o['label'] == 'person']
                latest['people_masks'] = self.specialists.masks(rgb)
            if profile in ('people', 'news'):
                objects.extend(self.specialists.faces(rgb)[:24])
                models.append(self.specialists)
            if profile in ('compliance', 'news', 'sport'):
                objects.extend(self.specialists.logos(rgb)[:16])
                if self.specialists not in models:
                    models.append(self.specialists)
            if profile in ('news', 'sport', 'compliance') or phrase:
                models.append(self.reader)
                text = self.reader.read(rgb)[:32]
            if profile == 'sport' and any(o['label'] == 'sports ball' for o in objects):
                events.append('ball_visible')
        match = bool(phrase and normalized(phrase) in normalized(' '.join(t['text'] for t in text)))
        latest.update(objects=objects, text=text, events=events, ocr_skipped=self.reader not in models,
                      alert=match and not (previous and previous['match'] or False))
        fps = 0.0
        if monitor:
            old = previous or {}
            next_id = track(objects, old.get('objects', []), old.get('next_id', 1))
            times = old.get('times', deque(maxlen=20))
            times.append(start)
            if len(times) > 1:
                fps = (len(times)-1) / max(.001, start-times[0])
            self.history[key] = dict(pts=pts, time=start, signature=signature, match=match,
                                      digest=digest, detections=detections,
                                     last_change=previous['last_change'] if previous and change < .5 else start,
                                     objects=objects, next_id=next_id, times=times)
            self.history.move_to_end(key)
            while len(self.history) > 16:
                self.history.popitem(last=False)
        self.latencies.append((time.monotonic() - start) * 1000)
        samples = sorted(self.latencies)
        providers = list(dict.fromkeys(m.provider for m in models))
        names = [m.model for m in models]
        if profile == 'people':
            names.append('PP-HumanSeg')
        diagnostics = dict(model=', '.join(names), provider=', '.join(providers),
                           device=self.device, p50_ms=round(samples[math.ceil(.5*len(samples))-1], 2),
                           p95_ms=round(samples[math.ceil(.95*len(samples))-1], 2),
                            fps=round(fps, 2), dropped=self.dropped, warm=True, reused=reused,
                            fallback=any(p != 'CUDAExecutionProvider' for p in providers))
        if memory is not None:
            diagnostics['vram_mb'] = memory
        return dict(source=data['source'], profile=profile, phrase=phrase, active=False,
                    latest=latest, diagnostics=diagnostics)


def gpu_budget(uuid):
    import pynvml as nv
    nv.nvmlInit()
    handle = nv.nvmlDeviceGetHandleByUUID(uuid)

    def pressure():
        mem = nv.nvmlDeviceGetMemoryInfo(handle)
        temp = nv.nvmlDeviceGetTemperature(handle, nv.NVML_TEMPERATURE_GPU)
        return (mem.free < 1536 * 1024**2 or temp >= 82, mem.used // 1024**2)

    return nv.nvmlDeviceGetName(handle), pressure


def warmup(service):
    # Exercise real kernels (including recognition) before accepting any requests.
    from benchmark_fast import fixture
    data = dict(source='warmup', actor='internal', pts_ns='0', utc_ms=0, epoch='synthetic',
                options=dict(op='fast', profile='describe' if service.caption else 'news'))
    result = service.handle(data, fixture(1))
    if 'error' in result or result['diagnostics']['fallback']:
        raise RuntimeError('Vision GPU warm-up failed')
    if not service.caption and not any('BREAKING NEWS' in s['text'].upper() for s in result['latest']['text']):
        raise RuntimeError('Vision GPU failed the banner check')
    if not service.caption:
        data['options']['profile'] = 'people'
        people = service.handle(data, fixture(2))
        if 'error' in people or people['diagnostics']['fallback'] or 'people_masks' not in people['latest']:
            raise RuntimeError('Vision GPU failed the People check')
    service.latencies.clear()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--models', type=Path, required=True)
    parser.add_argument('--socket', type=Path, required=True)
    parser.add_argument('--caption', action='store_true')
    args = parser.parse_args()
    os.umask(0o077)
    parent = args.socket.parent
    if parent.is_symlink() or parent.stat().st_uid != os.getuid() or parent.stat().st_mode & 0o077:
        raise SystemExit('A private service directory is required')
    uuid = os.environ['CUDA_VISIBLE_DEVICES']
    if not uuid.startswith('GPU-') or ',' in uuid:
        raise SystemExit('Select exactly one GPU by UUID')
    name, pressure = gpu_budget(uuid)
    if pressure()[0]:
        raise SystemExit('Insufficient GPU headroom')
    cv2.setNumThreads(1)
    import onnxruntime as ort
    ort.preload_dlls(directory='')
    if args.caption:
        from caption import Captioner
        service = Fast(caption=Captioner(args.models, 0), device=name, pressure=pressure)
    else:
        from detect import Detector
        from fast_ocr import Reader
        from specialist import Specialists
        service = Fast(Detector(args.models, 0), Reader(args.models, 0), Specialists(args.models, 0),
                       device=name, pressure=pressure)
    warmup(service)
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
        server.service = service
        server.serve_forever()


if __name__ == '__main__':
    main()

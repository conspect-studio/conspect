"""Exercise a private worker socket with synthetic HD previews, never live control calls."""
import argparse
import json
import math
from pathlib import Path
import socket
import struct
import time

import cv2
import numpy as np


def fixture(index):
    frame = np.full((720, 1280, 3), (40, 90, 30), np.uint8)
    cv2.rectangle(frame, (0, 560), (1279, 680), (40, 40, 180), -1)
    cv2.putText(frame, f'BREAKING NEWS {index:04d}', (70, 645), cv2.FONT_HERSHEY_SIMPLEX,
                2.1, (255, 255, 255), 4, cv2.LINE_AA)
    cv2.circle(frame, (100 + index * 10 % 1000, 300), 40, (240, 235, 220), -1)
    return cv2.imencode('.jpg', frame)[1].tobytes()


def request(path, index, streams, profile, jpeg, generation):
    data = dict(actor='offline', source=f'fixture-{index % streams}', epoch='synthetic',
                pts_ns=str((index // streams) * 500_000_000), utc_ms=time.time_ns() // 1_000_000,
                options=dict(op='fast', profile=profile, monitor=profile!='describe', generation=generation))
    meta = json.dumps(data).encode()
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(45)
        sock.connect(str(path))
        sock.sendall(struct.pack('!II', len(meta), len(jpeg)) + meta + jpeg)
        with sock.makefile('rb') as reply:
            size, = struct.unpack('!I', reply.read(4))
            if size > 2 * 1024**2:
                raise ValueError('Oversized reply')
            result = json.loads(reply.read(size))
    if result.get('error'):
        raise RuntimeError(result['error'])
    if result['source'] != data['source'] or result['latest']['pts_ns'] != data['pts_ns']:
        raise ValueError('Frame mismatch')
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('socket', type=Path)
    parser.add_argument('--profile', default='live')
    parser.add_argument('--streams', type=int, choices=range(1, 9), default=1)
    parser.add_argument('--rounds', type=int, choices=range(1, 121), default=10, metavar='1..120')
    args = parser.parse_args()
    generation = str(time.monotonic_ns())
    frames = [fixture(i) for i in range(32)]
    times = []
    start = time.monotonic()
    misses = matches = 0
    for i in range(args.streams * args.rounds):
        due = start + i / (2 * args.streams)
        time.sleep(max(0, due - time.monotonic()))
        before = time.monotonic()
        result = request(args.socket, i, args.streams, args.profile, frames[i % len(frames)], generation)
        done = time.monotonic()
        times.append(round((done-before)*1000, 2))
        misses += done > due + .5
        matches += 'BREAKING NEWS' in ' '.join(t['text'] for t in result['latest']['text']).upper()
    warm = sorted(times[1:] or times)
    print(json.dumps(dict(profile=args.profile, streams=args.streams, samples=len(times),
                          first_ms=times[0], warm_p50_ms=warm[math.ceil(len(warm)*.5)-1],
                          warm_p95_ms=warm[math.ceil(len(warm)*.95)-1], deadline_misses=misses,
                          text_matches=matches, diagnostics=result['diagnostics'])))


if __name__ == '__main__':
    main()

"""Offline manual inspection benchmark. Never persist frames or print model output."""
import argparse
import hashlib
import json
import resource
import time
from pathlib import Path

from models import Models
from worker import Service


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('models', type=Path)
    parser.add_argument('jpeg', type=Path)
    args = parser.parse_args()
    picture = args.jpeg.read_bytes()
    if not 0 < len(picture) <= 4 * 1024 * 1024:
        parser.error('expected a JPEG up to 4 MiB')
    service = Service(Models(args.models), None)
    print('jpeg', len(picture), 'base64', 4 * ((len(picture) + 2) // 3))
    for index, mode in enumerate(('full', 'repeat', 'manual-no-text', 'full')):
        options = {'op': 'inspect'}
        if mode == 'manual-no-text':
            options['skip_ocr'] = True
        payload = dict(source='fixture', epoch='source:fixture:1', actor='benchmark',
                       pts_ns=str(index), utc_ms=index, options=options)
        start, cpu = time.perf_counter(), time.process_time()
        result = service.handle(payload, picture)
        wall, cost = time.perf_counter() - start, time.process_time() - cpu
        digest = hashlib.sha256(json.dumps(result['record'], sort_keys=True).encode()).hexdigest()
        print(mode, f'wall={wall:.6f}s cpu={cost:.6f}s',
              'parent_peak_KiB', resource.getrusage(resource.RUSAGE_SELF).ru_maxrss,
              'record_sha256', digest, flush=True)


if __name__ == '__main__':
    main()

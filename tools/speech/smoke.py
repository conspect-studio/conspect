"""Probe an isolated GPU service with two pinned public test recordings."""

import argparse
import json
from pathlib import Path
import secrets
import socket
import struct
import wave

if __package__:
    from .provision import FIXTURES, verify
else:
    from provision import FIXTURES, verify


def clip(root, index, start=0, seconds=4):
    with wave.open(str(root / f'{index}.wav')) as stream:
        stream.setpos(16000 * start)
        return stream.readframes(16000 * seconds)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--socket', type=Path, required=True)
    parser.add_argument('--models', type=Path, required=True)
    args = parser.parse_args()
    for remote, pin in FIXTURES.items():
        verify(args.models / Path(remote).name, pin)
    source = 'speech-test-' + secrets.token_hex(12)

    def call(op, pcm=b''):
        metadata = dict(source=source, op=op)
        if op in ('enroll', 'forget'):
            metadata['name'] = 'Fixture'
        data = json.dumps(metadata).encode()
        with socket.socket(socket.AF_UNIX) as client:
            client.settimeout(10)
            client.connect(str(args.socket))
            client.sendall(struct.pack('>I', len(data)) + data + struct.pack('>I', len(pcm)) + pcm)
            with client.makefile('rb') as response:
                size, = struct.unpack('>I', response.read(4))
                if size > 16384:
                    raise ValueError('Oversize result')
                result = json.loads(response.read(size))
        if result.get('provider') != 'CUDAExecutionProvider':
            raise RuntimeError('Expected CUDA result: ' + result.get('error', 'fallback'))
        print(op, result['provider'], result['model'], result['ms'], 'ms',
              'identified', result['identified'], 'score', round(result['score'], 3))
        return result

    print('Test source:', source, flush=True)
    try:
        initial = call('transcribe', clip(args.models, 0))
        if 'after early nightfall the yellow lamps' not in initial['text'] or initial['identified']:
            raise RuntimeError('Unexpected fixture transcript or label')
        if call('enroll', clip(args.models, 1, 0, 5))['names'] != ['Fixture']:
            raise RuntimeError('Enrollment failed')
        positive = call('transcribe', clip(args.models, 1, 5))
        if not positive['identified'] or positive['speaker'] != 'Fixture':
            raise RuntimeError('Unexpected false negative')
        if call('transcribe', clip(args.models, 0))['identified']:
            raise RuntimeError('Unexpected false positive')
    finally:
        if call('forget')['names'] or call('list')['names']:
            raise RuntimeError('Test label removal failed')


if __name__ == '__main__':
    main()

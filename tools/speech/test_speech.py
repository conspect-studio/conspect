import json
import os
from pathlib import Path
import socket
import struct
import wave

import numpy as np
import pytest

from tools.speech import worker, inference
from tools.speech.inference import Models, RATE, unit
from tools.speech.provision import FIXTURES, verify


def vector(i):
    result = np.zeros(256, np.float32)
    result[i] = 1
    return result


class Stub:
    provider = 'test'

    def ready(self):
        return True

    def infer(self, samples):
        return 'a short sentence', vector(0)


@pytest.fixture
def service(tmp_path):
    return worker.Service(Stub(), worker.Voices(tmp_path))


def audio(seconds):
    return struct.pack('<hh', -1024, 1024) * (RATE * seconds // 2)


def wire(service, meta, pcm=b'', header=None):
    data = json.dumps(meta).encode()
    if header is None:
        header = struct.pack('>I', len(data)) + data + struct.pack('>I', len(pcm)) + pcm
    left, right = socket.socketpair()
    with left, right:
        left.sendall(header)
        left.shutdown(socket.SHUT_WR)
        worker.request(service, right)
        return json.loads(worker.packet(left, 16384, worker.time.monotonic() + 1))


def test_private_wire_and_bounds(service):
    meta = dict(op='transcribe', source='a')
    result = wire(service, meta, audio(1))
    assert set(result) == {'text', 'speaker', 'score', 'identified', 'provider', 'model', 'ms', 'names'}
    assert result['text'] == 'a short sentence' and result['speaker'] == 'Speaker 1'
    assert not result['identified'] and result['names'] == []
    for header in [b'', b'\0', struct.pack('>I', worker.MAX_META + 1),
                   struct.pack('>I', 2) + b'{}' + struct.pack('>I', worker.MAX_PCM + 1),
                   struct.pack('>I', 2) + b'{}' + struct.pack('>I', 4) + b'xx']:
        assert wire(service, meta, header=header) == {'error': 'invalid'}
    for bad in [None, [], {}, dict(meta, op=[]), dict(meta, source=''), dict(meta, foo=True)]:
        assert wire(service, bad) == {'error': 'invalid'}
    for pcm in [b'', b'abc', audio(1)[:-2], audio(1) + b'!', audio(7)]:
        assert service.handle(meta, pcm) == {'error': 'invalid'}
    assert service.handle(dict(op='list', source='a'), audio(1)) == {'error': 'invalid'}


def test_silence_and_backpressure_never_label(service):
    meta = dict(op='transcribe', source='a')
    service.models.ready = lambda: False
    for quiet in [bytes(2 * RATE), struct.pack('<h', 2500) * RATE]:
        result = wire(service, meta, quiet)
        assert not result['text'] and result['speaker'] == 'Unknown' and not result['identified']
    assert wire(service, meta, audio(1)) == {'error': 'busy'}
    assert service.voices.anonymous == {}
    assert wire(service, dict(op='list', source='a'))['names'] == []


def test_enrollment_limits_scope_restart_and_forget(service, tmp_path):
    meta = dict(op='enroll', source='a', name='Mélanie')
    for name in [None, ' Speaker', 'Speaker 1', 'Unknown', 'x\n', '😄' * 17, '\ud800']:
        assert service.handle(dict(meta, name=name), audio(5)) == {'error': 'invalid'}
    for seconds in [4, 16]:
        assert service.handle(meta, audio(seconds)) == {'error': 'invalid'}
    assert service.handle(meta, bytes(10 * RATE)) == {'error': 'insufficient_speech'}
    assert service.handle(meta, audio(15))['names'] == ['Mélanie']
    assert service.handle(meta, audio(5)) == {'error': 'conflict'}
    assert service.handle(dict(meta, name='Different'), audio(5)) == {'error': 'conflict'}
    assert (tmp_path / 'voices.sqlite3').stat().st_mode & 0o077 == 0
    service.voices.db.close()
    service.voices = worker.Voices(tmp_path)
    other = wire(service, dict(op='transcribe', source='b'), audio(1))
    assert not other['identified'] and not other['names']
    match = wire(service, dict(op='transcribe', source='a'), audio(1))
    assert match['identified'] and match['speaker'] == 'Mélanie'
    assert wire(service, dict(meta, op='forget'))['names'] == []
    assert not wire(service, dict(op='transcribe', source='a'), audio(1))['identified']
    assert not (tmp_path / 'voices.sqlite3').read_bytes().count('Mélanie'.encode())


def test_enrollment_rejects_voice_changes(service):
    speakers = iter([vector(1), vector(2)])
    service.models.infer = lambda _: ('hello world', next(speakers))
    meta = dict(op='enroll', source='a', name='Presenter')
    assert service.handle(meta, audio(6)) == {'error': 'insufficient_speech'}
    assert service.voices.enrolled('a') == {}


def test_anonymous_retention_and_low_margin(service, monkeypatch):
    voices = service.voices
    enrolled = {'A': vector(1), 'B': vector(2)}
    ambiguous = unit(vector(1) + vector(2))
    label, score, match = voices.identify('a', enrolled, ambiguous)
    assert label == 'Speaker 1' and score > worker.MATCH and not match
    assert voices.identify('a', enrolled, vector(3))[0] == 'Speaker 2'
    assert voices.identify('a', enrolled, ambiguous)[0] == 'Speaker 1'
    assert voices.identify('b', {}, vector(3))[0] == 'Speaker 1'
    later = worker.time.monotonic() + worker.ANON_TTL + 1
    monkeypatch.setattr(worker.time, 'monotonic', lambda: later)
    voices.expire()
    assert not voices.anonymous


def test_model_verification_and_no_cpu_fallback(tmp_path, monkeypatch):
    (tmp_path / 'model.onnx').write_bytes(b'corrupted')
    with pytest.raises(ValueError, match='Invalid speech artifact'):
        Models(tmp_path, test_cpu=True)
    monkeypatch.setattr(inference, 'gpu_admission', lambda: lambda: True)
    monkeypatch.setattr(inference, 'verify', lambda *_: None)
    monkeypatch.setattr(inference.ort, 'preload_dlls', lambda **_: None)
    monkeypatch.setattr(inference.ort, 'get_available_providers', lambda: ['CPUExecutionProvider'])
    with pytest.raises(RuntimeError, match='provider unavailable'):
        Models(tmp_path)


@pytest.mark.skipif(not os.getenv('SPEECH_TEST_MODELS'), reason='requires pinned local models and fixtures')
def test_real_models(tmp_path):
    root = Path(os.environ['SPEECH_TEST_MODELS'])
    for remote, pin in FIXTURES.items():
        verify(root / Path(remote).name, pin)
    service = worker.Service(Models(root, test_cpu=True), worker.Voices(tmp_path))

    def clip(i, start=0, length=4):
        with wave.open(str(root / f'{i}.wav')) as stream:
            assert (stream.getframerate(), stream.getnchannels(), stream.getsampwidth()) == (RATE, 1, 2)
            stream.setpos(start * RATE)
            return stream.readframes(length * RATE)

    meta = dict(op='transcribe', source='demo')
    expected = 'after early nightfall the yellow lamps would light up here and there'
    assert service.handle(meta, clip(0))['text'] == expected
    assert service.handle(meta, clip(1))['speaker'] == 'Speaker 2'
    assert service.handle(meta, clip(1, 8))['speaker'] == 'Speaker 2'
    enroll = dict(meta, op='enroll', name='Reader')
    assert service.handle(enroll, clip(1, 0, 5))['names'] == ['Reader']
    positive = service.handle(meta, clip(1, 5))
    assert positive['identified'] and positive['speaker'] == 'Reader'
    negative = service.handle(meta, clip(0))
    assert not negative['identified'] and negative['speaker'] == 'Speaker 1'
    assert service.handle(dict(enroll, op='forget'), b'')['names'] == []

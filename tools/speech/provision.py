"""Download pinned public artifacts at install time. The worker never calls fetch."""

import argparse
import hashlib
import os
from pathlib import Path
import tempfile

ASR = 'csukuangfj/sherpa-onnx-nemo-ctc-en-conformer-small/resolve/808a1d9d688b060b008b4fb50817e0b1cb51e572/'
VOICE = 'Wespeaker/wespeaker-voxceleb-resnet34-LM/resolve/f0c48c298fd835726c27956a5d617bad7115627e/'
VOCABULARY_SHA256 = '1adce7866285e6a4aac6208b120d5b8e4302b7cae5f2ae541c343097773fd988'
MODELS = {
    ASR + 'model.onnx': (85328165, '441328b21c76594232602e7bb10aad195809502093b39b16ebeba06ef86e0b17'),
    ASR + 'tokens.txt': (11611, VOCABULARY_SHA256),
    VOICE + 'voxceleb_resnet34_LM.onnx': (26530309, '7bb2f06e9df17cdf1ef14ee8a15ab08ed28e8d0ef5054ee135741560df2ec068'),
}
FIXTURES = {
    ASR + 'test_wavs/0.wav': (212044, '6bc58a4efdf20daac252b6b1502632601a71efe0308f6757dc1eda34891a7e4f'),
    ASR + 'test_wavs/1.wav': (534924, '5143a6ba93c4b274e2c4ac22deb75c2c48936c853f0519add1de828b6c79cc5a'),
}


def verify(path, pin):
    size, digest = pin
    if not path.is_symlink() and path.is_file() and path.stat().st_size == size:
        with path.open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() == digest:
                return
    raise ValueError(f'Invalid speech artifact: {path.name}')


def fetch(root, remote, pin):
    import urllib.request

    target = root / Path(remote).name
    if target.exists():
        verify(target, pin)
        return
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        staged = Path(tmp) / target.name
        with urllib.request.urlopen('https://huggingface.co/' + remote, timeout=90) as response:
            if not response.url.startswith('https://'):
                raise ValueError('Unexpected model redirect')
            with staged.open('xb') as out:
                while block := response.read(1024 * 1024):
                    if out.tell() + len(block) > pin[0]:
                        raise ValueError('Oversize artifact')
                    out.write(block)
        verify(staged, pin)
        os.link(staged, target)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--models', required=True, type=Path)
    parser.add_argument('--fixtures', action='store_true')
    args = parser.parse_args()
    args.models.mkdir(exist_ok=True, parents=True)
    for remote, pin in (MODELS | (FIXTURES if args.fixtures else {})).items():
        fetch(args.models, remote, pin)
        print('Verified', Path(remote).name)

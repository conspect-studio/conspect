"""16-kHz PCM → English CTC transcript and normalized WeSpeaker embedding."""

from itertools import groupby
import os
from pathlib import Path
import re

import kaldi_native_fbank as knf
import numpy as np
import onnxruntime as ort

if __package__:
    from .provision import MODELS, verify
else:
    from provision import MODELS, verify

RATE = 16_000
MODEL = 'NeMo Conformer CTC Small EN + WeSpeaker ResNet34-LM'
CUDA = 'CUDAExecutionProvider'


def gpu_admission():
    import pynvml as nv

    uuid = os.environ.get('CUDA_VISIBLE_DEVICES', '')
    if not re.fullmatch(r'GPU-[0-9A-Fa-f-]{36}', uuid):
        raise RuntimeError('Select one GPU by UUID')
    nv.nvmlInit()
    handle = nv.nvmlDeviceGetHandleByUUID(uuid)

    def ready(reserve_mib=1536):
        return (nv.nvmlDeviceGetMemoryInfo(handle).free >= reserve_mib * 1024**2
                and nv.nvmlDeviceGetTemperature(handle, nv.NVML_TEMPERATURE_GPU) < 82)

    if not ready(3584):
        raise RuntimeError('Insufficient GPU headroom')
    return ready


def active_seconds(samples):
    # Ignore DC. Count 20 ms frames over approximately -46 dBFS.
    windows = samples[:len(samples) // 320 * 320].reshape(-1, 320)
    return np.count_nonzero(windows.std(axis=1) > 164) / 50


def features(samples):
    options = knf.FbankOptions()
    options.frame_opts.dither = 0
    options.frame_opts.snip_edges = False
    options.mel_opts.num_bins = 80
    bank = knf.OnlineFbank(options)
    bank.accept_waveform(RATE, samples.tolist())
    bank.input_finished()
    frames = np.stack([bank.get_frame(i) for i in range(bank.num_frames_ready)])
    return frames - frames.mean(axis=0)


def unit(vector):
    norm = np.linalg.norm(vector)
    if vector.shape != (256,) or not np.isfinite(norm) or norm < 1e-6:
        raise ValueError('Invalid speaker vector')
    return vector / norm


class Models:
    def __init__(self, root, *, test_cpu=False):
        # CPU is for fixture tests only. It is not a CLI or environment option.
        self.provider = 'CPUExecutionProvider' if test_cpu else CUDA
        self.ready = (lambda: True) if test_cpu else gpu_admission()
        for remote, pin in MODELS.items():
            verify(root / Path(remote).name, pin)
        if not test_cpu:
            ort.preload_dlls(directory='')
        if self.provider not in ort.get_available_providers():
            raise RuntimeError('Speech provider unavailable')
        self.tokens = {}
        for line in (root / 'tokens.txt').read_text(encoding='utf-8').splitlines():
            symbol, index = line.split()
            self.tokens[int(index)] = symbol
        self.asr = self.session(root / 'model.onnx', 512)
        self.voice = self.session(root / 'voxceleb_resnet34_LM.onnx', 256)
        # Warm both graphs at the maximum chunk length before socket admission.
        self.infer(np.random.default_rng(0).normal(0, 512, RATE * 6).astype(np.float32))
        if not self.ready():
            raise RuntimeError('GPU headroom lost during warm-up')

    def session(self, path, mib):
        options = ort.SessionOptions()
        options.intra_op_num_threads = options.inter_op_num_threads = 1
        options.add_session_config_entry('session.intra_op.allow_spinning', '0')
        cuda_options = dict(device_id=0, gpu_mem_limit=mib * 1024**2,
                            arena_extend_strategy='kSameAsRequested',
                            cudnn_conv_algo_search='HEURISTIC', cudnn_conv_use_max_workspace='0')
        providers = [(CUDA, cuda_options)] if self.provider == CUDA else [self.provider]
        session = ort.InferenceSession(str(path), options, providers=providers)
        session.disable_fallback()
        if session.get_providers()[0] != self.provider:
            raise RuntimeError('Speech provider fallback rejected')
        return session

    def infer(self, samples):
        frames = features(samples)
        standardized = frames / (frames.std(axis=0) + 1e-5)
        logits = self.asr.run(None, {'audio_signal': standardized.T[None],
                                     'length': np.array([len(frames)], np.int64)})[0][0]
        if not np.isfinite(logits).all():
            raise ValueError('Nonfinite ASR output')
        ids = (i for i, _ in groupby(logits.argmax(axis=-1)) if i not in (0, 1024))
        text = ''.join(self.tokens[i] for i in ids).replace('▁', ' ').strip()
        vector = self.voice.run(None, {'feats': frames[None]})[0][0]
        return text, unit(vector)

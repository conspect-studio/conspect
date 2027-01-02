#!/usr/bin/env python3
"""#1070 MoQ interop on a hosted emulator against the engine's CI probe (moq-ingest examples/moq_interop.rs).

ci_moq_probe.py <probe-binary> <out-dir>

The probe runs on this runner, bound dual-stack on [::]:4443; the API 36 phone emulator reaches it at 10.0.2.2
over UDP with the probe's self-signed certificate pinned by SHA-256. Synthetic media only: generated H.264/AAC
from ffmpeg for playback, a generated YUV pattern and tone for publish. Not a physical device, real network,
account, production engine or camera/microphone proof.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import struct
import subprocess
import threading
import sys
import tempfile
import time
import zlib

import ci_capture as cc
import ci_capture_shell as cs
import ci_iso_phone as iso
import emulator_smoke as es
import inspect_iso

TEST_CLASS = es.APP_ID + '.live.MoqProbeInstrumentedTest'
AVD = 'conspect-moq-probe-ci'
PORT = 4443
SUMMARY = re.compile(r'^PUBLISH-SUMMARY (.*)$', re.M)


def parse_summary(text: str) -> dict:
    lines = SUMMARY.findall(text)
    if not lines:
        raise cc.fail('probe printed no PUBLISH-SUMMARY')
    fields = dict(kv.split('=', 1) for kv in lines[-1].split())
    for key in ('video_frames', 'idr', 'idr_with_sps', 'audio_frames', 'aac_frames'):
        fields[key] = int(fields[key])
    return fields


def require_publish(summary: dict) -> None:
    if summary.get('result') != 'PASS':
        raise cc.fail(f'probe publish verdict {summary.get("result")}')
    if summary['video_frames'] < 150 or summary['idr'] < 3 or summary['idr'] != summary['idr_with_sps']:
        raise cc.fail('publish video below the bar (150 frames, an IDR with SPS/PPS at least every 2 s)')
    if summary['aac_frames'] < 300 or summary.get('monotonic') != 'true':
        raise cc.fail('publish audio below the bar or not monotonic')


def save_failed_leg_diagnostics(device, logs: Path) -> None:
    """Keep only bounded numeric/enum records, never general INFO text from these tags."""
    text = device.shell('logcat', '-d', '-t', '4000', '-v', 'epoch',
                        'LiveStages:I', 'IsoClipProbe:W', '*:S')
    save_typed_diagnostics(text, logs / 'failed-leg-diagnostics.log')


def save_typed_diagnostics(text: str, path: Path) -> None:
    prefix = r'\s*(\d{1,12}\.\d{1,9})\s+\d+\s+\d+\s+'
    pressure = (r'I LiveStages\s*:\s*(input_pressure n=\d{1,20} queued=(?:true|false) '
                r'age_us=-?\d{1,20} post_fanout_ingress_delta_us=-?\d{1,20} '
                r'pts_delta_us=-?\d{1,20} admission_us=-?\d{1,20})')
    extractor = (r'W IsoClipProbe\s*:\s*(reject reason=sample index=[01] video=(?:true|false) '
                 r'check=(?:track_index|sample_time|sync_flag|sample_read))')
    pattern = re.compile(prefix + '(?:' + pressure + '|' + extractor + ')', re.ASCII)
    records = []
    for line in text.splitlines():
        match = pattern.fullmatch(line)
        if match:
            records.append(f'{match[1]} {match[2] or match[3]}\n')
    if records:
        path.write_text(''.join(records))


def redact(text: str) -> str:
    return re.sub(r'(ticket=)[^&\s,"\']*', r'\1<redacted>', text)


def stages(output: str, key: str) -> list[str]:
    return re.findall(rf'^INSTRUMENTATION_STATUS: {key}=([a-z0-9:-]+)\s*$', output, re.M)


def diagnostics(output: str) -> list[str]:
    """Surface variants and codec faults from the play leg, redacted, for the job log."""
    lines = re.findall(r'^INSTRUMENTATION_STATUS: (moq_play_variant|moq_play_steady|moq_codec_fault)=([^\r\n]*)', output, re.M)
    return [redact(f'{k}: {v}') for k, v in lines]


def parse_status(output: str, key: str, method: str) -> dict:
    records = re.findall(rf'^INSTRUMENTATION_STATUS: {key}=([^\r\n]*)', output, re.M)
    if len(records) != 1 or instrument_result(output, method):
        # The failure text (stack and message) never carries a ticket from the app; redact anyway.
        print(redact(output)[-6000:], file=sys.stderr)
        raise cc.fail(f'instrumentation {key} failed: ' + '; '.join(
            (['want 1 status record, got ' + str(len(records))] if len(records) != 1 else []) + instrument_result(output, method)))
    return dict(kv.split('=', 1) for kv in records[0].split(','))


def media(work: Path) -> tuple[Path, Path]:
    h264, aac = work / 'probe.h264', work / 'tone.aac'
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'testsrc2=size=320x180:rate=30', '-t', '4',
                    '-c:v', 'libx264', '-profile:v', 'baseline', '-g', '30', '-bf', '0', '-pix_fmt', 'yuv420p',
                    '-x264-params', 'aud=1', '-f', 'h264', str(h264)], check=True, timeout=120)
    # The probe splits access units on AUD NAL units (type 9); without them it has no frames to serve.
    require_aud(h264.read_bytes())
    subprocess.run(['ffmpeg', '-v', 'error', '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000', '-t', '4',
                    '-ac', '1', '-c:a', 'aac', '-b:a', '96k', '-f', 'adts', str(aac)], check=True, timeout=120)
    return h264, aac


def require_aud(data: bytes, minimum: int = 30) -> None:
    count = sum(1 for i in range(len(data) - 3)
                if data[i] == 0 and data[i + 1] == 0 and data[i + 2] == 1 and data[i + 3] & 0x1f == 9)
    if count < minimum:
        raise cc.fail(f'fixture has {count} access unit delimiters; the probe needs one per frame')


def ffprobe_frames(path: Path, stream: str) -> int:
    out = subprocess.check_output(['ffprobe', '-v', 'error', '-select_streams', stream, '-count_frames',
                                   '-show_entries', 'stream=nb_read_frames,codec_name', '-of', 'json', str(path)],
                                  text=True, timeout=120)
    streams = json.loads(out)['streams']
    return int(streams[0]['nb_read_frames']) if streams else 0


def start_probe(binary: Path, work: Path, h264: Path, aac: Path) -> tuple[subprocess.Popen, str, list[str], Path]:
    tickets, dump, log = work / 'tickets.txt', work / 'dump', work / 'probe.log'
    dump.mkdir()
    env = dict(os.environ, MOQ_INTEROP_BIND=f'[::]:{PORT}', MOQ_INTEROP_SECS='3600', MOQ_INTEROP_TICKETS='6', MOQ_INTEROP_REFILL_SECS=str(REFILL_S),
               MOQ_INTEROP_DUMP=str(dump))
    proc = subprocess.Popen([str(binary), str(h264), str(tickets), str(aac)], stdout=log.open('w'),
                            stderr=subprocess.STDOUT, env=env, start_new_session=True)
    for _ in range(600):
        text = log.read_text() if log.exists() else ''
        m = re.search(r'^READY port=(\d+) .*cert_sha256=([0-9a-f]{64})', text, re.M)
        if m:
            if int(m[1]) != PORT:
                raise cc.fail('probe bound an unexpected port')
            queries = [line.split(' ', 1)[1] for line in tickets.read_text().splitlines() if line]
            return proc, m[2], queries, log
        if proc.poll() is not None:
            raise cc.fail('probe exited before READY')
        time.sleep(0.5)
    raise cc.fail('probe not ready')


BG_CLASS = 'studio.conspect.cast.tv.live.LiveServiceBackgroundTest'
BG_MODES = ('background', 'combined')
TEST_METHODS = {'play': 'playsProbeOutput', 'publish': 'publishesToProbe', 'renew': 'renewsPlaybackLeasesWithoutGaps'}
BG_METHODS = {'background': 'keepsPublishingThroughDeviceEvents', 'combined': 'sendsPlaysAndRecordsThroughACut'}


def leg_test(mode: str) -> str:
    """`Class#method` of a leg's one test."""
    return BG_CLASS + '#' + BG_METHODS[mode] if mode in BG_MODES else TEST_CLASS + '#' + TEST_METHODS[mode]


def instrument_result(output: str, method: str) -> list[str]:
    """Pure: why a leg's `am instrument -r` output is not exactly its one test passing; [] when it is. Three separate
    conditions (lead): the run's own count line is "OK (1 test)"; the run ran exactly one test; and that test is
    [method] and finished with status 0 (not -1 failure, -2 error, -3 ignored, -4 assumption failure)."""
    bad = []
    ok = re.findall(r'^OK \((\d+) tests?\)\s*$', output, re.M)
    if not ok:
        bad.append('the instrumentation did not end OK' + (' (FAILURES!!!)' if 'FAILURES!!!' in output else ''))
    elif ok[-1] != '1':
        bad.append(f'the instrumentation counted {ok[-1]} tests, not the leg\'s 1')
    # Status blocks: the keys before each INSTRUMENTATION_STATUS_CODE line.
    ends, block = [], {}
    for line in output.splitlines():
        m = re.match(r'^INSTRUMENTATION_STATUS: (class|test)=(\S+)', line)
        if m:
            block[m[1]] = m[2]
            continue
        m = re.match(r'^INSTRUMENTATION_STATUS_CODE: (-?\d+)', line)
        if m:
            if m[1] != '1' and m[1] != '2':  # 1 = started, 2 = in-progress report; anything else ends a test
                ends.append((block.get('test'), int(m[1])))
            block = {}
    mine = [code for test, code in ends if test == method]
    if not mine:
        bad.append(f'{method} never finished')
    elif mine[-1] != 0:
        bad.append(f'{method} finished with status {mine[-1]}, not 0')
    others = sorted({t for t, _ in ends if t != method})
    if others:
        bad.append('other tests ran in this leg: ' + ', '.join(str(t) for t in others))
    return bad
# The probe mints one fresh ticket this often (scripts/patches/moq-interop-refill.patch), for the renewal leg: a ticket
# is at most ~10 s old when taken (8 s + forwarding), and about 8 stay admitted at once (the runtime cap is 16).
REFILL_S = 8
RENEW_TIMEOUT_S = 600


class RefillForwarder:
    """Forwards each ticket the probe mints into the app's private files on the device (run-as, debug APK), where
    the renewal test takes the newest unused one at every acquire. Tickets never reach a log or an argument list
    that is printed."""

    def __init__(self, device, refill: Path, sleep=time.sleep) -> None:
        self.device, self.refill, self.sleep = device, refill, sleep
        self.sent = 0
        self.stop_flag = threading.Event()
        self.thread = threading.Thread(target=self.run, daemon=True)

    def forward_new(self) -> int:
        lines = self.refill.read_text().splitlines() if self.refill.exists() else []
        n = 0
        for line in lines[self.sent:]:
            query = line.split(' ', 1)[-1]
            if not re.fullmatch(r'[A-Za-z0-9=&_.~%-]+', query):
                raise cc.fail('unexpected ticket shape')
            self.device.raw('shell', 'run-as', es.APP_ID, 'sh', '-c', f"'echo {query} >> files/moq-refill.txt'", timeout=30)
            n += 1
        self.sent += n
        return n

    def run(self) -> None:
        while not self.stop_flag.is_set():
            try:
                self.forward_new()
            except Exception as exc:  # evidence: a forwarding fault shows as refused acquires in the test
                print(f'refill forward: {type(exc).__name__}', file=sys.stderr)
            self.stop_flag.wait(2)

    def __enter__(self):
        self.device.raw('shell', 'run-as', es.APP_ID, 'sh', '-c', "'rm -f files/moq-refill.txt'", timeout=30)
        self.forward_new()
        self.thread.start()
        return self

    def __exit__(self, *exc) -> None:
        self.stop_flag.set()
        self.thread.join(10)
RECEIVER_HTTPS = 4446
RECEIVER_SOURCE = 'phone'


RECV_SNAPSHOT = re.compile(r'^RECV-SNAPSHOT unix_ms=(\d+) source=(\S+) session=(\d+) file=(\S+)', re.M)


def newest_snapshot(receiver_text: str, source: str, after_ms: int | None = None) -> str | None:
    """Pure: the file of the newest RECV-SNAPSHOT for [source] (moq-ingest 9b103427: `<dir>/<source>-<n>.y4m`, the
    newest 30 kept), at or after [after_ms] when given (the picture at the shot, not an older one); None if none."""
    rows = [(int(m[1]), m[4]) for m in RECV_SNAPSHOT.finditer(receiver_text)
            if m[2] == source and (after_ms is None or int(m[1]) >= after_ms)]
    return max(rows)[1] if rows else None


def receiver_frame(receiver, out: Path, name: str, wait=time.sleep) -> dict:
    """The receiver's picture at this shot (lead: the SENT picture must be upright in portrait and in landscape, not
    only the preview): the receiver's newest snapshot written after the shot began, after its catalog rotation, as a
    PNG next to the phone's screenshot. Evidence for a human eye; never fails a shot itself."""
    snap = getattr(receiver, 'snapshots', None)
    if not snap:
        return dict(receiver_frame='none (no receiver)')
    since = int(time.time() * 1000)
    path = None
    for _ in range(4):  # one snapshot per second while pictures decode
        wait(1)
        path = newest_snapshot(receiver.text(), RECEIVER_SOURCE, since)
        if path:
            break
    src = Path(path) if path else None
    if not src or not src.exists() or src.parent.resolve() != Path(snap).resolve():
        return dict(receiver_frame='none (no receiver snapshot since the shot)')
    # The raw snapshot too (one 640x360 frame, ~346 KB): the receiver deletes all but its newest 30.
    shutil.copyfile(src, out / f'{name}-receiver.y4m')
    png = out / f'{name}-receiver.png'
    try:
        png.write_bytes(y4m_to_png(src.read_bytes()))
    except ValueError as exc:  # a recorded problem, never an exception that ends the leg
        return dict(receiver_frame=f'unreadable snapshot: {exc}', receiver_snapshot=f'screens/{name}-receiver.y4m')
    return dict(receiver_frame=f'screens/{png.name}', receiver_snapshot=f'screens/{name}-receiver.y4m')


def y4m_to_png(data: bytes) -> bytes:
    """Pure (lead, run 51949167076: no ffmpeg at the script tests): the first frame of a 4:2:0 Y4M as an RGB PNG,
    BT.601 limited range (the receiver's snapshot). ValueError on anything else."""
    nl = data.find(b'\n')
    if not data.startswith(b'YUV4MPEG2 ') or nl < 0:
        raise ValueError('not a Y4M stream')
    params = {t[:1]: t[1:] for t in data[10:nl].split(b' ') if t}
    try:
        w, h = int(params[b'W']), int(params[b'H'])
    except (KeyError, ValueError):
        raise ValueError('no frame size') from None
    if not params.get(b'C', b'420').startswith(b'420') or w <= 0 or h <= 0 or w % 2 or h % 2:
        raise ValueError('only even-sized 4:2:0')
    f = data.find(b'\n', nl + 1)
    if not data[nl + 1:].startswith(b'FRAME') or f < 0:
        raise ValueError('no frame')
    y0, cw = f + 1, w // 2
    u0 = y0 + w * h
    v0 = u0 + cw * (h // 2)
    if len(data) < v0 + cw * (h // 2):
        raise ValueError('frame truncated')
    clip = lambda x: 0 if x < 0 else 255 if x > 255 else x
    rows = bytearray()
    for j in range(h):
        rows.append(0)  # filter: none
        yr, cr = y0 + j * w, (j // 2) * cw
        for i in range(w):
            c = 298 * (data[yr + i] - 16)
            d, e = data[u0 + cr + i // 2] - 128, data[v0 + cr + i // 2] - 128
            rows += bytes((clip((c + 409 * e + 128) >> 8), clip((c - 100 * d - 208 * e + 128) >> 8), clip((c + 516 * d + 128) >> 8)))

    def chunk(kind: bytes, body: bytes) -> bytes:
        return struct.pack('>I', len(body)) + kind + body + struct.pack('>I', zlib.crc32(kind + body) & 0xFFFFFFFF)
    return (b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', w, h, 8, 2, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(bytes(rows), 6)) + chunk(b'IEND', b''))


def y4m_luma(data: bytes) -> tuple[int, int, bytes]:
    """Pure: (width, height, luma plane) of the first frame of a Y4M. ValueError on anything else."""
    nl = data.find(b'\n')
    if not data.startswith(b'YUV4MPEG2 ') or nl < 0:
        raise ValueError('not a Y4M stream')
    params = {t[:1]: t[1:] for t in data[10:nl].split(b' ') if t}
    try:
        w, h = int(params[b'W']), int(params[b'H'])
    except (KeyError, ValueError):
        raise ValueError('no frame size') from None
    f = data.find(b'\n', nl + 1)
    if not data[nl + 1:].startswith(b'FRAME') or f < 0 or len(data) < f + 1 + w * h:
        raise ValueError('no frame')
    return w, h, data[f + 1:f + 1 + w * h]


ORIENT_N = 24  # the comparison grid: coarse enough for a scaled, compressed picture, fine enough for this scene
PICTURE_BOX = re.compile(r'\|picture=\[(\d+),(\d+)\]\[(\d+),(\d+)\],front=(true|false)')


def _grid(get, w: int, h: int, n: int = ORIENT_N) -> list[list[float]]:
    """Mean luma of n x n cells of a w x h picture read through get(x, y)."""
    out = []
    for gy in range(n):
        row = []
        for gx in range(n):
            x0, x1 = gx * w // n, max(gx * w // n + 1, (gx + 1) * w // n)
            y0, y1 = gy * h // n, max(gy * h // n + 1, (gy + 1) * h // n)
            xs = range(x0, x1, max(1, (x1 - x0) // 4)); ys = range(y0, y1, max(1, (y1 - y0) // 4))
            vals = [get(x, y) for y in ys for x in xs]
            row.append(sum(vals) / len(vals))
        out.append(row)
    return out


def _turned(g: list[list[float]], quarter: int, mirror: bool) -> list[list[float]]:
    """[g] turned clockwise by quarter x 90 degrees, mirrored left-right first when [mirror]."""
    if mirror:
        g = [list(reversed(r)) for r in g]
    for _ in range(quarter % 4):
        g = [list(r) for r in zip(*g[::-1])]
    return g


def _ncc(a: list[list[float]], b: list[list[float]]) -> float:
    xa = [v for r in a for v in r]; xb = [v for r in b for v in r]
    ma = sum(xa) / len(xa); mb = sum(xb) / len(xb)
    da = [v - ma for v in xa]; db = [v - mb for v in xb]
    den = (sum(v * v for v in da) * sum(v * v for v in db)) ** 0.5
    return sum(x * y for x, y in zip(da, db)) / den if den else 0.0


def picture_area(luma: bytes, w: int, h: int, black: int = 24) -> tuple[int, int, int, int]:
    """Pure: the box inside a frame's black bars (columns and rows whose mean luma is under [black])."""
    col = [sum(luma[y * w + x] for y in range(0, h, 4)) / len(range(0, h, 4)) for x in range(w)]
    row = [sum(luma[y * w + x] for x in range(0, w, 4)) / len(range(0, w, 4)) for y in range(h)]
    xs = [i for i, v in enumerate(col) if v >= black] or [0, w - 1]
    ys = [i for i, v in enumerate(row) if v >= black] or [0, h - 1]
    return xs[0], ys[0], xs[-1] + 1, ys[-1] + 1


def orientation_proof(screen_png: bytes, receiver_y4m: bytes, box: tuple[int, int, int, int], front: bool) -> dict:
    """Pure (lead, run 51973343466: the front preview was upside down while the sent picture was right): the picture
    on the phone's screen against the receiver's, over all 8 orientations (4 turns, with and without a mirror). The
    expected one is the receiver's as is for the back camera and mirrored for the front; it must score best."""
    w, h, bpp, rows = cc.png_pixels(screen_png)
    x0, y0, x1, y1 = max(0, box[0]), max(0, box[1]), min(w, box[2]), min(h, box[3])
    if x1 - x0 < ORIENT_N or y1 - y0 < ORIENT_N:
        return dict(ok=False, problems=[f'the picture box {box} is not on the {w}x{h} screen'])
    shown = _grid(lambda x, y: sum(rows[y0 + y][(x0 + x) * bpp:(x0 + x) * bpp + 3]) / 3, x1 - x0, y1 - y0)
    rw, rh, luma = y4m_luma(receiver_y4m)
    # A portrait picture is sent pillarboxed in the landscape frame: compare the picture, not its black bars.
    cx0, cy0, cx1, cy1 = picture_area(luma, rw, rh)
    sent = _grid(lambda x, y: luma[(cy0 + y) * rw + cx0 + x], cx1 - cx0, cy1 - cy0)
    scores = {}
    for mirror in (False, True):
        for q in range(4):
            t = _turned(sent, q, mirror)
            scores[f"{'mirror+' if mirror else ''}{q * 90}"] = round(_ncc(t, shown), 3)
    want = 'mirror+0' if front else '0'
    best = max(scores, key=scores.get)
    out = dict(front=front, expected=want, best=best, scores=scores)
    out['problems'] = [] if best == want else [
        f"the preview is {best} against the sent picture ({scores[best]}); expected {want} ({scores[want]})"]
    out['ok'] = not out['problems']
    return out


SWITCH_LINE = re.compile(r'camera switched front=(true|false) rotation=(\d+) in (\d+) ms')
SWITCH_FAILED = re.compile(r'camera switch failed after (\d+) ms')
# The emulator's camera opens in well under a second; real phones take 0.5-1.5 s (lead), so this limit is the
# emulator's only, and the time is reported either way.
SWITCH_MAX_MS_EMULATOR = 1000


def taps_proof(app_log: str, taps: int) -> dict:
    """Pure (lead, #1070): [taps] fast taps on Switch end on one definite camera with no queue of restarts: exactly
    one switch began (one 'camera switched' or 'camera switch failed' line), the rest were refused while it ran."""
    done = SWITCH_LINE.findall(app_log); failed = SWITCH_FAILED.findall(app_log)
    out = dict(taps=taps, switched=len(done), failed=len(failed))
    out['problems'] = [] if len(done) + len(failed) == 1 else [
        f'{taps} fast taps gave {len(done)} switch(es) and {len(failed)} failure(s); one definite camera expected']
    if done:
        out['front'] = done[-1][0] == 'true'
    out['ok'] = not out['problems']
    return out


def switch_proof(before: bytes | None, after: bytes | None, seconds: dict[int, tuple[int, int]], tap_s: int,
                 app_log: str, window_s: int = 10) -> dict:
    """Pure (lead, #1070: Switch through the real button, live): the receiver's pictures before and after the tap.
    The sent size is kept, the picture changed, the picture is back within 1 s (no run of more than one second
    without video), the sound never stops (every second has audio), and the app says which side it switched to and
    the turn it sent. Upright and un-mirrored are judged by eye from the two PNGs (the emulated scene has no marker)."""
    problems = []
    out = dict(by_eye='screens/live-switch-before-receiver.png, screens/live-switch-after-receiver.png')
    try:
        bw, bh, by = y4m_luma(before or b'')
        aw, ah, ay = y4m_luma(after or b'')
        out['size_before'], out['size_after'] = f'{bw}x{bh}', f'{aw}x{ah}'
        if (bw, bh) != (aw, ah):
            problems.append(f'sent size changed {bw}x{bh} -> {aw}x{ah}')
        else:
            diff = sum(abs(x - y) for x, y in zip(by[::7], ay[::7])) / max(1, len(by[::7]))
            out['luma_diff'] = round(diff, 1)
            if diff < 6:
                problems.append(f'the picture did not change (mean luma difference {diff:.1f})')
    except ValueError as exc:
        problems.append(f'no receiver pictures to compare: {exc}')
    longest = run = 0
    silent = []
    for sec in range(tap_s, tap_s + window_s):
        v, a = seconds.get(sec, (0, 0))
        run = run + 1 if v == 0 else 0
        longest = max(longest, run)
        if a == 0:
            silent.append(sec - tap_s)
    out['longest_video_gap_s'] = longest
    if longest > 1:
        problems.append(f'no picture for {longest} s after the switch (lead: back within 1 s)')
    if silent:
        problems.append(f'sound stopped at +{silent[:5]} s after the switch')
    m = SWITCH_LINE.search(app_log)
    f = SWITCH_FAILED.search(app_log)
    if m:
        out.update(front=m[1] == 'true', sent_rotation=int(m[2]), switch_ms=int(m[3]))
        if int(m[3]) > SWITCH_MAX_MS_EMULATOR:
            problems.append(f'switch took {m[3]} ms (emulator limit {SWITCH_MAX_MS_EMULATOR} ms)')
    elif f:
        problems.append(f'the other camera could not start (fell back after {f[1]} ms)')
    else:
        problems.append('the app logged no camera switch')
    out['ok'] = not problems
    out['problems'] = problems
    return out


class Receiver:
    """moq-ingest's real receiver (examples/moq_ingest_receiver): the lease API over HTTPS and MoQ ingest on QUIC,
    both with one self-signed certificate the test pins. The app's own lease client mints every ticket."""

    def __init__(self, binary: Path | None) -> None:
        self.binary, self.proc, self.log, self.snapshots = binary, None, None, None
        self.token = secrets.token_urlsafe(24)
        self.fingerprint = ''

    def start(self, work: Path) -> None:
        self.log = work / 'receiver.log'
        env = dict(os.environ, MOQ_RECEIVER_BIND=f'[::]:{PORT + 10}', MOQ_RECEIVER_HTTP='[::1]:4445',
                   MOQ_RECEIVER_HTTPS=f'[::]:{RECEIVER_HTTPS}', MOQ_RECEIVER_HOST='10.0.2.2',
                   MOQ_RECEIVER_SOURCES=RECEIVER_SOURCE, MOQ_RECEIVER_TOKEN=self.token, MOQ_RECEIVER_SECS='3600')
        # The receiver's own decoded tile, about once a second, as the programme shows it (moq-ingest: upright,
        # fitted with bars). Receivers that predate it ignore the variable.
        self.snapshots = work / 'snapshots'
        self.snapshots.mkdir(exist_ok=True)
        env['MOQ_RECEIVER_SNAPSHOT_DIR'] = str(self.snapshots)
        if os.environ.get('MOQ_RECEIVER_LD_LIBRARY_PATH'):
            env['LD_LIBRARY_PATH'] = os.environ['MOQ_RECEIVER_LD_LIBRARY_PATH']
        self.proc = subprocess.Popen([str(self.binary)], stdout=self.log.open('w'), stderr=subprocess.STDOUT, env=env,
                                     start_new_session=True)
        for _ in range(600):
            m = re.search(r'^READY https=\S+ .*cert_sha256=([0-9a-f]{64})', self.text(), re.M)
            if m:
                self.fingerprint = m[1]
                return
            if self.proc.poll() is not None:
                raise cc.fail('receiver exited before READY')
            time.sleep(0.5)
        raise cc.fail('receiver not ready')

    def base(self) -> str:
        return f'https://10.0.2.2:{RECEIVER_HTTPS}'

    def text(self) -> str:
        return self.log.read_text() if self.log is not None and self.log.exists() else ''

    def export_log(self, logs: Path) -> None:
        text = self.text()
        if text:
            (logs / 'receiver.log').write_text(redact(text.replace(self.token, '<redacted>')))

    def stop(self) -> None:
        if self.proc is not None:
            self.proc.terminate()
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
# Device events for the background leg, (start second, label, adb shell commands). Network loss defaults to 120 s
# in CI; MOQ_BG_NET_LOSS_S=600 gives the 10-minute case (needs the longer job). The recents swipe is not scripted:
# the instrumented process has no task of its own; LiveService.onTaskRemoved does nothing and is unit-tested.
NET_LOSS_S = int(os.environ.get('MOQ_BG_NET_LOSS_S', '120'))
PATH_DEAD_S = (2, 5, 20)
# Runner firewall (GitHub-hosted runners have passwordless sudo); the emulator reaches the receiver through the host.
HOST_FW = ('__host__:iptables', '__host__:ip6tables')
# Lead (#1070): from a dead link to the live screen leaving "Sending".
STATE_CHANGE_MAX_MS = 2_000
# Lead (run 9e82f26c): the device clock was ~0.8 s behind the host's, so a fixed tolerance hid it and flattered three
# path-dead passes. The offset is MEASURED around each event (clock_offset); the tolerance is that measurement's own
# error, and an event whose error is over CLOCK_ERROR_MAX_MS is "clock not measured", a failure.
CLOCK_ERROR_MAX_MS = 100
# AckWatch.SILENT_MS (MoqPublisher.kt): the publisher cannot call a link dead before this much silence.
SILENT_MS = 1_250
# The last ack before a cut may precede the cut's start by up to one unit interval (30 fps video, 47/s audio): a
# flip earlier than SILENT_MS minus this (and minus the clock error) is a measurement fault, never a pass.
LAST_ACK_SLACK_MS = 100


def clock_offset(read_device, now=time.time, samples: int = 3) -> dict:
    """Device clock minus host clock, in ms, from [samples] reads of the device clock each between two host
    timestamps: offset = device - midpoint, error = half the round trip (the read happened somewhere inside it).
    The sample with the smallest error is kept. Device ms = host ms + offset_ms. Never raises."""
    best = None
    for _ in range(samples):
        h0 = now()
        try:
            d = read_device()
        except Exception:  # noqa: BLE001 - a failed read is no sample
            d = None
        h1 = now()
        if d is None:
            continue
        err, off = (h1 - h0) / 2 * 1000, (d - (h0 + h1) / 2) * 1000
        if best is None or err < best[1]:
            best = (off, err)
    if best is None:
        return dict(offset_ms=None, clock_error_ms=None)
    return dict(offset_ms=round(best[0]), clock_error_ms=round(best[1], 1))


def clock_problem(e: dict) -> str | None:
    """Pure: why an event's clock conversion cannot be trusted, or None."""
    if e.get('offset_ms') is None or e.get('clock_error_ms') is None:
        return f"{e['event']}: clock not measured"
    if e['clock_error_ms'] > CLOCK_ERROR_MAX_MS:
        return f"{e['event']}: clock not measured (error {e['clock_error_ms']} ms > {CLOCK_ERROR_MAX_MS} ms)"
    return None


def dev_ms(e: dict, key: str = 'unix_ms') -> int:
    """Pure: a host-clock event time converted to the device clock with that event's measured offset."""
    return int(e[key]) + int(e.get('offset_ms') or 0)


# The governor's up-hold (DeviceGovernor, 60 s) plus margin for the once-a-second facts and the hand-off.
THERMAL_TO_BATTERY_S = 80


def bg_events(net_loss_s: int = NET_LOSS_S) -> list[tuple[int, str, list[list[str]]]]:
    t, out = 20, []

    def add(gap, label, *cmds):
        nonlocal t
        out.append((t, label, [list(c) for c in cmds]))
        t += gap
    add(20, 'lock', ['input', 'keyevent', 'KEYCODE_SLEEP'])
    add(10, 'unlock', ['input', 'keyevent', 'KEYCODE_WAKEUP'], ['wm', 'dismiss-keyguard'])
    add(20, 'home', ['input', 'keyevent', 'KEYCODE_HOME'])
    # Recents swipe: remove the app's tasks the way the recents screen does (ActivityTaskManager.removeTask).
    # Open the app so it has a task in recents, then remove that task as the recents swipe does.
    add(20, 'recents-swipe', ['am', 'start', '-W', '-n', es.APP_ID + '/.link.ShellActivity'], ['__tasks__', 'remove'])
    # Activity recreation: open the shell, rotate it (config change), close it; the service owns the broadcast.
    add(20, 'activity-recreate', ['am', 'start', '-n', es.APP_ID + '/.link.ShellActivity'],
        ['settings', 'put', 'system', 'user_rotation', '1'], ['settings', 'put', 'system', 'user_rotation', '0'],
        ['input', 'keyevent', 'KEYCODE_BACK'])
    add(20, 'rotate', ['settings', 'put', 'system', 'accelerometer_rotation', '0'],
        ['settings', 'put', 'system', 'user_rotation', '1'])
    add(10, 'rotate-back', ['settings', 'put', 'system', 'user_rotation', '0'])
    add(40, 'doze', ['dumpsys', 'battery', 'unplug'], ['input', 'keyevent', 'KEYCODE_SLEEP'],
        ['dumpsys', 'deviceidle', 'force-idle'])
    add(10, 'doze-end', ['dumpsys', 'deviceidle', 'unforce'], ['dumpsys', 'battery', 'reset'],
        ['input', 'keyevent', 'KEYCODE_WAKEUP'])
    add(30, 'thermal-critical', ['cmd', 'thermalservice', 'override-status', '4'])
    # Lead (run 51983225529): heat's step is held for the governor's 60 s up-hold after the reset, so battery-12 must
    # come after the app is back at FULL, or the battery causes nothing visible. battery_proof requires FULL before.
    add(THERMAL_TO_BATTERY_S, 'thermal-reset', ['cmd', 'thermalservice', 'reset'])
    add(20, 'battery-12', ['dumpsys', 'battery', 'unplug'], ['dumpsys', 'battery', 'set', 'level', '12'])
    # Lead (#1070): battery never ends a broadcast. 5 % and 1 % unplugged keep picture and sound at the full rate
    # (the smallest size), with a warning; the app's own 5 % end is gone.
    add(20, 'battery-5', ['dumpsys', 'battery', 'unplug'], ['dumpsys', 'battery', 'set', 'level', '5'])
    add(20, 'battery-1', ['dumpsys', 'battery', 'unplug'], ['dumpsys', 'battery', 'set', 'level', '1'])
    add(10, 'battery-reset', ['dumpsys', 'battery', 'reset'])
    # Lead: battery saver really on (it throttles CPU and background work on phones); the broadcast must survive it
    # at the full rate. Saver needs the phone unplugged; the level stays above every warning.
    add(20, 'saver-on', ['dumpsys', 'battery', 'unplug'], ['dumpsys', 'battery', 'set', 'level', '50'],
        ['cmd', 'power', 'set-mode', '1'])
    add(10, 'saver-off', ['cmd', 'power', 'set-mode', '0'], ['dumpsys', 'battery', 'reset'])
    # Not a check of ours (lead): the live path has no low-storage logic and the ISO reads the real free bytes, so
    # 'force-low' only shows live goes on. A real full-disk test belongs to the high-resolution ISO work.
    add(20, 'low-storage', ['cmd', 'devicestoragemonitor', 'force-low'])
    add(10, 'storage-reset', ['cmd', 'devicestoragemonitor', 'reset'])
    out.append((t, 'call', [['__emu__', 'gsm', 'call', '5551234']]))
    t += 20
    out.append((t, 'call-end', [['__emu__', 'gsm', 'cancel', '5551234']]))
    t += 20
    # A dead path while Android still reports the network up (lead): the runner drops the receiver's QUIC packets.
    # 2 s (a cell handover: the same connection must carry on, no switch), 5 s and 20 s. The live screen must
    # leave "Sending" within 2 s of each, and the receiver's outage is reported per cut.
    for secs in PATH_DEAD_S:
        add(secs, f'path-dead-{secs}', *([c, '-I', 'INPUT', '-p', 'udp', '--dport', str(PORT + 10), '-j', 'DROP'] for c in HOST_FW))
        add(30, f'path-restored-{secs}', *([c, '-D', 'INPUT', '-p', 'udp', '--dport', str(PORT + 10), '-j', 'DROP'] for c in HOST_FW))
    add(net_loss_s, 'network-off', ['cmd', 'connectivity', 'airplane-mode', 'enable'])
    add(60, 'network-on', ['cmd', 'connectivity', 'airplane-mode', 'disable'])
    return out


def app_task_ids(listing: str) -> list[str]:
    """Task ids of the app in `am stack list` output (API 30+: `taskId=N: pkg/.Activity bounds=...`)."""
    return re.findall(rf'taskId=(\d+):\s+{re.escape(es.APP_ID)}/', listing)


def bg_seconds(events) -> int:
    return events[-1][0] + 60


def host_run(cmd: list[str]) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, timeout=30)


VIEW = re.compile(r'^INSTRUMENTATION_STATUS: moq_bg_view=unix_ms=(\d+),leg=(\w+),sending=(true|false)', re.M)


def path_cuts(output: str, events: list[dict]) -> list[dict]:
    """Per dead-path cut (lead): the publisher's cumulative stall counters on the ticks (stalls, stalls_recovered,
    switches = a new leg after 5 s of silence), from the cut's start to 15 s after the path came back. The 2 s cut must be
    ridden out on the same connection: no switch to a new leg and no redial (leg loss)."""
    ticks = []
    for m in re.finditer(r'^INSTRUMENTATION_STATUS: moq_bg_tick=.*?unix_ms=(\d+),([^\r\n]*)', output, re.M):
        kv = dict(x.split('=', 1) for x in m.group(2).split(',') if '=' in x)
        ticks.append((int(m.group(1)), {k: int(kv[k]) for k in ('stalls', 'stalls_recovered', 'switches', 'redials', 'unproven')
                                        if k in kv and kv[k].lstrip('-').isdigit()}))
    rows = []
    for e in events:
        if not e['event'].startswith('path-dead-'):
            continue
        secs = int(e['event'].rsplit('-', 1)[1])
        back = next((r for r in events if r['event'] == f'path-restored-{secs}'), None)
        # Ticks carry the device clock; the events the host's: converted with each event's measured offset.
        lo = dev_ms(e, 'started_ms' if 'started_ms' in e else 'unix_ms')
        hi = (dev_ms(back) if back else lo + secs * 1000) + 15_000
        before = next((c for t, c in reversed(ticks) if t < lo), {})
        after = next((c for t, c in reversed(ticks) if t <= hi), {})
        d = {k: after.get(k, 0) - before.get(k, 0) for k in ('stalls', 'stalls_recovered', 'switches', 'redials')}
        row = dict(cut_s=secs, **d)
        if secs <= 2:
            row['same_connection'] = d['switches'] == 0 and d['redials'] == 0
        if any('unproven' in c for _, c in ticks):
            row['unproven'] = after.get('unproven', 0) - before.get('unproven', 0)
        rows.append(row)
    return rows


def unproven_outside_cuts(output: str, events: list[dict]) -> int | None:
    """Lead (on 7bb6e246): steps where peer packets arrived but the RTT did not move, outside the dead-path windows
    (cut start to 15 s after restore): the RTT rule's false-alarm risk on a working link. None when not reported."""
    last = [int(m.group(1)) for m in re.finditer(r'^INSTRUMENTATION_STATUS: moq_bg_tick=[^\r\n]*?,unproven=(\d+)', output, re.M)]
    if not last:
        return None
    return max(last) - sum(r.get('unproven', 0) for r in path_cuts(output, events))


def state_changes(output: str, events: list[dict]) -> list[dict]:
    """For each link-killing event, ms from the event's start to the first view that is not "Sending". Views carry
    the device clock and events the host's: each event is converted with the offset measured around it, and the
    tolerance is that measurement's error (lead, run 9e82f26c). ok needs it within STATE_CHANGE_MAX_MS, a measured
    clock, and, for a dead path, no flip before the publisher could have seen SILENT_MS of silence (a measurement
    fault, never a pass)."""
    views = [(int(m.group(1)), m.group(2), m.group(3) == 'true') for m in VIEW.finditer(output)]
    rows = []
    for i, e in enumerate(events):
        if e['event'] != 'network-off' and not e['event'].startswith('path-dead-'):
            continue
        bad_clock = clock_problem(e)
        if bad_clock:
            rows.append(dict(event=e['event'], ok=False, why=bad_clock, ms=None))
            continue
        err = e['clock_error_ms']
        at = dev_ms(e, 'started_ms' if 'started_ms' in e else 'unix_ms')
        # A flip within the measured error before the event counts as immediate (0 ms); earlier, it is not the event's.
        lo = at - err
        before = [v for v in views if v[0] <= lo]
        was_sending = bool(before) and before[-1][2]
        after = next((v for v in views if v[0] > lo and not v[2]), None)
        # Lead, run 51949868154: path-dead-2 was "left Sending after 33370 ms", a flip from the NEXT cut. A flip after
        # this cut's own path-restored is not this cut's: it never left Sending during the cut.
        nxt = next((x for x in events[i + 1:] if x['event'] == 'path-restored-' + e['event'][len('path-dead-'):]),
                   None) if e['event'].startswith('path-dead-') else None
        if after and nxt and 'unix_ms' in nxt and not clock_problem(nxt):
            end = dev_ms(nxt, 'started_ms' if 'started_ms' in nxt else 'unix_ms') + nxt['clock_error_ms']
            if after[0] > end:
                rows.append(dict(event=e['event'], was_sending=was_sending, ms=None, to=None, ok=False,
                                 offset_ms=e['offset_ms'], clock_error_ms=err,
                                 why='never left Sending during the cut (the next flip came after path-restored)'))
                continue
        ms = max(0, after[0] - at) if after else None
        row = dict(event=e['event'], was_sending=was_sending, ms=ms, to=after[1] if after else None,
                   ms_after_applied=max(0, after[0] - dev_ms(e, 'applied_ms')) if after and 'applied_ms' in e else None,
                   offset_ms=e['offset_ms'], clock_error_ms=err,
                   ok=was_sending and ms is not None and ms <= STATE_CHANGE_MAX_MS)
        floor = SILENT_MS - LAST_ACK_SLACK_MS - err
        if e['event'].startswith('path-dead-') and ms is not None and ms < floor:
            row.update(ok=False, why=f'measurement fault: {ms} ms is under the {floor:.0f} ms the publisher needs '
                                     f'to see a dead link (SILENT_MS {SILENT_MS})')
        rows.append(row)
    return rows


EVENT_SLACK_S = 5


def bg_verdict(output: str, events, net_loss_s: int) -> dict:
    """Per-second sender ticks: media must flow in every second outside the network loss and 30 s after it."""
    ticks = {}
    for m in re.finditer(r'^INSTRUMENTATION_STATUS: moq_bg_tick=t=(-?\d+),(?:unix_ms=\d+,)?video=(\d+),audio=(\d+),leases=(-?\d+)', output, re.M):
        ticks[int(m.group(1))] = (int(m.group(2)), int(m.group(3)))
    if not ticks:
        raise cc.fail('background leg reported no ticks')
    off = next(t for t, label, _ in events if label == 'network-off')
    # Event t is the runner's schedule from the worker start; tick t is the test's own count from its start, which
    # runs ahead of it by the instrumentation start-up (run 51873903508: silent [348, 349] for path-dead-2 scheduled
    # at 350). The deliberate cuts are exempted from EVENT_SLACK_S before their scheduled time.
    allowed = set(range(off - EVENT_SLACK_S, off + net_loss_s + 30))
    for t, label, _ in events:
        if label.startswith('path-dead-'):
            allowed |= set(range(t - EVENT_SLACK_S, t + int(label.rsplit('-', 1)[1]) + 30))
    first = min(t for t, (v, _) in ticks.items() if v > 0) if any(v for v, _ in ticks.values()) else None
    if first is None or first > 15:
        raise cc.fail('background leg never started sending')
    silent = sorted(t for t, (v, a) in ticks.items() if t >= first and t not in allowed and (v == 0 or a == 0))
    by_event = {label: sum(ticks.get(s, (0, 0))[0] for s in range(t, t + 10)) for t, label, _ in events}
    return dict(seconds=len(ticks), silent_seconds=silent, video_in_10s_after=by_event,
                recovered=any(ticks.get(s, (0, 0))[0] > 0 for s in range(off + net_loss_s, off + net_loss_s + 30)))


# Probe and real-ingest receiver lines (moq-ingest d20f5fac adds source=<id> after unix_ms).
RECV_SECOND = re.compile(r'^RECV-SECOND unix_ms=(\d+)(?: source=(\S+))? session=(\d+) video=(\d+) audio=(\d+)', re.M)


RECV_SKIPS = re.compile(r'^RECV-SECOND unix_ms=(\d+)(?: source=\S+)? session=(\d+) .*?video_groups_skipped=(\d+) '
                        r'video_units_skipped=(\d+) audio_groups_skipped=(\d+) audio_units_skipped=(\d+)', re.M)
DELIVERY_MIN = 0.995


# Seconds at the two ends (sent before the receiver's first media, or after its last line) left out of the ratio.
# More than this is an outage at the start or the stop, not a part second: audio delivery then fails.
DELIVERY_EDGE_MAX_S = 4


def delivery(output: str, receiver_text: str, events: list[dict], net_loss_s: int, offset_ms: int = 0) -> dict:
    """Units sent on the phone vs units received at the receiver, for the whole session outside the deliberate network
    cut (from network-off to network-on + 30 s), matched by device wall-clock second, never from expected rates.
    Received is decoded at the receiver: delivery, not what a listener heard. Skip counters (cumulative per receiver
    session, moq-ingest 406facf2) say whether a shortfall was skipped as too late or never arrived."""
    sent: dict[int, list[int]] = {}
    unconfirmed = [0, 0]
    for m in re.finditer(r'^INSTRUMENTATION_STATUS: moq_bg_tick=.*?unix_ms=(\d+),.*?video=(\d+),audio=(\d+)([^\r\n]*)', output, re.M):
        uv = re.search(r'unconfirmed_video=(\d+)', m.group(4)); ua = re.search(r'unconfirmed_audio=(\d+)', m.group(4))
        # Units written into a connection that was not acknowledging count as SENT for the ratio (lead: the
        # criterion must not hide them) and are reported on their own.
        v, a = int(uv.group(1)) if uv else 0, int(ua.group(1)) if ua else 0
        # The sender's second in the HOST clock, the receiver's and the events' clock ([offset_ms] measured).
        sent[(int(m.group(1)) - offset_ms) // 1000] = [int(m.group(2)) + v, int(m.group(3)) + a, v, a]
    recv = receiver_seconds(receiver_text)
    off = next((e['unix_ms'] // 1000 for e in events if e['event'] == 'network-off'), None)
    on = next((e['unix_ms'] // 1000 for e in events if e['event'] == 'network-on'), None)
    cut = set(range(off, (on if on is not None else off + net_loss_s) + 30)) if off is not None else set()
    for e in events:
        if e['event'].startswith('path-dead-'):
            secs = int(e['event'].rsplit('-', 1)[1])
            back = next((r['unix_ms'] // 1000 for r in events if r['event'] == f'path-restored-{secs}'), None)
            start = e['unix_ms'] // 1000
            cut |= set(range(start, (back if back is not None else start + secs) + 30))
    if not sent or not recv:
        return dict(judged=False, why='no per-second sender unix_ms ticks or no receiver lines')
    lo, hi = min(sent), max(sent)
    # Run 51940751639 (73 audio short, 99.59 %): the shortfall was all at the two ends, none at a cut. 25 units went
    # out in the second before the receiver counted any media, and 46 in the last second, after the receiver's last
    # RECV-SECOND line (its session closed at the stop without a line for that part second). Those seconds have
    # nothing at the receiver to compare with: judged from the receiver's first media second to its last line, and
    # the ends reported on their own, never hidden.
    # Only this leg's window: the receiver's log also holds the other legs' sessions.
    first_media = min((t for t, (rv0, ra0) in recv.items() if lo <= t <= hi and (rv0 or ra0)), default=lo)
    last_line = max((t for t in recv if lo <= t <= hi), default=hi)
    edge = [t for t in range(lo, hi + 1) if (t < first_media or t > last_line) and t not in cut]
    secs = [t for t in range(max(lo, first_media), min(hi, last_line) + 1) if t not in cut]
    # The sender's second t is the unit's send time; one second of transport slack each side.
    sv = sum(sent.get(t, [0, 0])[0] for t in secs); sa = sum(sent.get(t, [0, 0])[1] for t in secs)
    unconfirmed = [sum(v[2] for v in sent.values() if len(v) > 2), sum(v[3] for v in sent.values() if len(v) > 2)]
    unconfirmed_outside = sum(sent.get(t, [0, 0, 0, 0])[3] if len(sent.get(t, [])) > 2 else 0 for t in secs)
    rv = sum(recv.get(t, (0, 0))[0] for t in secs)
    ra = sum(recv.get(t, (0, 0))[1] for t in secs)
    skips = {}
    for m in RECV_SKIPS.finditer(receiver_text):
        skips[m.group(2)] = dict(video_groups=int(m.group(3)), video_units=int(m.group(4)),
                                 audio_groups=int(m.group(5)), audio_units=int(m.group(6)))
    total = {k: sum(v[k] for v in skips.values()) for k in ('video_groups', 'video_units', 'audio_groups', 'audio_units')}
    audio = ra / sa if sa else 0.0
    return dict(judged=True, seconds=len(secs), audio_sent=sa, audio_received=ra, audio_ratio=round(audio, 4),
                video_sent=sv, video_received=rv, video_ratio=round(rv / sv, 4) if sv else None,
                skipped=total, sessions=len(skips), audio_ok=audio >= DELIVERY_MIN and len(edge) <= DELIVERY_EDGE_MAX_S,
                unconfirmed_video=unconfirmed[0], unconfirmed_audio=unconfirmed[1],
                unconfirmed_audio_outside_cut=unconfirmed_outside,
                edge_seconds=len(edge), edge_audio_sent=sum(sent.get(t, [0, 0])[1] for t in edge),
                edge_video_sent=sum(sent.get(t, [0, 0])[0] for t in edge))


def median_offset(events: list[dict]) -> int:
    """Pure: the median measured offset over a leg's events (0 when none was measured; that is failed elsewhere)."""
    offs = sorted(e['offset_ms'] for e in events if e.get('offset_ms') is not None)
    return offs[len(offs) // 2] if offs else 0


class ReceiverSeconds(dict):
    """Bucket totals plus the original wall clocks and counts, grouped by (source, session)."""
    def __init__(self):
        super().__init__()
        self.sessions: dict[tuple[str | None, str], list[tuple[int, int, int]]] = {}


def receiver_seconds(probe_text: str) -> ReceiverSeconds:
    """Receiver-side media per wall-clock second (summed over sessions), from the probe's RECV-SECOND lines."""
    out = ReceiverSeconds()
    for m in RECV_SECOND.finditer(probe_text):
        stamp, source, session, video, audio = m.groups()
        ms, video, audio = int(stamp), int(video), int(audio)
        out.sessions.setdefault((source, session), []).append((ms, video, audio))
        sec = ms // 1000
        v, a = out.get(sec, (0, 0))
        out[sec] = (v + video, a + audio)
    return out


def receiver_jitter(seconds: dict[int, tuple[int, int]], fps: int = 30) -> dict[int, int]:
    """An omitted label is not silence if adjacent same-session rows span at most 1.25 s and carry that media.

    Return the omitted label and the elapsed milliseconds charged to the following row. Never move counts,
    bridge an explicit bucket, or infer continuity from two different sources or sessions.
    """
    if not isinstance(seconds, ReceiverSeconds):
        return {}
    jitter = {}
    for rows in seconds.sessions.values():
        for (before, v0, a0), (after, v1, a1) in zip(rows, rows[1:]):
            gap = after - before
            missing = before // 1000 + 1
            if (after // 1000 == missing + 1 and missing not in seconds and 1000 < gap <= 1250
                    and v0 > 0 and a0 > 0 and v1 >= round(fps * gap / 1000) - 1
                    and a1 >= round(AUDIO_NOMINAL * gap / 1000) - 1):
                jitter[missing] = max(gap, jitter.get(missing, 0))
    return jitter


def event_gaps(seconds: dict[int, tuple[int, int]], events: list[dict], window_s: int = 60) -> list[dict]:
    """For each device event (with unix_ms): the longest run of seconds without video or without audio at the
    receiver within [event, next event or +window), and the seconds until both flowed again."""
    rows = []
    jitter = receiver_jitter(seconds)
    for i, ev in enumerate(events):
        start = ev['unix_ms'] // 1000
        end = events[i + 1]['unix_ms'] // 1000 if i + 1 < len(events) else start + window_s
        end = max(end, start + 1)
        longest = run = 0
        recover = None
        for sec in range(start, end):
            if sec in jitter:
                continue  # no new evidence of recovery at this label; the adjacent real rows carry it
            v, a = seconds.get(sec, (0, 0))
            if v == 0 or a == 0:
                run += 1; longest = max(longest, run)
            else:
                if recover is None and run > 0:
                    recover = sec - start
                run = 0
        # The next cut can start exactly at the recovery deadline. Count positive boundary evidence for
        # recovery only, not as another full rate bucket in this event.
        if (run == end - start == RECV_RECOVER_S and (ev['event'] == 'network-on' or ev['event'].startswith('path-restored-'))
                and min(seconds.get(end, (0, 0))) > 0):
            recover, run = end - start, 0
        rows.append(dict(event=ev['event'], longest_gap_s=longest, recovered_after_s=recover if longest else 0,
                         still_silent_at_end=run > 0, **event_rates(seconds, start, end, jitter)))
    return rows


AUDIO_NOMINAL = 48_000 / 1024  # AAC frames a second at 48 kHz


def event_rates(seconds: dict[int, tuple[int, int]], start: int, end: int, jitter=None) -> dict:
    """Stutter, not only silence: seconds below 80 % of the nominal rate in [start, end). Nominal video is the median
    of the 10 s before the event; audio is fixed at 48000/1024 a second. The rate itself is judged by require_full_rate."""
    if jitter is None:
        jitter = receiver_jitter(seconds)
    before = sorted(seconds.get(s, (0, 0))[0] for s in range(start - 10, start) if s not in jitter)
    video_nominal = before[len(before) // 2] if before else 0
    low = []
    for sec in range(start, end):
        if sec in jitter:
            continue
        v, a = seconds.get(sec, (0, 0))
        if (video_nominal and v < 0.8 * video_nominal) or a < 0.8 * AUDIO_NOMINAL:
            low.append((sec - start, v, a))
    worst = min(((sec - start,) + seconds.get(sec, (0, 0)) for sec in range(start, end) if sec not in jitter),
                key=lambda x: min(x[1] / video_nominal if video_nominal else 1, x[2] / AUDIO_NOMINAL), default=None)
    return dict(video_nominal=video_nominal,
                video_low_s=sum(1 for _, v, _ in low if video_nominal and v < 0.8 * video_nominal),
                audio_low_s=sum(1 for _, _, a in low if a < 0.8 * AUDIO_NOMINAL),
                worst=dict(at_s=worst[0], video=worst[1], audio=worst[2]) if worst else None,
                steady_after_s=(low[-1][0] + 1) if low else 0)


def instrument_args(mode: str, fingerprint: str, tickets: list[str], receiver: 'Receiver | None' = None,
                    play_fingerprint: str = '') -> list[str]:
    """`am instrument` arguments. No empty value is ever passed: adb shell joins arguments into one command line, so
    an empty `-e moqTickets ''` loses its value and shifts the component name (the publish run printed am usage)."""
    # One method per run, so "OK (1 test)" is that leg's own result (run bb9a7505: the play leg passed, but the class
    # run also counted the skipped publish test as "OK (2 tests)").
    # Run 51940751639: the background leg named the whole class, so the combined test (assumption-skipped) also
    # counted and the leg ended "OK (2 tests)" with nothing wrong. Every leg names its one method.
    test = leg_test(mode)
    args = ['am', 'instrument', '-w', '-r', '-e', 'class', test,
            '-e', 'moqProbe', 'ci-avd',
            '-e', 'moqMode', mode, '-e', 'moqPort', str(PORT), '-e', 'moqFingerprint', fingerprint]
    if tickets:
        args += ['-e', 'moqTickets', ','.join(tickets)]
    if mode == 'background':
        args += ['-e', 'moqSeconds', str(bg_seconds(bg_events()))]
    if mode == 'combined':
        args += ['-e', 'moqSeconds', str(COMBINED_S)]
        # The return plays the PROBE (its own certificate), the send goes to the receiver (run 51862616491: the
        # return was pinned to the receiver's certificate only, so it never connected).
        if play_fingerprint:
            args += ['-e', 'moqPlayFingerprint', play_fingerprint]
    if receiver is not None:
        args += ['-e', 'moqReceiver', receiver.base(), '-e', 'moqSource', RECEIVER_SOURCE, '-e', 'moqToken', receiver.token]
    args.append(f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner')
    if any(a == '' or any(c.isspace() for c in a) for a in args):
        raise cc.fail('instrumentation argument would be split or lost by the device shell')
    return args


def instrument(device: cs.OwnedDevice, mode: str, fingerprint: str, tickets: list[str], receiver=None,
               play_fingerprint: str = '') -> str:
    # Each query is a single-use ticket; no ticket is ever logged by this script.
    # The background leg runs for its whole event script; the others finish within minutes.
    # play: three variants, the 3 s check and the 60 s steady window.
    timeout = (bg_seconds(bg_events()) + 240 if mode == 'background' else RENEW_TIMEOUT_S if mode == 'renew'
               else COMBINED_S + 240 if mode == 'combined' else 300)
    return device.shell(*instrument_args(mode, fingerprint, tickets, receiver, play_fingerprint), timeout=timeout)


class Probe:
    """The probe process for one run. Started only once the device is booted and installed: the engine clamps a
    subscribe lease to 60 s whatever MOQ_INTEROP_SECS says, so tickets minted before a 2-minute boot are dead."""

    def __init__(self) -> None:
        self.proc: subprocess.Popen | None = None
        self.log: Path | None = None

    def start(self, binary: Path, work: Path, h264: Path, aac: Path) -> tuple[str, list[str]]:
        self.proc, fingerprint, tickets, self.log = start_probe(binary, work, h264, aac)
        return fingerprint, tickets

    def text(self) -> str:
        return self.log.read_text() if self.log is not None and self.log.exists() else ''

    def stop(self) -> None:
        if self.proc is None:
            return
        self.proc.terminate()
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            self.proc.kill()


def kill_and_check_resume_offer(device, fingerprint: str, sleep=time.sleep, receiver=None, clock=time.monotonic) -> dict:
    """A system kill while live cannot be survived on Android 14+ (no camera or mic from the background), so the user
    must be told at once: "Broadcast interrupted, open Conspect". Run on a NORMAL app process (the debug-only
    LiveLabActivity, no instrumentation: an instrumented process's death force-stops the package). Per round: go
    live, kill, time each poster separately from its LiveAlert line (watchdog, sticky-restart, app-start), record the
    ActivityManager lines and whether :watchdog survived the kill, then tap the notification in the shade.
    Both fresh and aged alerts must show that the broadcast ended, clear its intent, and leave publishing stopped."""
    if receiver is None:
        return {'skipped': 'needs the real receiver (the lab publishes through engine leases)'}
    rounds = {}
    for mode, kill in (('sigkill', 'sigkill'), ('lmk', 'lmk'), ('late-tap', 'sigkill')):
        rounds[mode] = lab_round(device, fingerprint, receiver, mode, kill, sleep, clock)
        if not rounds[mode]['live_before_kill']:
            # Never went live: every later round would fail the same way and prove nothing. Stop here with the state.
            rounds[mode]['aborted'] = 'never went live; later rounds skipped'
            break
    return rounds


LAB = es.APP_ID + '/.live.lab.LiveLabActivity'
SHELL = es.APP_ID + '/.link.ShellActivity'
RESUME_ACTION = 'studio.conspect.cast.tv.live.RESUME'


LIVE_ACTIVITY = es.APP_ID + '/.live.ui.LiveActivity'
CRASH = re.compile(r'(keeps stopping|isn.t responding|has stopped|Application Not Responding|mCurrentFocus=Window\{[^}]*Application Error)', re.I)


def resumed_activity(sh) -> str:
    """`pkg/.Activity` of the resumed activity, or ''. API 29+ prints topResumedActivity; older mResumedActivity."""
    text = sh('dumpsys', 'activity', 'activities')
    m = re.search(r'(?:topResumedActivity|mResumedActivity|ResumedActivity)[:=][^\n]*?\s([\w.]+/[\w.$]+)', text)
    return m.group(1) if m else ''


def screen_state(sh, expect: str | None, pid_at_launch: str | None) -> dict:
    """Pure over the shell: what is on screen, judged. FAILED when a crash/ANR dialog has focus, the resumed activity
    is not [expect] (when given), or the app's pid changed since launch (a crash restarted it)."""
    # Run 51890651300: `dumpsys window windows` printed no mCurrentFocus on API 35, so a "keeps stopping" dialog over
    # the live screen passed. `dumpsys window` carries it; the dialog's own words come from the UI hierarchy.
    focus = sh('dumpsys', 'window') + '\n' + sh('dumpsys', 'window', 'windows')
    focused = next((l.strip() for l in focus.splitlines() if 'mCurrentFocus' in l), '')
    raw = ''
    for _ in range(2):  # one retry, should a window busy for a moment answer "could not get idle state" (never seen yet)
        raw = ui_dump(sh)
        if ui_tree(raw):
            break
    ui = ui_tree(raw)
    resumed = resumed_activity(sh)
    pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
    why = []
    # Lead (run 51926574209): the same dump feeds the crash check, so without a tree the dialog's words go unseen.
    if not ui:
        why.append('no UI dump: ' + ui_dump_failure(raw))
    if crash_on_screen(focused, ui):
        why.append('crash or ANR dialog has focus')
    if expect and resumed != expect:
        why.append(f'resumed activity is {resumed or "none"}, not {expect}')
    if pid_at_launch and pid != pid_at_launch:
        why.append(f'app pid changed ({pid_at_launch} -> {pid or "none"})')
    return dict(state='FAILED' if why else 'OK', why=why, resumed=resumed, pid=pid, focus=focused[-160:],
                ui_nodes=ui_nodes(ui), ui_raw=raw)


UI_DUMP_PATH = '/data/local/tmp/conspect-moq-probe-ui.xml'


def ui_dump(sh) -> str:
    """The current UI tree as uiautomator wrote it, or the failure text. Lead (run 51926574209): `uiautomator dump
    /dev/tty` wrote the XML to a terminal our adb shell does not have; every dump held only "UI hierchary dumped to:
    /dev/tty", so the crash check never saw a tree in any run. As ci_capture does: dump to a file and read it back.
    The file (unique to this harness) is removed first, so a failed dump can never return the previous screen's
    tree. Never raises."""
    try:
        sh('rm', '-f', UI_DUMP_PATH)
        said = sh('uiautomator', 'dump', UI_DUMP_PATH)
        xml = sh('cat', UI_DUMP_PATH)
    except Exception as exc:  # noqa: BLE001 - recorded as the failure text
        return f'ERROR: {type(exc).__name__}'
    if ui_tree(xml):
        return xml
    return f'uiautomator said: {said.strip()[:160]!r}; file: ' + (repr(xml.strip()[:80]) if xml.strip() else 'empty')


def ui_dump_failure(raw: str) -> str:
    """Pure: why [raw] holds no tree, in words: the window never went idle, an empty file, or what came back."""
    if 'could not get idle state' in raw:
        return 'could not get idle state (the window kept changing)'
    if raw.endswith('file: empty') or not raw.strip():
        return 'the dump file was empty'
    return raw.strip().splitlines()[-1][:200] if raw.strip() else 'empty'


def ui_nodes(ui: str) -> int:
    """Pure: the number of nodes in a tree (evidence that a dump really held the screen)."""
    return ui.count('<node ')


def ui_tree(raw: str) -> str:
    """Pure: the <hierarchy> XML in a dump's text, or '' when there is none ("ERROR: could not get idle state.", the
    tty-only "UI hierchary dumped to: ..." line, an exception, or nothing)."""
    m = re.search(r'<\?xml.*?</hierarchy>|<hierarchy.*?</hierarchy>', raw, re.S)
    return m.group(0) if m else ''


def spoken_controls(ui: str, labels: list[str]) -> list[str]:
    """Pure: the controls a TalkBack user cannot reach (no node whose content-desc starts with the label), from a
    uiautomator tree. Lead (run 775f24d0): proves a person who cannot see the screen can still stop a broadcast."""
    descs = re.findall(r'content-desc="([^"]*)"', ui)
    return [f'control {l!r} is not in the accessibility tree' for l in labels if not any(d.startswith(l) for d in descs)]


BOUNDS = re.compile(r'\[(\d+),(\d+)\]\[(\d+),(\d+)\]')


CONTROL_BOX = re.compile(r'^\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\](clipped)?(?:,dp=([\d.]+))?(,short)?$')
LABEL_FLOOR_DP = 13.0


def controls_line(log: str) -> str:
    """The live screen's last `LiveScreen: controls ...` line (debug builds), or ''. The app logs its own boxes and
    whether a label is cut off, which a UI dump cannot say."""
    lines = [l.split('controls ', 1)[1] for l in log.splitlines() if 'LiveScreen' in l and 'controls ' in l]
    return lines[-1].strip() if lines else ''


def display_size(sh) -> tuple[int, int] | None:
    """The display's current size in px as rotated (`dumpsys window displays` cur=WxH), or None."""
    m = re.search(r'\bcur=(\d+)x(\d+)', sh('dumpsys', 'window', 'displays'))
    return (int(m.group(1)), int(m.group(2))) if m else None


def controls_layout(line: str, labels: list[str], density: int, pid: str | None = None,
                    display: tuple[int, int] | None = None) -> dict:
    """Pure, from the app's controls line (pid=..|disp=WxH|win=[x0,y0][x1,y1]|<label>=[x0,y0][x1,y1][clipped][,dp=N]
    [,short]|...). Fails a line from another process or another display size/rotation ("stale controls line": the
    app logs only on change), a label shown twice (labels are the keys), and, for every control the state line
    names: under 48 dp, outside the window, overlapping another, a label cut off, or label text under
    LABEL_FLOOR_DP (lead: never smaller than the 13 sp default)."""
    win = None
    head: dict[str, str] = {}
    boxes, clipped, sizes, short, seen = {}, set(), {}, set(), []
    for part in line.split('|'):
        k, _, v = part.partition('=')
        if k in ('pid', 'disp'):
            head[k] = v
            continue
        m = CONTROL_BOX.match(v)
        if not m:
            continue
        box = tuple(map(int, m.groups()[:4]))
        if k == 'win':
            win = box
            continue
        seen.append(k)
        if k in labels and k not in boxes:
            boxes[k] = box
            if m.group(5):
                clipped.add(k)
            if m.group(6):
                sizes[k] = float(m.group(6))
            if m.group(7):
                short.add(k)
    if not line:
        return dict(boxes={}, problems=['no controls line from the screen'])
    bad = []
    if pid and head.get('pid') != str(pid).strip():
        bad.append(f"stale controls line (pid {head.get('pid')} is not the app's {pid})")
    if display and head.get('disp') != f'{display[0]}x{display[1]}':
        bad.append(f"stale controls line (display {head.get('disp')} is not {display[0]}x{display[1]})")
    for d in sorted({x for x in seen if seen.count(x) > 1}):
        bad.append(f'label {d!r} is shown on more than one control')
    min_px = 48 * density / 160
    for label in labels:
        if label not in boxes:
            bad.append(f'control {label!r} not on screen')
    for label, (x0, y0, x1, y1) in boxes.items():
        if x1 - x0 + 1 < min_px or y1 - y0 + 1 < min_px:
            bad.append(f'control {label!r} is {x1 - x0}x{y1 - y0} px, under 48 dp ({min_px:.0f} px)')
        if win and (x0 < win[0] or y0 < win[1] or x1 > win[2] or y1 > win[3]):
            bad.append(f'control {label!r} is outside the window')
        if label in clipped:
            bad.append(f'label {label!r} is cut off')
        if label in sizes and sizes[label] < LABEL_FLOOR_DP - 0.05:
            bad.append(f'label {label!r} is {sizes[label]} dp, under {LABEL_FLOOR_DP:g} dp')
    items = list(boxes.items())
    for i, (a, (ax0, ay0, ax1, ay1)) in enumerate(items):
        for b, (bx0, by0, bx1, by1) in items[i + 1:]:
            if min(ax1, bx1) > max(ax0, bx0) and min(ay1, by1) > max(ay0, by0):
                bad.append(f'controls {a!r} and {b!r} overlap')
    return dict(boxes={k: list(v) for k, v in boxes.items()}, label_dp=sizes, short=sorted(short), problems=bad)


def device_density(sh) -> int:
    """The density in effect (an override from `wm density` wins)."""
    out = sh('wm', 'density')
    m = re.search(r'Override density: (\d+)', out) or re.search(r'Physical density: (\d+)', out)
    return int(m.group(1)) if m else 160


def crash_on_screen(focused: str, ui: str) -> bool:
    """Pure: a crash or ANR dialog is up, from the focused window line or the visible UI text ("keeps stopping",
    "isn't responding")."""
    if CRASH.search(focused) or 'Application Error' in focused or 'Not Responding' in focused:
        return True
    return bool(re.search(r'text="[^"]*(keeps stopping|isn.t responding|has stopped)', ui, re.I))


def away_alert_shown(notifications: str) -> bool:
    """Pure: the app's "you left the app" style event notification (id 1072) is posted (dumpsys notification)."""
    return bool(re.search(r'NotificationRecord\([^)]*pkg=' + re.escape(es.APP_ID) + r'[^)]*id=1072\b', notifications))


def app_pids(log: str) -> set[int]:
    """Pure: our process ids in a logcat dump: ActivityManager's 'Start proc N:<app>' and the pid of every line from
    one of our own tags (the threadtime/epoch columns: time, pid, tid, level, tag)."""
    pids = {int(m[1]) for m in re.finditer(r'Start proc (\d+):' + re.escape(es.APP_ID) + r'[/:\s]', log)}
    pids |= {int(m[1]) for m in re.finditer(r'^\s*[\d.:\- ]*?\s(\d+)\s+\d+\s+[VDIWEF]\s+(?:Live\w*|RigIso|MoqProbe|IsoClipProbe)\s*:',
                                             log, re.M)}
    return pids


def _is_app_name(name: str) -> bool:
    """A process name that is ours, whole or as the kernel's 15-character tail."""
    base = name.split(':')[0]
    return base == es.APP_ID or (len(base) >= 15 and es.APP_ID.endswith(base))


def fatal_lines(log: str, foreign: list[str] | None = None) -> list[str]:
    """FATAL EXCEPTION blocks (first lines) and ANRs from a logcat dump, redacted and bounded. Attributed by process
    (lead, run 51862616491: SystemUI's own flipendo crash is Google's): a block whose "Process:" line names another
    package goes to [foreign] (reported, never failing); ours, or one without a Process line, is returned."""
    out = []
    lines = log.splitlines()
    ours = app_pids(log)
    for i, l in enumerate(lines):
        # A native crash (lead, run 51959080246: SIGSEGV with crash_dump64 and no Java trace): libc's "Fatal signal"
        # names our process; the DEBUG tombstone header follows. Named as such, never a plain FATAL EXCEPTION.
        # libc: "Fatal signal 11 (SIGSEGV), code 1 (...), fault addr 0x0 in tid 19601 (live-camera), pid 18688 (studio...)".
        native = re.search(r'Fatal signal \d+ \((SIG\w+)\)', l)
        if native:
            # The kernel's comm name is cut to its last 15 characters ("onspect.cast.tv"; lead, run 51969933772,
            # where that made our own SIGSEGV 'foreign'): attribute by pid first, the name only as a fallback.
            proc = re.search(r'pid (\d+) \(([^)]*)\)', l)
            mine = proc is None or int(proc[1]) in ours or _is_app_name(proc[2])
            if not mine:
                if foreign is not None:
                    foreign.append(f'{proc[2]}: native {native[1]}')
                continue
            thread = re.search(r'in tid \d+ \(([^)]*)\)', l)
            frames = [redact(x)[-200:] for x in lines[i + 1:i + 80] if re.search(r'#\d\d pc |Abort message', x)][:12]
            out += [f"NATIVE CRASH {native[1]} on thread {thread[1] if thread else '?'}"] + ['  native: ' + f for f in frames]
            if not frames:
                # crash_dump could not read the process (run 51969933772: "failed to get process threads"): no
                # DEBUG block, no tombstone. Said in the verdict, so a missing backtrace is never mistaken for none.
                why = next((redact(x.split(': ', 1)[-1])[-160:] for x in lines[i + 1:i + 20]
                            if re.search(r'crash_dump\w*\s*:|DEBUG\s*:', x) and re.search(r'fail', x)), None)
                out.append('  native: no backtrace (crash_dump wrote none' + (f': {why})' if why else ')'))
            continue
        if 'FATAL EXCEPTION' in l or 'ANR in ' + es.APP_ID in l:
            block = [redact(x)[-240:] for x in lines[i:i + 6]]
            proc = next((re.search(r'Process: ([\w.:]+)', x)[1] for x in lines[i:i + 3] if re.search(r'Process: ([\w.:]+)', x)), None)
            if proc and proc.split(':')[0] != es.APP_ID:
                if foreign is not None:
                    foreign.append(f'{proc}: ' + (block[2] if len(block) > 2 else block[0]))
                continue
            out += block
    return out[:60]


INTERRUPTED_TITLE = r'Broadcast interrupted'


def node_center(ui: str, text_re: str) -> tuple[int, int] | None:
    """Pure: the centre of the first node whose text or content-desc matches [text_re], from a UI tree."""
    for m in re.finditer(r'<node\b[^>]*>', ui):
        node = m.group(0)
        t = re.search(r'\btext="([^"]*)"', node); d = re.search(r'\bcontent-desc="([^"]*)"', node)
        if any(x and re.search(text_re, x.group(1)) for x in (t, d)):
            b = BOUNDS.search(node)
            if b:
                x0, y0, x1, y1 = map(int, b.groups())
                return (x0 + x1) // 2, (y0 + y1) // 2
    return None


def tap_notification(sh, title_re: str, sleep=time.sleep) -> str:
    """Opens the shade, finds the notification by its title in the UI tree and taps it: 'notification', or why not
    ('not in the shade: ...'), in which case the shade is closed again."""
    sh('cmd', 'statusbar', 'expand-notifications')
    sleep(2)
    ui = ui_tree(ui_dump(sh))
    at = node_center(ui, title_re) if ui else None
    if at is None:
        sh('cmd', 'statusbar', 'collapse')
        return 'not in the shade: ' + ('no UI tree' if not ui else f'no node /{title_re}/ ({ui_nodes(ui)} nodes)')
    sh('input', 'tap', str(at[0]), str(at[1]))
    return 'notification'


def late_tap_problems(r: dict, mode: str = 'late-tap') -> list[str]:
    """Pure: a tap on "interrupted" at any age must show the live screen not live, telling the person
    the broadcast ENDED (lead: they must not think it is still running)."""
    bad = []
    if r.get('tap_via', 'notification') != 'notification':
        bad.append(f"{mode}: the interrupted notification was {r['tap_via']}; tapped through the shell action instead")
    if r.get('tap_activity') != LIVE_ACTIVITY:
        bad.append(f"{mode}: resumed activity is {r.get('tap_activity') or 'none'}, not the live preview")
    says = r.get('tap_says') or {}
    if not re.match(r'^Not live', says.get('chip', '')):
        bad.append(f"{mode}: chip is {says.get('chip')!r}, not 'Not live'")
    if not re.search(r'[Ee]nded', says.get('banner', '')):
        bad.append(f"{mode}: the screen does not say the broadcast ended (banner {says.get('banner')!r})")
    return bad


def frame_stages(log: str) -> dict:
    """Pure, from a leg's logcat (lead, run 775f24d0: which stage of the frame path takes hand_max_ms, and is the ISO
    encoder software?): the encoders named, and per stage over the whole leg the count, mean and worst ms, from the
    camera's rate lines (`stages=name=n/avg/max;...`). iso_depth is frames inside the ISO encoder (not ms)."""
    enc = sorted(set(re.findall(r'(?:LiveCamera|LiveIso): encoder (\S+ \d+x\d+@\d+ software=\w+)', log)))
    acc: dict[str, list] = {}
    periods = 0
    hand = []
    # The camera's rate line, or (pattern source, no camera: run 51940751639) the encoder side's own stages line.
    for m in re.finditer(r'(?:LiveCamera\s*: rate .*?hand_max_ms=(\d+)|LiveStages\s*: stages period_ms=\d+).*?(?: stages=(\S+))?$', log, re.M):
        periods += 1
        if m.group(1) is not None:
            hand.append(int(m.group(1)))
        for part in (m.group(2) or '').split(';'):
            k, _, v = part.partition('=')
            if not k:
                continue
            f = v.split('/')
            a = acc.setdefault(k, [0, 0.0, 0.0])
            n = int(f[0]); a[0] += n
            if len(f) == 3:
                a[1] += n * float(f[1]); a[2] = max(a[2], float(f[2]))
    out = {k: (dict(n=a[0], avg_ms=round(a[1] / a[0], 2) if a[0] else 0, max_ms=a[2]) if a[1] or a[2] else dict(n=a[0]))
           for k, a in sorted(acc.items())}
    return dict(encoders=enc, periods=periods, hand_max_ms=max(hand) if hand else None, stages=out)


def log_window(log: str) -> list[float] | None:
    """Pure: [first, last] epoch seconds of a `logcat -v epoch` text, so each leg's file shows the span it covers."""
    ts = [float(m) for m in re.findall(r'^\s*(\d{9,}\.\d+)\s', log, re.M)]
    return [ts[0], ts[-1]] if ts else None


def iso_pcm(log: str) -> dict | None:
    """Pure (lead item 3: where does an ISO sound hole start?): the last `iso stats` line's mic counters. pcm_dropped
    > 0: our queue to the AAC encoder was full (encoder side). pcm_gap_max_ms over a block: the mic's own stamps
    jumped (AudioRecord, upstream). aac_dropped counts encoded audio lost before mux startup. None: no line."""
    rows = [dict(kv.split(':', 1) for kv in m[1].split(';') if ':' in kv)
            for m in re.finditer(r'LiveRig\s*: (?:iso stats|iso stalled [^\n]*?) (in:[^\s]+)', log)]
    if not rows:
        return None
    last = rows[-1]
    num = lambda k: int(last[k]) if last.get(k, '').lstrip('-').isdigit() else None
    return dict(pcm_in=num('pcm_in'), pcm_dropped=num('pcm_dropped'), pcm_gap_max_ms=num('pcm_gap_max_ms'),
                frames_in=num('in'), frames_dropped=num('dropped'), audio_out=num('audio_out'), file_drops=num('file_drops'),
                aac_dropped=num('aac_dropped'))


def leg_logcat(device, name: str, logs: Path) -> list[str]:
    """This leg's logcat since the previous leg's read: crashes, activity manager and our tags. Returns FATAL lines.
    Clears logcat after reading (lead, run 9e82f26c: the screens leg read without clearing, so the background leg's
    file and stages repeated the screens' 33 camera periods; the per-leg timing was meaningless)."""
    text = device.raw('shell', 'logcat', '-d', '-v', 'epoch', '-b', 'main', '-b', 'system', '-b', 'crash',
                      'AndroidRuntime:E', 'DEBUG:*', 'libc:F', 'crash_dump64:*', 'ActivityManager:I', 'ActivityTaskManager:I',
                      'LiveLab:I', 'LiveAlert:I', 'LiveService:I', 'MoqProbe:I', 'RigIso:I', 'IsoClipProbe:I', 'LiveRig:I', 'LiveReturn:I', 'LiveCamera:I', 'LiveIso:I', 'LiveStages:I', 'LiveScreen:I', 'LiveFault:W', 'LiveDiag:W', 'TestRunner:I', '*:S',
                      timeout=60).stdout.decode('utf-8', 'replace')
    try:
        save_typed_diagnostics(text, logs / f'diagnostics-{name}.log')
    except OSError:
        pass
    device.raw('shell', 'logcat', '-c', timeout=30)
    (logs / f'logcat-{name}.log').write_text(redact(text))
    if re.search(r'Fatal signal \d+|crash_dump', text):
        tombstones(device, name, logs)
    stages = frame_stages(text)
    stages['window'] = log_window(text)
    stages['iso_pcm'] = iso_pcm(text)
    if not stages['periods']:
        stages['why'] = 'no camera rate lines in this leg (no camera source, or no 5 s period)'
    (logs / f'stages-{name}.json').write_text(json.dumps(stages, indent=1))
    print(f'frame stages [{name}]: ' + json.dumps(stages), file=sys.stderr)
    foreign: list[str] = []
    fatal = fatal_lines(text, foreign)
    for line in fatal:
        print(f'FATAL [{name}]: {line}', file=sys.stderr)
    for line in foreign[:6]:
        print(f'FATAL [{name}] in another process (not ours, reported only): {line}', file=sys.stderr)
    return fatal


def tombstones(device, name: str, logs: Path) -> None:
    """A native crash in this leg: the dropbox record (adb can read it without root) and the newest tombstone if the
    image lets us list it. Bounded, redacted; a failure to read is written down, never raised."""
    out = []
    for cmd in (('dumpsys', 'dropbox', '--print', 'data_app_native_crash'), ('ls', '-t', '/data/tombstones')):
        try:
            r = device.raw('shell', *cmd, timeout=60)
            out.append(f'$ {" ".join(cmd)}\n' + r.stdout.decode('utf-8', 'replace')[-65536:])
        except Exception as e:  # noqa: BLE001 - diagnostics only
            out.append(f'$ {" ".join(cmd)}\nunreadable: {type(e).__name__}')
    (logs / f'tombstone-{name}.txt').write_text(redact('\n'.join(out)))


SCREENS = (('shell', es.APP_ID + '/.link.ShellActivity'), ('account', es.APP_ID + '/.live.ui.AccountActivity'),
           ('live', LIVE_ACTIVITY), ('iso', es.APP_ID + '/.iso.ui.IsoActivity'),
           ('library', es.APP_ID + '/.iso.library.IsoLibraryActivity'))


def open_every_screen(device, logs: Path, sleep=time.sleep) -> dict:
    """First and fast (lead, after run 51856589238): every screen opened and held 3 s. A crash, an ANR, another
    activity on top or a changed pid fails the run before any long leg. The account screen may hand off to a browser
    tab; then the check is no crash and the same pid."""
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    for perm in ('CAMERA', 'RECORD_AUDIO', 'POST_NOTIFICATIONS'):
        device.raw('shell', 'pm', 'grant', es.APP_ID, 'android.permission.' + perm, timeout=30)
    sh('input', 'keyevent', 'KEYCODE_WAKEUP'); sh('wm', 'dismiss-keyguard')
    sh('logcat', '-c')
    rows = {}
    for name, activity in SCREENS:
        sh('am', 'force-stop', es.APP_ID)
        acked = lab_op(device, 'screen', sleep=sleep) if name == 'live' else \
            lab_op(device, 'open', '--es', 'screen', name, sleep=sleep)
        sleep(1)
        pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
        sleep(3)
        row = screen_state(sh, None if name == 'account' else activity, pid or None)
        try:  # the raw tree is evidence (lead, run 775f24d0): kept as a file, not in the json
            logs.mkdir(parents=True, exist_ok=True)
            (logs / f'screen-open-{name}.ui.xml').write_text(row.pop('ui_raw', ''))
        except Exception:  # noqa: BLE001 - the verdict already records a missing tree
            row.pop('ui_raw', None)
        if not pid:
            row['why'].append('app not running after open'); row['state'] = 'FAILED'
        if not acked:
            row['why'].append('lab op not acknowledged'); row['state'] = 'FAILED'
        rows[name] = row
        # One real dump per screen, shown (lead): the node count proves the tree held the screen.
        print(f"screen open {name}: {row['state']} ui_nodes={row.get('ui_nodes')} {' '.join(row['why'])}", file=sys.stderr)
    sh('am', 'force-stop', es.APP_ID)
    fatal = leg_logcat(device, 'screens-open', logs)
    bad = [f"{n}: {'; '.join(r['why'])}" for n, r in rows.items() if r['state'] != 'OK']
    if fatal:
        bad.append(fatal[0] if fatal[0].startswith('NATIVE CRASH') else 'FATAL EXCEPTION in logcat: ' + fatal[0])
    (logs / 'screens-open.json').write_text(json.dumps(dict(rows=rows, fatal=fatal), indent=1))
    if bad:
        raise cc.fail('screen open check: ' + ' | '.join(bad))
    return rows


_SEQ = [0]


def lab_op(device, op: str, *extra: str, wait_s: float = 15, sleep=time.sleep) -> bool:
    """One lab op through its own task (it cannot be swallowed by the screen it opened), then wait for the lab's own
    "op=<op> ack=<seq>" line. Returns False when the ack never came; the caller records it."""
    _SEQ[0] += 1
    seq = str(_SEQ[0])
    device.raw('shell', 'am', 'start', '-W', '-n', LAB, '--es', 'op', op, '--es', 'seq', seq, *extra, timeout=60)
    for _ in range(int(wait_s * 2)):
        log = device.raw('shell', 'logcat', '-d', '-s', 'LiveLab:I', timeout=30).stdout.decode('utf-8', 'replace')
        if re.search(rf'op={re.escape(op)} ack={seq}\b', log):
            return True
        sleep(0.5)
    return False


def preview_orientation(device, screen_png: bytes, receiver_file: Path) -> dict:
    """The orientation check for one shot: the picture box and camera side from the app's last controls line."""
    try:
        log = device.raw('shell', 'logcat', '-d', '-s', 'LiveScreen:I', timeout=30).stdout.decode('utf-8', 'replace')
        m = PICTURE_BOX.search(controls_line(log))
        if not m:
            return dict(ok=False, problems=['the app logged no picture box'])
        if not receiver_file.exists():
            return dict(ok=False, problems=['no receiver picture to compare'])
        return orientation_proof(screen_png, receiver_file.read_bytes(), tuple(map(int, m.groups()[:4])), m[5] == 'true')
    except Exception as exc:  # noqa: BLE001 - an unchecked orientation is a failure, not a pass
        return dict(ok=False, problems=[f'orientation check {type(exc).__name__}'])


def screen_says(device) -> dict:
    """The live screen's last debug state line (LiveScreen: state chip=...|pill=...|...), parsed; {} when none."""
    log = device.raw('shell', 'logcat', '-d', '-s', 'LiveScreen:I', timeout=30).stdout.decode('utf-8', 'replace')
    lines = [l.split('state ', 1)[1] for l in log.splitlines() if 'LiveScreen' in l and 'state ' in l]
    if not lines:
        return {}
    return dict(kv.split('=', 1) for kv in lines[-1].split('|') if '=' in kv)


# (field, regex when, field, regex that must then be absent): a screen that says both is wrong whatever the shot
# claims (lead, run 51873903508: "Didn't go live · nothing was sent" stayed up while the chip said Sending).
SAYS_CONTRADICTIONS = [
    ('chip', r'^(Sending|Connecting|Not sending)', 'banner', r"Didn't go live|nothing was sent|Stopped by you"),
]


def says_mismatch(says: dict, want: dict) -> list[str]:
    """What the screen says against what a shot's name claims. A value in [want] is a regex on that field. Every shot
    is also checked for banners that contradict its chip ([SAYS_CONTRADICTIONS])."""
    if not says:
        return ['no screen state line']
    bad = [f"{k} is {says.get(k)!r}, not /{v}/" for k, v in want.items() if not re.search(v, says.get(k, ''))]
    for when_k, when_v, k, v in SAYS_CONTRADICTIONS:
        if re.search(when_v, says.get(when_k, '')) and says.get(k, '-') != '-' and re.search(v, says.get(k, '')):
            bad.append(f"{k} {says.get(k)!r} contradicts {when_k} {says.get(when_k)!r}")
    return bad


def real_source_proof(source: str, seconds: dict[int, tuple[int, int]], start: int, end: int) -> dict:
    """Pure: the real camera and mic sending, judged at the receiver (video and audio units over [start, end])."""
    video = sum(v for t, (v, a) in seconds.items() if start <= t <= end)
    audio = sum(a for t, (v, a) in seconds.items() if start <= t <= end)
    ok = source == 'camera+mic' and video > 0 and audio > 0
    return dict(source=source, receiver_video_units=video, receiver_audio_units=audio, seconds=end - start, ok=ok)


def real_source_failed(shots: dict) -> list[str]:
    """Lead: one round must send from the real camera and mic, with units counted at the receiver."""
    rs = shots.get('real_source')
    if 'skipped' in shots or 'error' in shots:
        return []
    return [] if (rs or {}).get('ok') else [f"real camera + mic not proven at the receiver: {rs or 'the camera round never sent'}"]


def switch_failed(shots: dict) -> list[str]:
    """Lead (#1070): the live camera switch must be proven through the real button whenever the screens leg ran."""
    if 'skipped' in shots or 'error' in shots:
        return []
    sw = shots.get('live-switch')
    bad = [] if (sw or {}).get('ok') else [f"camera switch not proven: {(sw or {}).get('problems') or sw or 'never tried'}"]
    taps = shots.get('live-switch-taps')
    if sw and sw.get('ok') and not (taps or {}).get('ok'):
        bad.append(f"fast taps on Switch: {(taps or {}).get('problems') or 'never tried'}")
    return bad


def lab_logs(device) -> str:
    return device.raw('shell', 'logcat', '-d', '-v', 'epoch', '-s', 'LiveAlert:I', 'LiveLab:I', 'ActivityManager:I',
                      timeout=30).stdout.decode('utf-8', 'replace')


def device_now(sh) -> float:
    """The device's wall clock (epoch seconds), the same clock as logcat -v epoch. toybox date has %N; if a shell
    prints it literally, whole seconds."""
    try:
        return float(sh('date', '+%s.%N').strip())
    except ValueError:
        return float(sh('date', '+%s').strip())


def epoch_of(log: str, pattern: str) -> float | None:
    """Epoch seconds of the first logcat line (-v epoch) matching [pattern]."""
    for line in log.splitlines():
        if re.search(pattern, line):
            m = re.match(r'\s*(\d+\.\d+)', line)
            if m:
                return float(m[1])
    return None


def sent_video(log: str) -> int:
    counts = [int(v) for v in re.findall(r'LiveLab\s*: sent video=(\d+)', log)]
    return max(counts) if counts else 0


def live_screens(device, fingerprint, receiver, out: Path, sleep=time.sleep) -> dict:
    """Screenshots of the live screen (`adb screencap`, nothing rendered) in the states of boards r4-04/r4-05, with the
    emulated camera's moving scene: preview, camera off, connecting, after a failed start, sending, muted,
    reconnecting, landscape, tablet, font scale 2.0, interrupted (the shade alert), and recording while sending.
    Per shot the file and size, or why it was not taken. Evidence only."""
    if receiver is None:
        return {'skipped': 'needs the real receiver (the lab publishes through engine leases)'}
    out.mkdir(parents=True, exist_ok=True)
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    shots = {}
    launched = {'pid': None}

    crashed: list[str] = []

    def shot(name, expect=LIVE_ACTIVITY, says=None, pid_check=True):
        # Judged before the picture is kept (lead: a crash dialog was reported as a fine screenshot): the live screen
        # must be the resumed activity, with no crash or ANR dialog and the pid it was opened with; and (lead, run
        # 51862616491) it must SAY the state the name claims, from its own debug state line.
        try:
            state = screen_state(sh, expect, launched['pid'] if pid_check else None)
        except Exception as exc:
            state = dict(state='FAILED', why=[f'state check {type(exc).__name__}'])
        # Lead (run 51890651300): any FATAL of ours earlier in this leg fails this and every later shot, whatever the
        # screen looks like (a crash dialog covered three screens that were marked OK).
        try:
            crashed.extend(f for f in fatal_lines(sh('logcat', '-d', '-b', 'crash', '-b', 'main', 'AndroidRuntime:E', '*:S'))
                           if f not in crashed)
        except Exception:  # noqa: BLE001 - the screen checks above still judge
            pass
        if crashed:
            state['state'] = 'FAILED'
            state.setdefault('why', []).append('the app crashed earlier in this leg: ' + crashed[0][-120:])
        # Lead (run 51873903508): the away alert must never cover the open live screen.
        if expect == LIVE_ACTIVITY and state.get('state') == 'OK':
            try:
                if away_alert_shown(sh('dumpsys', 'notification', '--noredact')):
                    state['state'] = 'FAILED'
                    state.setdefault('why', []).append('an away alert is posted while the live screen is open')
            except Exception:  # noqa: BLE001 - a missing dumpsys is no evidence either way
                pass
        raw = state.pop('ui_raw', '')
        try:
            (out / f'{name}.ui.xml').write_text(raw)
        except Exception:  # noqa: BLE001 - the verdict above already records a missing tree
            pass
        if says is not None:
            told = screen_says(device)
            state['says'] = told
            bad = says_mismatch(told, says)
            if bad:
                state['state'] = 'FAILED'
                state.setdefault('why', []).extend(bad)
            # Every control reachable: full 48 dp targets, inside the window, none over another (lead, landscape).
            labels = [l for l in told.get('buttons', '').split('/') if l]
            if labels:
                try:
                    log = device.raw('shell', 'logcat', '-d', '-s', 'LiveScreen:I', timeout=30).stdout.decode('utf-8', 'replace')
                    pid_now = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
                    lay = controls_layout(controls_line(log), labels, device_density(sh), pid=pid_now, display=display_size(sh))
                except Exception as exc:  # noqa: BLE001 - recorded as a failure: an unchecked layout is not a pass
                    lay = dict(boxes={}, problems=[f'layout check {type(exc).__name__}'])
                state['controls'] = lay['boxes']
                state['label_dp'] = lay.get('label_dp', {})
                if lay.get('short'):
                    state['short_labels'] = lay['short']
                if ui_tree(raw):
                    lay['problems'] += spoken_controls(ui_tree(raw), labels)
                if lay['problems']:
                    state['state'] = 'FAILED'
                    state.setdefault('why', []).extend(lay['problems'])
        try:
            data = cc.screencap(device)
            (out / f'{name}.png').write_bytes(data)
            w, h, _ = cc.png_stats(data)
            shots[name] = dict(file=f'screens/{name}.png', width=w, height=h, **state)
            if name in ('live-sending', 'live-landscape', 'live-switched'):
                shots[name].update(receiver_frame(receiver, out, name))
                shots[name]['orientation'] = preview_orientation(device, data, out / f'{name}-receiver.y4m')
                if not shots[name]['orientation'].get('ok'):
                    shots[name]['state'] = 'FAILED'
                    shots[name].setdefault('why', []).extend(shots[name]['orientation']['problems'])
        except Exception as exc:  # the capture itself failed: record why, and the state
            shots[name] = dict(error=type(exc).__name__, **state)

    def clear_outcome():
        # Each state shot starts without an earlier round's outcome note; the note itself has its own shot.
        device.raw('shell', 'run-as', es.APP_ID, 'rm', '-f', 'no_backup/live-outcome.txt', timeout=30)

    acks = shots.setdefault('missing_acks', [])

    def op(name, *extra):
        if not lab_op(device, name, *extra, sleep=sleep):
            acks.append(name)

    def screen(wait=4, keep_outcome=False):
        if not keep_outcome:
            clear_outcome()
        op('screen')
        sleep(wait)
        launched['pid'] = (sh('pidof', es.APP_ID).strip().split() or [None])[0]

    def start(base, real, *extra):
        op('start', '--es', 'receiver', base, '--es', 'source', RECEIVER_SOURCE, '--es', 'token', receiver.token,
           '--es', 'pin', fingerprint, '--es', 'real', real, *extra)

    def stop():
        op('stop')
        sleep(2)

    def step(name, fn):
        try:
            fn()
        except Exception as exc:  # evidence only: one failed state never hides the others
            shots[name] = dict(error=type(exc).__name__)

    sh('am', 'force-stop', es.APP_ID)
    sh('logcat', '-c')
    sh('input', 'keyevent', 'KEYCODE_WAKEUP'); sh('wm', 'dismiss-keyguard')
    # Preview ready: the emulated camera's moving scene before Go live.
    screen(6)
    shot('live-preview', says=dict(chip='^Not live', picture='^shown$'))
    # Camera off: the permission revoked (Android kills the app for that); the panel must say why.
    def camera_off():
        sh('pm', 'revoke', es.APP_ID, 'android.permission.CAMERA')
        screen()
        shot('live-camera-off', says=dict(chip='^Not live', picture='[Cc]amera'))
        sh('pm', 'grant', es.APP_ID, 'android.permission.CAMERA')
    step('live-camera-off', camera_off)
    # Connecting: a receiver address nothing answers, so the engine never confirms.
    def connecting():
        start('https://[::1]:9', '1')
        screen(3)
        shot('live-connecting', says=dict(chip='^Connecting'))
        stop()
        # The start never sent: the next screen must say so, never "Stopped by you" (lead, gate 2 item 1).
        sh('am', 'force-stop', es.APP_ID)
        screen(4, keep_outcome=True)
        shot('live-after-failed-start', says=dict(chip='^Not live', banner="^Didn't go live"))
        # Who recorded the outcome (the service's stop, or the next app start after the force-stop), and with what.
        shots['failed-start-outcome'] = [redact(l)[-120:] for l in lab_logs(device).splitlines()
                                         if re.search(r'LiveAlert.*(outcome=|corrected)|op=stop', l)][-6:]
    step('live-connecting', connecting)
    live, source = False, None
    # The emulator's own camera and mic first (what a phone shows); if that never sends, the lab pattern, so the
    # sending state is still shown and the reason is recorded.
    for real in ('1', '0'):
        sh('logcat', '-c')
        began = int(time.time())
        start(receiver.base(), real)
        log = ''
        for _ in range(LIVE_WAIT_S // 2):
            sleep(2)
            log = lab_logs(device)
            if sent_video(log) > 0:
                live = True
                # The rig's own line says what it used (real=1 on a device without a camera is the pattern).
                m = re.search(r'rig source video=(\w+) audio=(\w+)', log)
                source = f'{m[1]}+{m[2]}' if m else 'unknown'
                if real == '1':
                    # Lead: the real camera and mic as a live source, counted AT THE RECEIVER, not by the sender.
                    sleep(10)
                    try:
                        shots['real_source'] = real_source_proof(source, receiver_seconds(receiver.text()), began, int(time.time()))
                    except Exception as exc:
                        shots['real_source'] = dict(ok=False, error=type(exc).__name__)
                break
        if live:
            break
        wide = device.raw('shell', 'logcat', '-d', '*:W', 'LiveLab:I', timeout=30).stdout.decode('utf-8', 'replace')
        shots['not_live_' + ('camera' if real == '1' else 'pattern')] = [
            redact(l)[-200:] for l in wide.splitlines()
            if re.search(r'LiveLab|studio\.conspect|Camera|AudioRecord|FATAL|Exception', l)][-12:]
        stop()
    shots['live'] = live
    shots['source'] = source
    sending = dict(chip='^Sending')
    screen(5)
    shot('live-sending', says=sending)
    def switched():
        # Lead (#1070): the real Switch button while live, the receiver's picture before and after.
        if not (source or '').startswith('camera'):
            shots['live-switch'] = dict(ok=False, problems=[f'not the camera ({source}): nothing to switch'])
            return
        receiver_frame(receiver, out, 'live-switch-before')
        ui = ui_tree(ui_dump(sh))
        at = node_center(ui, '^Switch$') if ui else None
        if at is None:
            shots['live-switch'] = dict(ok=False, problems=['no enabled Switch control on the live screen'])
            return
        sh('logcat', '-c')
        tap_s = int(time.time())  # the receiver's RECV-SECOND clock (this host)
        sh('input', 'tap', str(at[0]), str(at[1]))
        sleep(4)
        receiver_frame(receiver, out, 'live-switch-after')
        shot('live-switched', says=sending)
        sleep(7)
        log = device.raw('shell', 'logcat', '-d', '-s', 'LiveRig:I', timeout=30).stdout.decode('utf-8', 'replace')
        read = lambda n: (out / f'{n}-receiver.y4m').read_bytes() if (out / f'{n}-receiver.y4m').exists() else None
        shots['live-switch'] = switch_proof(read('live-switch-before'), read('live-switch-after'),
                                            receiver_seconds(receiver.text()), tap_s, log)
        # Five fast taps (lead): one switch, then the button waits; the camera ends definite, no queue of restarts.
        # Four taps after it leave the back camera in use for the later shots when the series ends as expected.
        ui = ui_tree(ui_dump(sh))
        at = node_center(ui, '^Switch$') if ui else None
        if at:
            sh('logcat', '-c')
            taps = 5
            device.raw('shell', ' ; '.join([f'input tap {at[0]} {at[1]}'] * taps), timeout=30)
            sleep(4)
            log = device.raw('shell', 'logcat', '-d', '-s', 'LiveRig:I', timeout=30).stdout.decode('utf-8', 'replace')
            shots['live-switch-taps'] = taps_proof(log, taps)
        else:
            shots['live-switch-taps'] = dict(ok=False, problems=['no enabled Switch after the first switch'])
    step('live-switch', switched)
    op('mute')
    sleep(3)
    shot('live-sending-muted', says=dict(chip='^Sending', pill='MUTED'))
    op('mute')
    sleep(2)
    # Reconnecting: the network cut while sending ("Not sending · still trying").
    def reconnecting():
        sh('svc', 'wifi', 'disable'); sh('svc', 'data', 'disable')
        sleep(8)
        shot('live-reconnecting', says=dict(chip='^Not sending'))
        sh('svc', 'wifi', 'enable'); sh('svc', 'data', 'enable')
        sleep(10)
    step('live-reconnecting', reconnecting)
    def turned(name):
        # Lead (run 51904479070): the landscape preview was sideways. `user_rotation` turns only the display: the
        # emulated camera's scene stays fixed to the un-turned device, so a correctly compensated preview LOOKS
        # sideways. A person turns the phone: `emu rotate` turns the emulated device (sensors and camera scene) and
        # the display follows with auto-rotate on. Four quarter turns bring it back.
        sh('settings', 'put', 'system', 'accelerometer_rotation', '1')
        device.raw('emu', 'rotate', timeout=30)
        sleep(4)
        shot(name, says=sending)
        for _ in range(3):
            device.raw('emu', 'rotate', timeout=30)
        sleep(1)
        sh('settings', 'put', 'system', 'accelerometer_rotation', '0')
        sh('settings', 'put', 'system', 'user_rotation', '0')
        sleep(3)

    def landscape():
        turned('live-landscape')
    step('live-landscape', landscape)
    def tablet():
        sh('wm', 'size', '1600x2560'); sh('wm', 'density', '320')
        sleep(5)
        shot('live-tablet', says=sending)
        turned('live-tablet-landscape')
        sh('wm', 'size', 'reset'); sh('wm', 'density', 'reset')
        sleep(4)
    step('live-tablet', tablet)
    def font2():
        sh('settings', 'put', 'system', 'font_scale', '2.0')
        sleep(5)
        shot('live-font-2', says=sending)
        turned('live-font-2-landscape')
        sh('settings', 'put', 'system', 'font_scale', '1.0')
        sleep(3)
    step('live-font-2', font2)
    # Interrupted: the app process killed while live; the alert in the shade is the screen the person sees.
    def interrupted():
        sh('input', 'keyevent', 'KEYCODE_HOME')
        sleep(2)
        pid = sh('pidof', es.APP_ID).strip().split()
        if pid:
            device.raw('shell', 'run-as', es.APP_ID, 'kill', '-9', pid[0], timeout=30)
        sleep(6)
        sh('cmd', 'statusbar', 'expand-notifications')
        sleep(2)
        # The shade over the launcher; the app was killed on purpose, so no activity or pid check (by design).
        shot('live-interrupted', expect=None, pid_check=False)
        launched['pid'] = None
        sh('cmd', 'statusbar', 'collapse')
    step('live-interrupted', interrupted)
    def recording_sending():
        sh('am', 'force-stop', es.APP_ID)
        try:
            start(receiver.base(), '1', '--es', 'iso', '1')
            screen()
            want = dict(chip='^Sending', rec=r'^REC\s+\d')
            for _ in range(LIVE_WAIT_S // 2):
                if not says_mismatch(screen_says(device), want):
                    break
                sleep(2)
            shot('live-recording-sending', says=want)
        finally:
            stop()
    step('live-recording-sending', recording_sending)
    shots['fatal'] = leg_logcat(device, 'screens', out.parent)
    return shots


PROMISE_CRASH = re.compile(r'ForegroundServiceDidNotStartInTime|did not then call Service\.startForeground|'
                           r'FATAL EXCEPTION|ANR in ' + re.escape(es.APP_ID))


def promise_check(sh, log: str, notifications: str) -> dict:
    """Pure over a step's logcat and `dumpsys notification` of the app: crashed (the foreground promise broken, or
    any fatal), whether a live (ongoing, id 1070) notification is up, and whether camera or mic was opened."""
    crash = [l.strip()[:200] for l in log.splitlines() if PROMISE_CRASH.search(l)]
    live_up = bool(re.search(r'NotificationRecord\([^)]*pkg=' + re.escape(es.APP_ID) + r'[^)]*id=1070\b', notifications))
    captured = bool(re.search(r'rig source video=|LiveCamera\s*: (?:capture |encoder |rate )', log))
    return dict(crash=crash, live_notification=live_up, captured=captured,
                not_started=(NOT_STARTED.search(log) or [None, None])[1])


def promise_round(device, fingerprint, receiver, sleep=time.sleep) -> dict:
    """Lead (foreground promise, by source reading): every startForegroundService start must reach startForeground,
    or Android kills the process. Steps: a bad start extra; a resume tap with nothing stored; camera revoked after a
    broadcast then the early tap; then the late tap. Per step: no crash, nothing captured, no live notification; the
    revoked-camera taps must show the live screen saying the camera permission is off."""
    if receiver is None:
        return {'skipped': 'needs the real receiver (the lab publishes through engine leases)'}
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    logs = lambda: device.raw('shell', 'logcat', '-d', '-v', 'epoch', '-s', 'LiveService:I', 'LiveLab:I', 'LiveCamera:I',
                              'AndroidRuntime:E', 'ActivityManager:W', timeout=30).stdout.decode('utf-8', 'replace')
    notes = lambda: sh('dumpsys', 'notification', '--noredact')
    acks: list[str] = []
    op = lambda name, *extra: lab_op(device, name, *extra, sleep=sleep) or acks.append(name)
    steps = {}

    def step(name, act, wait=8):
        sh('logcat', '-c')
        act()
        sleep(wait)
        r = promise_check(sh, logs(), notes())
        r['pid_after'] = bool(sh('pidof', es.APP_ID).strip())
        steps[name] = r
        return r
    sh('am', 'force-stop', es.APP_ID); sh('cmd', 'notification', 'cancel_all', es.APP_ID)
    step('bad-start', lambda: op('bad-start'))
    step('resume-empty', lambda: op('resume-empty'))
    # Each tap consumes its own interruption. Start a fresh broadcast before each revocation.
    try:
        for name, age in (('revoked-early-tap', False), ('revoked-late-tap', True)):
            sh('pm', 'grant', es.APP_ID, 'android.permission.CAMERA')
            op('start', '--es', 'receiver', receiver.base(), '--es', 'source', RECEIVER_SOURCE, '--es', 'token', receiver.token,
               '--es', 'pin', fingerprint)
            sleep(LIVE_WAIT_S)
            sh('input', 'keyevent', 'KEYCODE_HOME')
            sh('pm', 'revoke', es.APP_ID, 'android.permission.CAMERA')
            sleep(ALERT_WAIT_S)
            if age:
                op('age')

            def tap(name=name):
                via = tap_notification(sh, INTERRUPTED_TITLE, sleep)
                steps.setdefault('_via', {})[name] = via
                if via != 'notification':
                    # A fresh shell gives diagnostic screen evidence even when the actual alert is missing.
                    am = sh('am', 'start', '-W', '-f', '0x10008000', '-a', RESUME_ACTION, '-n', SHELL, t=60)
                    steps.setdefault('_am', {})[name] = ' '.join(am.split())[:300]
            r = step(name, tap, wait=6)
            r['activity'] = resumed_activity(sh)
            r['says'] = screen_says(device)
            sh('input', 'keyevent', 'KEYCODE_HOME')
    finally:
        sh('pm', 'grant', es.APP_ID, 'android.permission.CAMERA')
    op('stop')
    sleep(3)
    steps['missing_acks'] = acks
    return steps


def promise_problems(r: dict) -> list[str]:
    """Pure: what the promise round found wrong."""
    if not isinstance(r, dict) or 'skipped' in r:
        return []
    bad = []
    for name in ('bad-start', 'resume-empty', 'revoked-early-tap', 'revoked-late-tap'):
        s = r.get(name)
        if not isinstance(s, dict):
            bad.append(f'promise {name}: not run'); continue
        if s.get('crash'):
            bad.append(f"promise {name}: crash: {s['crash'][0]}")
        if s.get('live_notification'):
            bad.append(f'promise {name}: a live notification is up although nothing is live')
        if s.get('captured'):
            bad.append(f'promise {name}: camera or mic opened although nothing should start')
    for name in ('revoked-early-tap', 'revoked-late-tap'):
        s = r.get(name) or {}
        if s.get('activity') != LIVE_ACTIVITY:
            bad.append(f"promise {name}: resumed activity is {s.get('activity') or 'none'}, not the live screen")
        says = s.get('says') or {}
        if not re.search(r'[Ee]nded', says.get('banner', '')):
            bad.append(f'promise {name}: the screen does not say the broadcast ended ({says})')
        if says.get('picture') != 'Camera preview is off after interruption':
            bad.append(f'promise {name}: the screen does not explain why the preview is off ({says})')
    if r.get('missing_acks'):
        bad.append('promise: lab ops not acknowledged: ' + ', '.join(r['missing_acks']))
    return bad


def lab_round(device, fingerprint, receiver, mode, kill, sleep, clock) -> dict:
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    sh('am', 'force-stop', es.APP_ID)
    sh('cmd', 'notification', 'cancel_all', es.APP_ID)
    sh('logcat', '-c')
    sh('input', 'keyevent', 'KEYCODE_WAKEUP'); sh('wm', 'dismiss-keyguard')
    acks = []
    op = lambda name, *extra: lab_op(device, name, *extra, sleep=sleep) or acks.append(name)
    op('start', '--es', 'receiver', receiver.base(), '--es', 'source', RECEIVER_SOURCE, '--es', 'token', receiver.token,
       '--es', 'pin', fingerprint)
    live, before = False, ''
    for _ in range(LIVE_WAIT_S // 2):  # fail fast: live within LIVE_WAIT_S, else report why
        sleep(2)
        before = lab_logs(device)
        if sent_video(before) > 0:
            live = True
            break
    if not live:
        op('stop')
        return dict(not_live_state(sh, before, kill), missing_acks=acks)
    sh('input', 'keyevent', 'KEYCODE_HOME')  # off screen, as a real kill finds it
    sleep(2)
    pid = sh('pidof', es.APP_ID).strip().split()
    dog_pid = sh('pidof', es.APP_ID + ':watchdog').strip().split()
    # Both times from the DEVICE clock (logcat -v epoch is device time; the host's clock can differ). Any alert
    # already posted before the kill would be a false alarm during a broadcast: recorded and failed.
    pre = lab_logs(device)
    killed_at = device_now(sh)
    if kill == 'lmk':
        # The closest to a low-memory kill this image allows for a foreground service: ask the system to kill the
        # app's background processes. A foreground service is protected, so this usually does NOTHING; reported.
        sh('am', 'kill', es.APP_ID)
        sleep(3)
        killed = sh('pidof', es.APP_ID).strip().split() != pid
    else:
        killed = bool(pid) and device.raw('shell', 'run-as', es.APP_ID, 'kill', '-9', pid[0], timeout=30).returncode == 0
    sleep(ALERT_WAIT_S)
    log = lab_logs(device)
    dog_alive = bool(dog_pid) and sh('pidof', es.APP_ID + ':watchdog').strip().split() == dog_pid

    def after(pattern):
        t = epoch_of(log, pattern)
        return round(t - killed_at, 1) if t is not None else None
    result = dict(live_before_kill=live, kill=kill, killed=killed, clock='device',
                  alert_before_kill=bool(re.search(r'LiveAlert.*posted by=', pre)),
                  verdict=round_verdict(kill, live, killed), watchdog_pid_alive_after=dog_alive,
                  watchdog_unbound_s=after(r'LiveAlert.*watchdog unbound'),
                  watchdog_posted_s=after(r'LiveAlert.*posted by=watchdog'),
                  sticky_posted_s=after(r'LiveAlert.*posted by=sticky-restart'),
                  app_start_posted_s=after(r'LiveAlert.*posted by=app-start'),
                  corrected=bool(ALERT_CORRECTED.search(log)),
                  am_lines=[re.sub(r'^\s*\d+\.\d+\s+', '', l)[:200] for l in log.splitlines()
                            if 'ActivityManager' in l and es.APP_ID in l][:12])
    result['source'] = (lambda m: f'{m[1]}+{m[2]}' if m else 'unknown')(re.search(r'rig source video=(\w+) audio=(\w+)', before))
    if not killed:
        op('stop')
        sleep(3)
        result['missing_acks'] = acks
        return result
    if mode == 'late-tap':
        op('age')
        sleep(2)
    sh('logcat', '-c')
    # Lead (run 9e82f26c): tap the notification itself, so its own PendingIntent (ShellActivity with the resume
    # action, the app's flags) is what runs, as when a person taps it. Not found in the shade: recorded and failed.
    result['tap_via'] = tap_notification(sh, INTERRUPTED_TITLE, sleep)
    if result['tap_via'] != 'notification':
        sh('am', 'start', '-W', '-a', RESUME_ACTION, '-n', SHELL, t=60)
    sleep(12)
    tap = lab_logs(device)
    # Read before the status op moves LiveLabActivity to the foreground.
    result.update(tap_activity=resumed_activity(sh), tap_says=screen_says(device))
    op('status')
    status = lab_logs(device)
    result.update(tap_resumed=sent_video(tap) > 0, tap_video=sent_video(tap),
                  intent_after_tap='present' if 'intent=present' in status else 'absent' if 'op=status intent=absent' in status else 'unknown')
    op('stop')
    sleep(3)
    result['missing_acks'] = acks
    return result


LIVE_WAIT_S = 20
ISO_KILL_AFTER_S = 25
ISO_KILL_MAX_LOSS_S = 2.0


ISO_HEADROOM_SIZE = '320x180'


def iso_kill_verdict(recovered: list[dict], iso: dict | None, recorded_s: float) -> list[str]:
    """The ISO after a SIGKILL mid-take (lead): exactly one take, published as RECOVERED, decodes strictly with
    ordered pictures and no gap over 100 ms, and reaches to within ISO_KILL_MAX_LOSS_S of the kill."""
    bad = []
    if len(recovered) != 1:
        bad.append(f'{len(recovered)} takes after the kill (want 1)')
    elif recovered[0]['status'] != 'RECOVERED':
        bad.append(f"take published as {recovered[0]['status']}, not RECOVERED")
    if iso is None:
        bad.append('no recovered file to inspect')
    elif iso.get('error'):
        bad.append(f"recovered file: {iso['error']}")
    else:
        for k in ('gaps_over_100ms', 'regressions', 'repeats', 'video_packet_order_violations'):
            if iso.get(k):
                bad.append(f'ISO {k}={iso[k]}')
        if iso.get('audio_coverage_ok') is not True:
            bad.append('ISO audio coverage not confirmed')
        bad += iso_sound_holes(iso)
        span = (iso.get('picture_span_us_floor') or 0) / 1e6
        if recorded_s - span > ISO_KILL_MAX_LOSS_S:
            bad.append(f'kept {span:.1f} s of about {recorded_s:.1f} s recorded (max loss {ISO_KILL_MAX_LOSS_S} s)')
    return bad


# Lead (on 902ba909): patterns that matched in no saved run, because their case has not happened yet. Named here
# so a unit test holds each against the app's own line (LiveService.kt, ShellActivity.kt, LiveLab.kt,
# LiveServiceBackgroundTest.kt).
ALERT_CORRECTED = re.compile(r'LiveAlert\s*: corrected to=')
NOT_STARTED = re.compile(r'LiveService\s*: (?:not started|resume not started): ([^\r\n]*)')
NEEDS_REPAIR = re.compile(r'op=recover needs_repair bytes=\d+ path=(no_backup/[A-Za-z0-9_./-]+\.mp4)')
COMBINED_RAW = re.compile(r'moq_combined_iso_raw=path=([A-Za-z0-9_./-]+\.mp4)')


def pull_raw_iso(device, match, logs: Path, name: str):
    """A take that failed the app's check is kept as recorded: copy it into the uploaded logs (lead: upload the raw
    ISO on failure) so the cause can be read from the bytes. Evidence only; never fails the round by itself."""
    if not match or '..' in match.group(1):
        return None
    try:
        data = device.checked('exec-out', 'run-as', es.APP_ID, 'cat', match.group(1), timeout=120)
    except Exception as exc:  # noqa: BLE001 - evidence only
        print(f'raw ISO pull failed: {type(exc).__name__}', file=sys.stderr)
        return None
    (logs / name).write_bytes(data)
    print(f'raw ISO kept: {name} bytes={len(data)}', file=sys.stderr)
    return len(data)


def iso_kill_round(device, receiver, logs: Path, work: Path, sleep=time.sleep, iso_size: str | None = None) -> dict:
    """#1070 (lead): an abrupt end may lose a few seconds of the ISO, never the take. Live with the rig ISO from the
    lab (a normal app process: an instrumented one is force-stopped on death), SIGKILL about ISO_KILL_AFTER_S into
    the take, then the lab's recover op opens the library (recovery runs first), pull the published file and
    inspect it strictly. recorded_s is measured from the ISO's first log line to the kill (device clock)."""
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    sh('am', 'force-stop', es.APP_ID)
    sh('run-as', es.APP_ID, 'rm', '-rf', 'no_backup/iso-clips')
    sh('logcat', '-c')
    sh('input', 'keyevent', 'KEYCODE_WAKEUP'); sh('wm', 'dismiss-keyguard')
    acks = []
    op = lambda name, *extra: lab_op(device, name, *extra, sleep=sleep) or acks.append(name)
    leg = 'iso-headroom' if iso_size else 'iso-kill'
    op('start', '--es', 'receiver', receiver.base(), '--es', 'iso', '1', '--es', 'source', RECEIVER_SOURCE,
       '--es', 'token', receiver.token, '--es', 'pin', receiver.fingerprint, *(('--es', 'iso_size', iso_size) if iso_size else ()))
    live = False
    for _ in range(LIVE_WAIT_S // 2):
        sleep(2)
        if sent_video(lab_logs(device)) > 0:
            live = True
            break
    if not live:
        op('stop')
        raise cc.fail('ISO kill: never went live' + (f' (lab ops not acknowledged: {", ".join(acks)})' if acks else ''))
    began = device_now(sh)
    sleep(ISO_KILL_AFTER_S)
    pid = sh('pidof', es.APP_ID).strip().split()
    pcm = iso_pcm(device.raw('shell', 'logcat', '-d', '-s', 'LiveRig:I', timeout=30).stdout.decode('utf-8', 'replace'))
    killed_at = device_now(sh)
    killed = bool(pid) and device.raw('shell', 'run-as', es.APP_ID, 'kill', '-9', pid[0], timeout=30).returncode == 0
    sleep(3)
    leg_logcat(device, leg + '-take', logs)
    # The lab config would re-install the rig at the next start; the recover op only opens the library.
    op('recover')
    sleep(6)
    log = lab_logs(device)
    leg_logcat(device, leg, logs)
    recovered = [dict(status=m[1], bytes=int(m[2]), path=m[3]) for m in
                 re.finditer(r'op=recover clip status=(\w+) bytes=(\d+) path=(no_backup/[A-Za-z0-9_./-]+\.mp4)', log)]
    op('stop')
    pull_raw_iso(device, NEEDS_REPAIR.search(log), logs,
                 leg + '-raw.mp4')
    iso = None
    if recovered and '..' not in recovered[0]['path']:
        data = device.checked('exec-out', 'run-as', es.APP_ID, 'cat', recovered[0]['path'], timeout=120)
        clip = work / f'{leg}.mp4'
        clip.write_bytes(data)
        try:
            iso = inspect_iso.inspect(clip, True, require_ordered_video=True, size=iso_size or '1280x720')
        except ValueError as exc:
            iso = dict(error=str(exc))
        iso['bytes'] = len(data)
    # The take starts a moment after live begins; the ~2 s live wait above makes this an upper bound on loss.
    recorded_s = round(killed_at - began, 1)
    bad = ([] if killed else ['the kill could not be made']) + iso_kill_verdict(recovered, iso, recorded_s)
    v = dict(killed=killed, recorded_s=recorded_s, recovered=[{k: r[k] for k in ('status', 'bytes')} for r in recovered],
             iso=iso, iso_pcm=pcm, iso_size=iso_size or '1280x720', ok=not bad, failures=bad)
    print(f'ISO {"headroom" if iso_size else "kill"}: ' + json.dumps(v), file=sys.stderr)
    (logs / f'{leg}.json').write_text(json.dumps(v, indent=1))
    # The headroom take is evidence for lead item 3 (CPU starvation), never a verdict: the limits stay on the 720p rounds.
    if bad and not iso_size:
        raise cc.fail('; '.join(bad))
    return v


# Lead (run 51890651300): one source's unexpected throw fails that source only. Each point is armed through the lab;
# the media it does not belong to must keep counting, and its own medium must come back. 'iso' belongs to neither:
# the take fails (kept as incomplete) and live continues untouched.
FAULT_POINTS = (('iso', None), ('camera', 'video'), ('video-encoder', 'video'), ('mic', 'audio'), ('audio-encoder', 'audio'))
FAULT_WINDOW_S = 10


def sent_series(log: str) -> list[tuple[float, int, int]]:
    """(device epoch s, video, audio) from the lab's "sent" lines (logcat -v epoch)."""
    return [(float(m[1]), int(m[2]), int(m[3])) for m in
            re.finditer(r'(\d+\.\d+)\s+\d+\s+\d+ I LiveLab\s*: sent video=(\d+) audio=(\d+)', log)]


def fault_verdict(point: str, medium: str | None, series: list[tuple[float, int, int]], at: float, pid_before: str,
                  pid_after: str, fault_logged: bool) -> list[str]:
    """Pure. After the fault at device time [at]: same pid, the fault logged, every other medium counting at every
    sample (no 2 s step without new units), and the faulted medium counting again over the window's last 4 s."""
    bad = []
    if not pid_before or pid_after != pid_before:
        bad.append(f'{point}: app pid changed ({pid_before or "none"} -> {pid_after or "none"})')
    if not fault_logged:
        bad.append(f'{point}: no "source {point} failed" line (the fault never fired)')
    before = [x for x in series if x[0] <= at]
    after = [x for x in series if x[0] > at]
    if not before or len(after) < 3:
        return bad + [f'{point}: too few sent samples around the fault ({len(before)} before, {len(after)} after)']
    chain = before[-1:] + after
    for idx, name in ((1, 'video'), (2, 'audio')):
        if name == medium:
            # Back: counting again over the window's last two samples (4 s), not just more than before the fault.
            if chain[-1][idx] <= chain[-3][idx]:
                bad.append(f'{point}: {name} did not come back within {FAULT_WINDOW_S} s')
            continue
        stalls = [round(b[0] - chain[0][0], 1) for a, b in zip(chain, chain[1:]) if b[idx] <= a[idx]]
        if stalls:
            bad.append(f'{point}: {name} stopped counting at +{stalls[0]} s (it must keep going)')
    return bad


def fault_round(device, receiver, logs: Path, sleep=time.sleep) -> dict:
    """Live from the lab with the real camera, mic and the rig ISO; each fault point armed in turn (FAULT_POINTS)."""
    sh = lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')
    sh('am', 'force-stop', es.APP_ID)
    sh('logcat', '-c')
    sh('input', 'keyevent', 'KEYCODE_WAKEUP'); sh('wm', 'dismiss-keyguard')
    acks = []
    op = lambda name, *extra: lab_op(device, name, *extra, sleep=sleep) or acks.append(name)
    op('start', '--es', 'receiver', receiver.base(), '--es', 'iso', '1', '--es', 'real', '1', '--es', 'source',
       RECEIVER_SOURCE, '--es', 'token', receiver.token, '--es', 'pin', receiver.fingerprint)
    live = False
    for _ in range(LIVE_WAIT_S // 2):
        sleep(2)
        if sent_video(lab_logs(device)) > 0:
            live = True
            break
    points, bad = {}, []
    if not live:
        bad.append('never went live')
    else:
        sleep(4)
        for point, medium in FAULT_POINTS:
            pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
            at = device_now(sh)
            op('fault', '--es', 'point', point)
            sleep(FAULT_WINDOW_S)
            text = device.raw('shell', 'logcat', '-d', '-v', 'epoch', '-s', 'LiveLab:I', 'LiveFault:W', timeout=30).stdout.decode('utf-8', 'replace')
            fired = bool(re.search(r'LiveFault\s*: source ' + re.escape(point) + r' failed', text))
            now_pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
            got = fault_verdict(point, medium, sent_series(text), at, pid, now_pid, fired)
            points[point] = dict(ok=not got, failures=got)
            bad += got
            if now_pid != pid:
                break
    if live and not bad:
        bad += stress_round(device, op, sh, logs, sleep=sleep)
    fatal = leg_logcat(device, 'faults', logs)
    op('stop')
    bad += [(f if f.startswith(('NATIVE CRASH', '  native: ')) else f'FATAL EXCEPTION: {f}') for f in fatal]
    if acks:
        bad.append('lab ops not acknowledged: ' + ', '.join(acks))
    v = dict(points=points, ok=not bad, failures=bad)
    print('faults: ' + json.dumps(v), file=sys.stderr)
    (logs / 'faults.json').write_text(json.dumps(v, indent=1))
    if bad:
        raise cc.fail('; '.join(bad))
    return v


STRESS_RESTARTS = 50
STRESS_WAIT_S = 30


def stress_verdict(pid: str, now_pid: str, done: bool, before: int, after: int, native: list[str]) -> list[str]:
    """Pure (lead, run 51959080246): 50 live-encoder rebuilds with camera and ISO rebuilds mixed in, while the camera
    runs. Same process, no native crash, the series finished, and video still moving afterwards."""
    bad = []
    if native:
        bad.append(native[0])
    if now_pid != pid:
        bad.append(f'stress: the process changed ({pid or "none"} -> {now_pid or "none"})')
    elif not done:
        bad.append(f'stress: the {STRESS_RESTARTS} restarts did not finish in {STRESS_WAIT_S} s')
    elif after <= before:
        bad.append(f'stress: no video sent after the restarts (video {before} -> {after})')
    return bad


def stress_round(device, op, sh, logs: Path, sleep=time.sleep) -> list[str]:
    """Rebuild the live encoder STRESS_RESTARTS times (every 10th a camera or ISO rebuild) and check the process."""
    pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
    op('stress', '--es', 'n', str(STRESS_RESTARTS))
    done = False
    for _ in range(STRESS_WAIT_S // 2):
        sleep(2)
        if 'stress done' in sh('logcat', '-d', '-s', 'LiveLab:I'):
            done = True
            break
    sleep(6)  # Allow at least two samples after completion on the lab's two-second cadence.
    text = device.raw('shell', 'logcat', '-d', '-v', 'epoch', '-b', 'main', '-b', 'crash', '-s', 'LiveLab:I', 'libc:F', 'DEBUG:*',
                      timeout=30).stdout.decode('utf-8', 'replace')
    completed = list(re.finditer(rf'^\s*\d+\.\d+\s+{re.escape(pid)}\s+\d+ I LiveLab\s*: '
                                 rf'stress done n={STRESS_RESTARTS}\s*$', text, re.M))
    done = done and bool(completed)
    post = text[completed[-1].end():] if done else ''
    own_lines = re.findall(rf'^ *\d+\.\d+\s+{re.escape(pid)}\s+\d+ I LiveLab[^\n]*', post, re.M)
    series = sent_series('\n'.join(own_lines))
    before, after = (series[-2][1], series[-1][1]) if len(series) >= 2 else (0, 0)
    native = [f for f in fatal_lines(text) if f.startswith('NATIVE CRASH')]
    now_pid = (sh('pidof', es.APP_ID).strip().split() or [''])[0]
    got = stress_verdict(pid, now_pid, done, before, after, native)
    (logs / 'stress.json').write_text(json.dumps(dict(pid_same=now_pid == pid, done=done, video_before=before,
                                                      video_after=after, post_stress_samples=len(series), failures=got), indent=1))
    print('stress: ' + json.dumps(dict(done=done, video=[before, after], failures=got)), file=sys.stderr)
    return got


def round_verdict(kill: str, live: bool, killed: bool) -> str:
    """'not tested' when the kill could not be made (lmk: a foreground service is not killable with `am kill` on this
    image), so a report can never read it as passed. Otherwise require_kill decides."""
    if kill == 'lmk' and live and not killed:
        return 'not tested (the image could not kill a foreground service)'
    return 'checked'


def not_live_state(sh, log: str, kill: str) -> dict:
    """Why the lab never sent: its own lines, the system's, and whether the process and service exist."""
    own = [re.sub(r'^\s*\d+\.\d+\s+\d+\s+\d+\s+', '', l)[:200] for l in log.splitlines()
           if re.search(r'LiveLab|LiveAlert', l) and not re.search(r'op=\w+ ack=', l)][-12:]  # acks are plumbing
    am = [re.sub(r'^\s*\d+\.\d+\s+', '', l)[:200] for l in log.splitlines()
          if 'ActivityManager' in l and es.APP_ID in l][:12]
    services = sh('dumpsys', 'activity', 'services', es.APP_ID)
    return dict(live_before_kill=False, kill=kill, killed=False, app_pid=sh('pidof', es.APP_ID).strip() or None,
                lab_lines=[redact(l) for l in own], am_lines=am,
                live_service_running='LiveService' in services,
                foreground='isForeground=true' in services)


def require_kill(rounds: dict) -> list[str]:
    """The watchdog alone must alert within ALERT_MAX_S of a SIGKILL; a tap inside the window resumes, after it
    does not. The lmk round must go live, but a foreground service may resist that kill."""
    if set(rounds) == {'skipped'}:
        return []
    bad = [f'{mode}: missing required kill round' for mode in ('sigkill', 'lmk', 'late-tap') if mode not in rounds]
    for mode, r in rounds.items():
        if mode == 'skipped':
            bad.append('cannot skip part of the kill qualification')
            continue
        if not r.get('live_before_kill'):
            bad.append(f'{mode}: the lab never went live (pid={r.get("app_pid")}, '
                       f'service={r.get("live_service_running")}, lab={r.get("lab_lines")}, am={r.get("am_lines")})')
            continue
        if mode == 'lmk' and not r['killed']:
            continue  # Live but not killable: report as not tested.
        if not r['killed']:
            bad.append(f'{mode}: not killed while live (killed=False)')
            continue
        if r.get('alert_before_kill'):
            bad.append(f'{mode}: an interrupted alert was posted while still live, before the kill (false alarm)')
        if r['watchdog_posted_s'] is not None and r['watchdog_posted_s'] < 0:
            bad.append(f'{mode}: watchdog alert {r["watchdog_posted_s"]}s before the kill on the device clock')
        if r['watchdog_posted_s'] is None or r['watchdog_posted_s'] > ALERT_MAX_S:
            bad.append(f'{mode}: watchdog did not alert within {ALERT_MAX_S}s (after={r["watchdog_posted_s"]}, '
                       f'sticky={r["sticky_posted_s"]})')
        if r.get('tap_resumed') is not False or r.get('intent_after_tap') != 'absent':
            bad.append(f'{mode}: interruption tap must not restart publishing and must clear the intent')
        bad += late_tap_problems(r, mode)
    return bad


ALERT_WAIT_S = 15
ALERT_MAX_S = 5



def exit_reason(dump: str) -> str | None:
    """The newest ApplicationExitInfo reason of the app in `dumpsys activity exit-info` (e.g. SIGNALED)."""
    m = re.search(r'reason=\d+ \(([A-Z_]+)\)', dump)
    return m.group(1) if m else None


RECV_MAX_GAP_S = 3  # outside the network loss, no event may silence the receiver for longer than this
RECV_RECOVER_S = 30  # after the network returns, media must arrive again within this


def network_gap_failures(recv: dict[int, tuple[int, int]], events: list[dict], receiver_log: str = '') -> list[str]:
    """Require a receiver gap, not just successful commands. This does not establish outage duration."""
    off = next((e for e in events if e['event'] == 'network-off'), None)
    on = next((e for e in events if e['event'] == 'network-on'), None)
    if off is None or on is None:
        return ['network cut: missing command timing']
    # A delayed receiver tick can leave a bucket empty. Require explicit silence or a recorded session close.
    start = (off['applied_ms'] + 999) // 1000
    end = on['started_ms'] // 1000
    if any(recv.get(s) == (0, 0) for s in range(start, end)):
        return []
    for stamp in re.findall(r'^RECV-SESSION source=\S+ session=\d+ lease=\S+ close unix_ms=(\d+)\b', receiver_log, re.M):
        sec = int(stamp) // 1000
        if start <= sec < end and sec not in recv:
            return []
    return ['network-off: no silent receiver sample or session close in the cut']


def require_receiver(rows: list[dict]) -> list[str]:
    """The owner's rule, judged where it matters: at the receiver. Returns the failures. The network-off window is
    the one gap allowed; at network-on, media must be back within RECV_RECOVER_S."""
    bad = []
    for r in rows:
        if r['event'] == 'network-off' or r['event'].startswith('path-dead-'):
            continue
        if r['event'] == 'network-on' or r['event'].startswith('path-restored-'):
            if r['still_silent_at_end'] or r['longest_gap_s'] > RECV_RECOVER_S:
                bad.append(f"{r['event']}: media back only after {r['longest_gap_s']}s")
        elif r['longest_gap_s'] > RECV_MAX_GAP_S or r['still_silent_at_end']:
            bad.append(f"{r['event']}: receiver gap {r['longest_gap_s']}s")
    return bad


# Owner rule (#1156): nothing may lower the frame rate. The background leg's LiveRig sends 640x360 at 30 fps
# (LiveServiceBackgroundTest); heat and battery steps give up bitrate and size, never the rate. Run 714f593c sent 15 fps
# through thermal-critical and battery-12 and passed: nothing checked the rate.
BG_FPS = 30
FULL_RATE_EVENTS = ('thermal-critical', 'battery-12')
# The background leg also checks the nearly empty levels (lead, #1070: battery never ends a broadcast).
BG_FULL_RATE_EVENTS = FULL_RATE_EVENTS + ('battery-5', 'battery-1')
# AAC at 48 kHz is 46.875 frames a second; sound must keep flowing through every named event too.
FULL_RATE_AUDIO_MIN = 44
# The step rebuilds the encoder: the first seconds after the event may dip; the rest must run at the full rate.
FULL_RATE_SETTLE_S = 3
FULL_RATE_LOW_MAX_S = 2


# Frames the window may lack before it counts as frames missing: arrival seconds at the window's two edges.
FULL_RATE_MISSING_MAX = 2
STAGES_LINE = re.compile(r'^\s*(\d+\.\d+)\s.*LiveStages\s*: stages period_ms=(\d+) stages=(\S*)', re.M)
FOREIGN_CRASH = re.compile(r'^\s*(\d+\.\d+)\s.*(?:AndroidRuntime: Process: ([\w.:]+)|Process ([\w.:]+) \(pid \d+\) has died)', re.M)


def rate_causes(app_log: str, start_s: float, end_s: float) -> list[str]:
    """Pure (lead): what the app's own log says about a window with frames missing. Every camera period overlapping
    it adds its live_no_input (the encoder had no free input: the frame was refused), and another process crashing
    or dying in it is named. A cause explains a failure; it never turns one into a pass."""
    no_input = 0
    for m in STAGES_LINE.finditer(app_log):
        end = float(m[1]); begin = end - int(m[2]) / 1000
        if end >= start_s and begin < end_s:
            n = re.search(r'(?:^|;)live_no_input=(\d+)', m[3])
            no_input += int(n[1]) if n else 0
    out = [f'the encoder had no free input {no_input}x (frames refused)'] if no_input else []
    seen = set()
    for m in FOREIGN_CRASH.finditer(app_log):
        proc = m[2] or m[3]
        if start_s - 3 <= float(m[1]) < end_s and proc.split(':')[0] != es.APP_ID and proc not in seen:
            seen.add(proc)
            out.append(f'{proc} crashed or died at {float(m[1]) - start_s:+.1f} s (not ours)')
    return out


def background_bounds(output: str, offset_ms: int) -> tuple[int, int] | None:
    """Use the instrument's first send and last tick, not unrelated receiver sessions or nominal worker times."""
    ticks = [(int(m[1]) - offset_ms, int(m[2])) for m in re.finditer(
        r'^INSTRUMENTATION_STATUS: moq_bg_tick=.*?unix_ms=(\d+),video=(\d+)', output, re.M)]
    first = next((ms for ms, video in ticks if video), None)
    return (first // 1000 + FULL_RATE_SETTLE_S, ticks[-1][0] // 1000) if first is not None else None


def require_full_rate(seconds: dict[int, tuple[int, int]], events: list[dict], fps: int = BG_FPS,
                      names=FULL_RATE_EVENTS, app_log: str = '',
                      bounds: tuple[int, int] | None = None) -> tuple[list[dict], list[str]]:
    """Receiver video frames a second within each named event's window (to the next event), after the settle: the
    median must be at least fps - 1 and at most FULL_RATE_LOW_MAX_S seconds may fall below 80 % of fps. Returns
    (rows, failures). A named event that was not run, or a window with no receiver seconds, is a failure.
    Beside those limits (lead, run 51965818828): frames missing = fps x seconds - frames received over the window;
    more than FULL_RATE_MISSING_MAX fails, with its cause from [app_log] (rate_causes). uneven_s = seconds under 80 %
    whose deficit the next or previous second makes up (late, not lost); reported. Arrival seconds cannot tell more:
    the receiver's media-time line (RECV-MEDIA) will. With host-clock bounds, check the entire background leg
    instead of just the named events."""
    rows, bad = [], []
    windows = []
    jitter = receiver_jitter(seconds, fps)
    if bounds is not None:
        # Host seconds. Only omit the bucket straddling a cut, the cut itself and bounded reacquisition.
        # Do not grant another three free seconds at every UI action. Keep the existing governor rebuild settle.
        start, stop = bounds
        settle_until = start
        for i, e in enumerate(events):
            name = e['event']
            if name == 'network-off' or name.startswith('path-dead-'):
                continue
            end = stop if i + 1 == len(events) else events[i + 1]['unix_ms'] // 1000
            if i + 1 < len(events):
                following = events[i + 1]
                if following['event'] == 'network-off' or following['event'].startswith('path-dead-'):
                    end = following['started_ms'] // 1000
            at = e['unix_ms'] // 1000
            if i == 0 and start < min(at, stop):
                windows.append(('startup', start, min(at, stop)))
            if name == 'network-on' or name.startswith('path-restored-'):
                back = next((s for s in range(at + 1, min(stop, end + 1, at + RECV_RECOVER_S + 1))
                             if min(seconds.get(s, (0, 0))) > 0), None)
                if back is None:
                    bad.append(f'{name}: no full receiver second within {RECV_RECOVER_S}s')
                    continue
                settle_until = back + FULL_RATE_SETTLE_S
            elif name in BG_FULL_RATE_EVENTS + SAVER_EVENTS:
                at += FULL_RATE_SETTLE_S
            if settle_until >= end and end < stop:
                continue  # rate checks resume in the next noncut window after the same settle
            windows.append((name, max(at, settle_until), min(end, stop)))
    for name in (names if bounds is None else ()):
        i = next((k for k, e in enumerate(events) if e['event'] == name and e.get('unix_ms')), None)
        if i is None:
            windows.append((name, None, None))
            continue
        start = events[i]['unix_ms'] // 1000 + FULL_RATE_SETTLE_S
        end = events[i + 1]['unix_ms'] // 1000 if i + 1 < len(events) and events[i + 1].get('unix_ms') else start + 20
        windows.append((name, start, end))
    for name, start, end in windows:
        if start is None:
            bad.append(f'{name}: not run, the frame rate was not checked')
            continue
        if bounds is not None:
            silent = [s for s in range(start, end) if s not in jitter and min(seconds.get(s, (0, 0))) <= 0]
            if silent:
                bad.append(f'{name}: missing or silent receiver seconds {silent[:5]}')
        video = [seconds[sec][0] for sec in range(start, end) if sec in seconds]
        if not video:
            bad.append(f'{name}: no receiver seconds, the frame rate was not checked')
            continue
        median = sorted(video)[len(video) // 2]
        low = sum(1 for v in video if v < 0.8 * fps)
        audio = [seconds[sec][1] for sec in range(start, end) if sec in seconds]
        audio_median = sorted(audio)[len(audio) // 2]
        # Charge the adjacent rows for the observed interval, not two whole seconds. Frame totals are unchanged.
        # If the skipped label ends this window, the next window owns the following row and its excess time.
        expected_ms = sum(1000 if sec not in jitter else 0 for sec in range(start, end))
        expected_ms += sum(gap - 1000 for s, gap in jitter.items() if start <= s + 1 < end)
        expected = round(fps * expected_ms / 1000)
        missing = max(0, expected - sum(video))
        uneven = sum(1 for k, v in enumerate(video) if v < 0.8 * fps and any(
            0 <= j < len(video) and v + video[j] >= 2 * fps - 1 for j in (k - 1, k + 1)))
        causes = rate_causes(app_log, start, end) if missing > FULL_RATE_MISSING_MAX or low else []
        rows.append(dict(event=name, seconds=len(video), median_fps=median, low_s=low, min_fps=min(video),
                         audio_median=audio_median, frames_missing=missing, uneven_s=uneven, causes=causes))
        why = f" (cause: {'; '.join(causes)})" if causes else ''
        if median < fps - 1 or low > FULL_RATE_LOW_MAX_S:
            bad.append(f'{name}: video at {median} fps (median), {low} s below {int(0.8 * fps)} fps; '
                       f'the rate must stay {fps} (#1156){why}')
        if missing > FULL_RATE_MISSING_MAX:
            bad.append(f'{name}: {missing} frames missing of {expected} over {expected_ms / 1000:g} s{why}')
        if audio_median < FULL_RATE_AUDIO_MIN:
            bad.append(f'{name}: sound at {audio_median} frames/s (median), under {FULL_RATE_AUDIO_MIN}: the broadcast '
                       f'must keep its sound')
    return rows, bad


DEVICE_LINE = re.compile(r'^\s*(\d+\.\d+)\s.*LiveService\s*: device battery=(\d+) plugged=(true|false) thermal=(-?\d+) '
                         r'step=(\w+) warning=(\S+)', re.M)
STEPS = ('FULL', 'LOWER_BITRATE', 'LOWER_RESOLUTION', 'LOWEST_RESOLUTION', 'AUDIO_ONLY')
# Lead (runs 51965818828, 51983225529): what the app must have seen and done after each battery event, from its own
# log line: (level, plugged, the step it must be at before, the exact step after, the warning shown). The step
# before proves the battery itself caused the change (heat's step held for 60 s had hidden it): 12 % is half size
# (DeviceGovernor: <= 15 %), 5 % the lowest (<= 10 %). 5 % announces only the lowest of 10 and 5.
BATTERY_EXPECT = {
    'battery-12': (12, False, 'FULL', 'LOWER_RESOLUTION', '12'),
    'battery-5': (5, False, 'LOWER_RESOLUTION', 'LOWEST_RESOLUTION', '5'),
    'battery-1': (1, False, 'LOWEST_RESOLUTION', 'LOWEST_RESOLUTION', '1'),
    'battery-reset': (None, True, None, None, '-'),
}
BATTERY_SEEN_S = 4  # the service reads the device facts once a second
SAVER_EVENTS = ('saver-on',)


def step_report(log: str, seconds: dict[int, tuple[int, int]], fps: int = BG_FPS) -> list[dict]:
    """Pure (lead): every live encoder built after the first (a size step or a rebuild), with the receiver's frames
    missing from 1 s before to 3 s after it, and the hand-off's gap_us when it was make before break (None: break then
    make). Reported for every step; frames missing in the leg fail through require_full_rate and size_handoffs."""
    enc = [(float(m[1]), m[2]) for m in re.finditer(r'^\s*(\d+\.\d+)\s.*LiveCamera\s*: encoder \S+ (\d+x\d+)@\d+', log, re.M)]
    hand = [(float(m[1]), int(m[3])) for m in HANDOFF_LINE.finditer(log)]
    times = lambda pat: [float(m[1]) for m in re.finditer(r'^\s*(\d+\.\d+)\s.*' + pat, log, re.M)]
    failed, btm = times(r'LiveRig\s*: size step to \d+x\d+ failed'), times(r'LiveRig\s*: size step to \d+x\d+ break then make')
    rebuilt = times(r'LiveRig\s*: (?:video encoder failed|lab restart encoder)')
    rows = []
    for at, size in enc[1:]:
        a = int(at) - 1
        got = [seconds[k][0] for k in range(a, a + 5) if k in seconds]
        gap = next((g for t, g in hand if at <= t <= at + 3), None)
        # What this encoder was (lead: fail when an expected step has no line): a hand-off, a step that kept the
        # working encoder, break then make, or the rebuild after a failure (within the restart backoff).
        how = ('handoff' if gap is not None else
               'kept_old' if any(at <= t <= at + 3 for t in failed) else
               'break_then_make' if any(at - 1 <= t <= at for t in btm) else
               'rebuild' if any(at - REBUILD_WINDOW_S <= t <= at for t in rebuilt) else None)
        rows.append(dict(at=at, size=size, how=how, gap_us=gap,
                         receiver_frames_missing=max(0, fps * 5 - sum(got)) if got else None))
    return rows


# The rig's longest restart backoff before an encoder is built again (PartRestarter).
REBUILD_WINDOW_S = 70


def step_problems(rows: list[dict]) -> list[str]:
    """Pure: every encoder after the first must be explained by the app's own line (step_report's [how])."""
    return [f"encoder {r['size']} at {r['at']}: no hand-off, kept-old, break-then-make or rebuild line explains it"
            for r in rows if r['how'] is None]


def battery_proof(log: str, events: list[dict]) -> tuple[list[dict], list[str]]:
    """Pure: for each battery event, the app's own 'device battery=' line within BATTERY_SEEN_S after it (device
    clock: host time + the event's measured offset). The level it saw, power, the step it chose and the warning it
    showed must match [BATTERY_EXPECT]; a missing line is a failure (the battery logic was not proven)."""
    lines = [(float(m[1]), int(m[2]), m[3] == 'true', int(m[4]), m[5], m[6]) for m in DEVICE_LINE.finditer(log)]
    rows, bad = [], []
    for name, (level, plugged, before, after, warning) in BATTERY_EXPECT.items():
        ev = next((e for e in events if e['event'] == name and e.get('unix_ms')), None)
        if ev is None:
            bad.append(f'{name}: not run, the battery logic was not checked')
            continue
        at = ev['unix_ms'] / 1000 + (ev.get('offset_ms') or 0) / 1000
        hit = next((l for l in lines if at - 0.5 <= l[0] <= at + BATTERY_SEEN_S and (level is None or l[1] == level)
                    and l[2] == plugged), None)
        if hit is None:
            bad.append(f'{name}: the app never saw battery={level if level is not None else "any"} plugged={plugged} '
                       f'within {BATTERY_SEEN_S} s')
            rows.append(dict(event=name, seen=None))
            continue
        prior = next((l for l in reversed(lines) if l[0] < at - 0.5), None)
        row = dict(event=name, after_s=round(hit[0] - at, 2), battery=hit[1], plugged=hit[2],
                   step_before=prior[4] if prior else None, step=hit[4], warning=hit[5])
        rows.append(row)
        if before is not None and (prior is None or prior[4] != before):
            bad.append(f'{name}: step before was {prior[4] if prior else "unknown"}, {before} expected: the battery '
                       f'did not cause the change')
        if after is not None and hit[4] != after:
            bad.append(f'{name}: step {hit[4]}, {after} expected')
        if hit[4] == 'AUDIO_ONLY':
            bad.append(f'{name}: the picture was taken away (AUDIO_ONLY); battery never does that')
        if hit[5] != warning:
            bad.append(f'{name}: warning {hit[5]!r}, {warning!r} expected')
    return rows, bad


HANDOFF_LINE = re.compile(r'^\s*(\d+\.\d+)\s.*LiveRig\s*: size step handed over in (\d+) ms gap_us=(-?\d+) forced=(true|false)', re.M)


def size_handoffs(log: str, fps: int = BG_FPS) -> tuple[list[dict], list[str]]:
    """Pure (lead, #1070 rule 4): each make-before-break size step from the app's line. frames_missing is the media
    time from the old encoder's last unit to the new one's first, in frame intervals, less one; zero is the goal and
    anything more fails. A forced hand-off (the old encoder stalled) is reported. Device steps that never logged a
    hand-off (break then make: one codec instance only) are not judged here; the receiver rate checks still apply."""
    rows, bad = [], []
    frame_us = 1_000_000 / fps
    # Reported, never a pass or a failure by themselves: a step kept the working encoder (and retries), or changed
    # only the bitrate in place. The receiver checks judge what was sent meanwhile.
    for m in re.finditer(r'^\s*(\d+\.\d+)\s.*LiveRig\s*: size step to (\d+x\d+) failed \(([^)]*)\); kept (\d+x\d+)', log, re.M):
        rows.append(dict(at=float(m[1]), kept=m[4], wanted=m[2], why=m[3]))
    for m in re.finditer(r'^\s*(\d+\.\d+)\s.*LiveRig\s*: step (\w+) bitrate (\d+) in place', log, re.M):
        rows.append(dict(at=float(m[1]), step=m[2], bitrate_in_place=int(m[3])))
    for m in HANDOFF_LINE.finditer(log):
        missing = max(0, round(int(m[3]) / frame_us) - 1)
        rows.append(dict(at=float(m[1]), overlap_ms=int(m[2]), gap_us=int(m[3]), frames_missing=missing,
                         forced=m[4] == 'true'))
        if missing:
            bad.append(f'size step at {m[1]}: {missing} frame(s) missing across the hand-off (gap {m[3]} us'
                       f'{", forced" if m[4] == "true" else ""})')
    rows.sort(key=lambda r: r['at'])
    return rows, bad


def run_background(device, fingerprint: str, logs: Path, run_instrument=None, events=None, sleep=time.sleep,
                   receiver_text=lambda: '', receiver=None) -> dict:
    """Start the live service publishing, then drive the device through the events while it runs."""
    run_instrument = run_instrument or instrument
    full_schedule = events is None
    events = events if events is not None else bg_events()
    # Android 14+ refuses a camera/microphone foreground service without the runtime grants, as on a phone where the
    # user already allowed them. The test opens the launcher first (am instrument restarts the app process, so the
    # script cannot), so the start comes from a visible app as after the user's tap.
    for perm in ('CAMERA', 'RECORD_AUDIO', 'POST_NOTIFICATIONS'):
        device.raw('shell', 'pm', 'grant', es.APP_ID,
                   'android.permission.' + perm, timeout=30)
    result: dict = {}
    if receiver is not None:
        fingerprint, receiver_text = receiver.fingerprint, receiver.text
    worker = threading.Thread(target=lambda: result.setdefault(
        'out', run_instrument(device, 'background', fingerprint, [], receiver) if receiver is not None
        else run_instrument(device, 'background', fingerprint, [])), daemon=True)
    began = time.monotonic()
    worker.start()
    done = []
    for at, label, cmds in events:
        sleep(max(0.0, at - (time.monotonic() - began)))
        clk = clock_offset(lambda: device_now(lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')))
        started_ms = int(time.time() * 1000)
        codes = []
        applied_ms = None
        for cmd in cmds:
            if cmd[0] == '__emu__':
                r = device.raw('emu', *cmd[1:], timeout=30)
            elif cmd[0].startswith('__host__:'):
                r = host_run(['sudo', '-n', cmd[0].split(':', 1)[1], *cmd[1:]])
            elif cmd[0] == '__tasks__':
                listing = device.raw('shell', 'am', 'stack', 'list', timeout=30).stdout.decode('utf-8', 'replace')
                ids = app_task_ids(listing)
                r = subprocess.CompletedProcess([], 0 if ids else 1)
                for task in ids:
                    # `am stack remove` takes a root task id on API 30+; `am task remove` is the per-task form.
                    r = device.raw('shell', 'am', 'task', 'remove', task, timeout=30)
                    if r.returncode != 0:
                        r = device.raw('shell', 'am', 'stack', 'remove', task, timeout=30)
            else:
                r = device.raw('shell', *cmd, timeout=30)
            codes.append(r.returncode)
            if applied_ms is None:
                applied_ms = int(time.time() * 1000)
        # applied_ms: the first command has returned (for a path cut, the IPv4 rule is in place by then). Evidence only
        # (run 775f24d0, path-dead-20 at 2022 ms): the rule lands somewhere between started_ms and applied_ms, so the
        # verdict stays on started_ms, the stricter clock; ms_after_applied shows how much of it was the host.
        done.append(dict(t=at, event=label, exit=codes, unix_ms=int(time.time() * 1000), started_ms=started_ms,
                         applied_ms=applied_ms or started_ms, **clk))
        print(f'background event t={at}s {label} exit={codes} offset_ms={clk["offset_ms"]} '
              f'clock_error_ms={clk["clock_error_ms"]} started_ms={started_ms} '
              f'applied_ms={applied_ms or started_ms}', file=sys.stderr, flush=True)
    worker.join(timeout=bg_seconds(events) + 240)
    leg_log(device, 'background', logs)
    out = result.get('out', '')
    (logs / 'background-instrumentation.log').write_text(redact(out))
    verdict = bg_verdict(out, events, NET_LOSS_S)
    verdict['events'] = done
    verdict['state_change'] = state_changes(out, done)
    verdict['path_cuts'] = path_cuts(out, done)
    verdict['unproven_outside_cuts'] = unproven_outside_cuts(out, done)
    for row in verdict['path_cuts']:
        print('path cut ' + ' '.join(f'{k}={v}' for k, v in row.items()), file=sys.stderr)
    for row in verdict['state_change']:
        print('state change ' + ' '.join(f'{k}={v}' for k, v in row.items()), file=sys.stderr)
    # Receiver evidence: per-second media as received, when the receiver prints it (moq-ingest RECV-SECOND). The
    # pinned probe does not; then the verdict above rests on sender counters only, and says so.
    receiver_log = receiver_text()
    recv = receiver_seconds(receiver_log)
    verdict['evidence'] = 'real moq-ingest receiver (RECV-SECOND)' if receiver is not None else 'probe: sender counters'
    verdict['receiver'] = event_gaps(recv, done) if recv else 'none: receiver prints no per-second lines'
    for row in verdict['receiver'] if recv else []:
        w = row['worst'] or {}
        print(f"receiver {row['event']}: longest_gap_s={row['longest_gap_s']} recovered_after_s={row['recovered_after_s']}"
              f" video_low_s={row['video_low_s']}/{row['video_nominal']}fps audio_low_s={row['audio_low_s']}"
              f" worst=+{w.get('at_s')}s:v{w.get('video')}/a{w.get('audio')} steady_after_s={row['steady_after_s']}"
              f"{' STILL SILENT' if row['still_silent_at_end'] else ''}", file=sys.stderr)
    verdict['process_kill'] = kill_and_check_resume_offer(device, fingerprint, receiver=receiver)
    verdict['promise'] = promise_round(device, fingerprint, receiver)
    print('foreground promise: ' + json.dumps(verdict['promise']), file=sys.stderr)
    for mode, r in verdict['process_kill'].items():
        print(f'process kill {mode}: ' + (' '.join(f'{k}={v}' for k, v in r.items() if k != 'am_lines')
                                          if isinstance(r, dict) else str(r)), file=sys.stderr)
        for line in (r.get('am_lines', []) if isinstance(r, dict) else []):
            print(f'process kill {mode} am: {line}', file=sys.stderr)
    if receiver is not None:
        verdict['delivery'] = delivery(out, receiver_text(), done, NET_LOSS_S, offset_ms=median_offset(done))
        d = verdict['delivery']
        print('delivery (outside the network cut, received = decoded at the receiver, not heard): ' +
              ' '.join(f'{k}={v}' for k, v in d.items()), file=sys.stderr)
    kill_bad = require_kill(verdict['process_kill'])
    kill_bad += promise_problems(verdict['promise'])
    kill_bad += [p for p in (clock_problem(e) for e in done) if p]
    kill_bad += [f"{r['event']}: " + (r['why'] if r.get('why') else f"live screen left Sending after {r['ms']} ms (max {STATE_CHANGE_MAX_MS})")
                 for r in verdict['state_change'] if not r['ok']]
    kill_bad += [f"{r['cut_s']} s dead path: not ridden out on the same connection ({r})"
                 for r in verdict['path_cuts'] if r.get('same_connection') is False]
    receiver_bad = require_receiver(verdict['receiver']) if recv else (['receiver printed no per-second lines']
                                                                       if receiver is not None else [])
    try:
        app_log = (logs / 'logcat-background.log').read_text()
    except OSError:
        app_log = ''
    verdict['battery'], battery_bad = battery_proof(app_log, done)
    print('battery as the app saw it: ' + json.dumps(verdict['battery']), file=sys.stderr)
    kill_bad += battery_bad
    if full_schedule:
        kill_bad += network_command_failures(done, background=True)
    kill_bad += thermal_effect_failures(app_log, done)
    verdict['size_handoffs'], handoff_bad = size_handoffs(app_log)
    print('size steps (make before break): ' + json.dumps(verdict['size_handoffs']), file=sys.stderr)
    kill_bad += handoff_bad
    if recv:
        receiver_bad += network_gap_failures(recv, done, receiver_log)
        bounds = background_bounds(out, median_offset(done)) if full_schedule else None
        if full_schedule and bounds is None:
            receiver_bad.append('no timestamped sender ticks for the background frame rate')
        verdict['full_rate'], rate_bad = require_full_rate(recv, done, names=BG_FULL_RATE_EVENTS + SAVER_EVENTS,
                                                          app_log=app_log, bounds=bounds)
        verdict['steps'] = step_report(app_log, recv)
        for row in verdict['steps']:
            print('step ' + ' '.join(f'{k}={v}' for k, v in row.items()), file=sys.stderr)
        kill_bad += step_problems(verdict['steps'])
        print('background receiver frame rate: ' + json.dumps(verdict['full_rate']), file=sys.stderr)
        receiver_bad += rate_bad
    d = verdict.get('delivery')
    if d is not None and (not d.get('judged') or not d.get('audio_ok')):
        receiver_bad.append(f"audio delivery {d.get('audio_received')}/{d.get('audio_sent')} = {d.get('audio_ratio')} "
                            f"(min {DELIVERY_MIN}), skipped {d.get('skipped')}, edge seconds {d.get('edge_seconds')} (max {DELIVERY_EDGE_MAX_S})"
                            if d.get('judged') else
                            f"audio delivery not judged: {d.get('why')}")
    if receiver_bad:
        raise cc.fail('background leg at the receiver: ' + '; '.join(receiver_bad))
    if kill_bad:
        raise cc.fail('process kill: ' + '; '.join(kill_bad))
    if verdict['silent_seconds'] or not verdict['recovered']:
        raise cc.fail(f'background leg: media stopped outside the network loss: {verdict["silent_seconds"][:20]} '
                      f'recovered={verdict["recovered"]}')
    inst = instrument_result(out, BG_METHODS['background'])
    if inst:
        raise cc.fail('background leg instrumentation: ' + '; '.join(inst))
    return verdict


def leg_log(device, name: str, logs: Path) -> list[str]:
    """Per-leg logcat (then cleared for the next leg); never raises: a fake device in tests has no logcat."""
    try:
        return leg_logcat(device, name, logs)
    except Exception as exc:
        print(f'logcat [{name}]: {type(exc).__name__}', file=sys.stderr)
        return []


def network_command_failures(events: list[dict], background: bool = False) -> list[str]:
    bad = []
    required = (('lock', 'unlock', 'home', 'recents-swipe', 'activity-recreate', 'rotate', 'rotate-back',
                 'doze', 'doze-end', 'thermal-critical', 'thermal-reset', 'battery-12', 'battery-5',
                 'battery-1', 'battery-reset', 'saver-on', 'saver-off', 'call', 'call-end') if background else ())
    required += ('network-off', 'network-on')
    for label in required:
        matches = [e for e in events if e['event'] == label]
        if len(matches) != 1 or not matches[0].get('exit') or any(code != 0 for code in matches[0]['exit']):
            bad.append(f'{label}: command success not recorded')
    return bad


THERMAL_CRITICAL_LINE = re.compile(r'^\s*(\d+\.\d+)\s.*LiveService\s*: device battery=\d+ plugged=(?:true|false) thermal=4\b', re.M)


def thermal_effect_failures(log: str, events: list[dict]) -> list[str]:
    """Require an app log record of critical thermal state after the command succeeds."""
    event = next((e for e in events if e['event'] == 'thermal-critical'), None)
    if event is None or not event.get('exit') or any(code != 0 for code in event['exit']):
        return []
    at = (event.get('unix_ms', 0) + (event.get('offset_ms') or 0)) / 1000
    if not any(float(m[1]) >= at - 0.5 for m in THERMAL_CRITICAL_LINE.finditer(log)):
        return ['thermal-critical: app log did not confirm thermal=4']
    return []


def run_legs(device, probe: Probe, start, logs: Path, run_instrument=None, settle: float = 2.0, background=None,
             renew_refill: Path | None = None) -> tuple:
    """Play then publish on one booted device. Publish runs whatever play did, and both results are reported;
    any failure fails the run. `start()` starts the probe (fresh tickets) and returns (fingerprint, tickets)."""
    run_instrument = run_instrument or instrument
    failures, play, publish, summary = [], None, None, None
    fingerprint, tickets = start()
    play_out = run_instrument(device, 'play', fingerprint, tickets[:6])
    leg_log(device, 'play', logs)
    (logs / 'play-instrumentation.log').write_text(redact(play_out))
    print('play stages:', stages(play_out, 'moq_play_stage'), file=sys.stderr)
    for line in diagnostics(play_out):
        print(line, file=sys.stderr)
    try:
        play = parse_status(play_out, 'moq_play', TEST_METHODS['play'])
    except es.Fail as exc:
        failures.append(f'play: {exc}')
    # Renewal: >= 3 minutes on tickets minted seconds before each acquire, with the fault windows (lead, #1070).
    renew_out = ''
    if renew_refill is not None:
        with RefillForwarder(device, renew_refill):
            renew_out = run_instrument(device, 'renew', fingerprint, [])
        leg_log(device, 'renew', logs)
        (logs / 'renew-instrumentation.log').write_text(redact(renew_out))
        for line in re.findall(r'moq_renew[a-z_]*=[^\r\n]*', renew_out):
            print('renew: ' + line, file=sys.stderr)
        try:
            renew = parse_status(renew_out, 'moq_renew', TEST_METHODS['renew'])
        except es.Fail as exc:
            renew = None
            failures.append(f'renew: {exc}')
    # Publish needs no ticket (`probe-publish=1`), so the same probe serves it even after a long play leg.
    publish_out = run_instrument(device, 'publish', fingerprint, [])
    leg_log(device, 'publish', logs)
    (logs / 'publish-instrumentation.log').write_text(redact(publish_out))
    print('publish stages:', stages(publish_out, 'moq_publish_stage'), file=sys.stderr)
    try:
        publish = parse_status(publish_out, 'moq_publish', TEST_METHODS['publish'])
    except es.Fail as exc:
        failures.append(f'publish: {exc}')
    time.sleep(settle)
    try:
        summary = parse_summary(probe.text())
        require_publish(summary)
    except es.Fail as exc:
        failures.append(f'probe: {exc}')
    bg = None
    if background is not None:
        try:
            bg = background(fingerprint)
            failures.extend(network_command_failures((bg or {}).get('events', [])))
        except es.Fail as exc:
            failures.append(f'background: {exc}')
    print('results:', json.dumps(dict(play=play, publish=publish, renew=renew if renew_refill is not None else None,
                                      probe_summary=summary, background=bg,
                                      failures=failures)), file=sys.stderr)
    if failures:
        raise cc.fail('; '.join(failures))
    # Record command timing, not inferred network availability. Keep diagnostics out of success evidence.
    window = [{key: event[key] for key in ('event', 'started_ms', 'applied_ms', 'exit')}
              for event in (bg or {}).get('events', []) if event['event'] in ('network-off', 'network-on')]
    return play, publish, summary, window


def collect(binary: Path, work: Path, logs: Path, receiver_binary: Path | None = None) -> dict:
    sdk = Path(os.environ['ANDROID_HOME'])
    if not all(cs.port_free(port) for port in (5037, cs.ADB_PORT, *cs.CONSOLE_PORTS)):
        raise cc.fail('refusing to use an existing adb server or emulator')
    h264, aac = media(work)
    os.environ['ANDROID_AVD_HOME'] = str(work / 'avd')
    (work / 'avd').mkdir()
    subprocess.run([str(sdk / 'cmdline-tools/latest/bin/avdmanager'), 'create', 'avd', '-n', AVD,
                    '-k', iso.PROFILE['image'], '-d', iso.PROFILE['device']], input='no\n', text=True, timeout=120, check=True)
    device = cs.OwnedDevice(sdk)
    server = emulator = None
    probe = Probe()
    receiver = Receiver(receiver_binary) if receiver_binary is not None else None
    try:
        server = cs.start_adb_server(device.adb, work / 'adb-server.log')
        emulator = subprocess.Popen(
            [str(sdk / 'emulator/emulator'), '-avd', AVD, '-port', str(cc.PORT), '-accel', 'on',
             '-no-window', '-no-audio', '-no-boot-anim', '-no-snapshot', '-no-metrics', '-gpu', 'swiftshader_indirect',
             # The emulated back camera (a moving 3D scene): the live screen's preview and the sending
             # screenshots show a real camera picture (run 51835974190 had none, so real=1 never sent). A front
             # camera too: the Switch button is proven live (lead, #1070).
             '-camera-back', 'emulated', '-camera-front', 'emulated'],
            stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT, start_new_session=True, env=cs.owned_env())
        cc.wait_for_boot(device, emulator)
        iso.verify_device(device)
        app = iso.debug_profile(sdk)
        cs.install(device, cs.DEBUG_APK, app['debug_sha256'])
        if b'Success' not in device.checked('install', '-t', str(cs.TEST_APK), timeout=es.INSTALL_TIMEOUT):
            raise cc.fail('instrumentation install failed')
        device.shell('logcat', '-c')
        # Lead (run 51926574209): a failed screen-open check stopped the run before any media leg, so 20 minutes gave
        # no evidence. It is recorded, the legs run, and the run still fails at the end.
        screens_failed = None
        try:
            open_every_screen(device, logs)
        except es.Fail as exc:
            screens_failed = exc
            print(f'screen open check FAILED (carrying on to the media legs): {exc}', file=sys.stderr)
        device.shell('logcat', '-c')
        try:
            legs = run_legs(device, probe, lambda: probe.start(binary, work, h264, aac), logs,
                                          background=lambda fp: run_background_with(device, fp, logs, probe, receiver, work),
                                          renew_refill=work / 'tickets.txt.refill')
        except es.Fail as exc:
            if screens_failed is not None:
                raise cc.fail(f'{screens_failed}; {exc}') from exc
            raise
        if screens_failed is not None:
            raise screens_failed
        play, publish, summary, window = legs
        dumps = sorted((work / 'dump').iterdir())
        video = [p for p in dumps if p.suffix == '.h264']
        audio = [p for p in dumps if p.suffix == '.aac']
        if len(video) != 1 or len(audio) != 1:
            raise cc.fail('expected one video and one audio dump')
        decoded = dict(video_frames=ffprobe_frames(video[0], 'v:0'), audio_frames=ffprobe_frames(audio[0], 'a:0'))
        if decoded['video_frames'] < 150 or decoded['audio_frames'] < 300:
            raise cc.fail('ffprobe could not decode enough of the published media')
        return dict(play=play, publish=publish, probe_summary=summary, background_network_commands=window,
                    ffprobe=decoded, **app,
                    test_sha256=hashlib.sha256(cs.TEST_APK.read_bytes()).hexdigest(),
                    image=iso.PROFILE['image'], test_class=TEST_CLASS, probe_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                    limits='API 36 x86_64 emulator to a probe on the same runner over the emulator NAT (10.0.2.2, UDP). '
                           'Synthetic media; no camera, microphone, account, production engine, cellular or physical device.')
    finally:
        # Redacted diagnostics, kept whatever the outcome (uploaded by the workflow, also on failure).
        text = probe.text()
        if text:
            (logs / 'probe.log').write_text(redact(text))
            print(redact(text)[-4000:], file=sys.stderr)
        if emulator is not None:
            try:
                cat = redact(device.shell('logcat', '-d', '-t', '4000', '*:W', 'TestRunner:*', 'MoqProbe:*',
                                          'MediaCodec:*', 'CCodec:*', 'CCodecBufferChannel:*', 'Codec2Client:*',
                                          'C2*:*', 'BufferQueueProducer:*', 'BufferQueueConsumer:*', 'ImageReader_JNI:*'))
                (logs / 'logcat.log').write_text(cat)
            except Exception:
                pass
            if sys.exc_info()[0] is not None:
                try:
                    save_failed_leg_diagnostics(device, logs)
                except Exception:
                    pass
        if receiver is not None:
            receiver.export_log(logs)
            receiver.stop()
        cs.stop_owned(emulator, server)
        probe.stop()


# Combined round (lead, #1070): sending + return playing + ISO recording at once, with a 15 s network cut.
COMBINED_S = 150
COMBINED_CUT_AT_S, COMBINED_CUT_S = 60, 15
# The device starts ISO two seconds before the timed loop and stops it just after. Even ignoring that head
# start, allow one tick for start-up and one for stop/first-to-last picture PTS rounding, not a shorter take.
COMBINED_EDGE_S = 2


# Lead (run 9e82f26c): the combined ISO had a 171 ms hole in the SOUND, yet audio_coverage_ok was true. That check
# (inspect_iso, shared with the capture jobs) only bounds the TOTAL uncovered audio, at min(0.5 s, span / 2). A hole
# inside the recording is judged here on its own: no internal gap over ISO_AUDIO_HOLE_MAX_US (about one AAC frame at
# 48 kHz). The lead-in before the first sample (camera and mic start apart) is reported, not judged here.
ISO_AUDIO_HOLE_MAX_US = 25_000


def iso_sound_holes(iso: dict) -> list[str]:
    """Pure: an ISO's internal sound holes over ISO_AUDIO_HOLE_MAX_US."""
    worst, lead = iso.get('max_audio_gap_us_ceil'), iso.get('leading_audio_gap_us_ceil') or 0
    if worst is None or iso.get('audio_gap_count') in (None, 0):
        return []
    # Older summaries cannot exclude a second hole when the lead-in dominates.
    if worst == lead and iso['audio_gap_count'] == 1:
        return []
    if worst == lead and iso.get('max_post_lead_audio_gap_us_ceil') is None and worst > ISO_AUDIO_HOLE_MAX_US:
        return ['ISO missing post-lead audio gap evidence']
    if worst == lead:
        worst = iso.get('max_post_lead_audio_gap_us_ceil') or 0
    if not worst:
        return []
    if worst > ISO_AUDIO_HOLE_MAX_US:
        return [f'ISO sound hole {worst / 1000:.0f} ms (max {ISO_AUDIO_HOLE_MAX_US // 1000} ms; '
                f'{iso["audio_gap_count"]} gaps, {iso.get("uncovered_audio_us")} us uncovered)']
    return []


def combined_events() -> list:
    return [(COMBINED_CUT_AT_S, 'network-off', [['cmd', 'connectivity', 'airplane-mode', 'enable']]),
            (COMBINED_CUT_AT_S + COMBINED_CUT_S, 'network-on', [['cmd', 'connectivity', 'airplane-mode', 'disable']])]


def combined_ticks(out: str) -> list[dict]:
    rows = []
    for m in re.finditer(r'moq_combined_tick=([^\r\n]*)', out):
        rows.append({k: v for k, v in (f.split('=', 1) for f in m.group(1).split(',') if '=' in f)})
    return rows


def sustained_recovery(samples: list[tuple[int, bool]], restored_ms: int | None, leg: str,
                       absent: str, bad: list[str]) -> int | None:
    """Wall-clock milliseconds, not tick indices. Require at least three consecutive samples through stop."""
    if restored_ms is None or not any(good for _, good in samples):
        bad.append(absent)
        return None
    # A good second during reacquisition is not yet recovery. Time the uninterrupted suffix.
    stable = 1 + max((i for i, (_, good) in enumerate(samples) if not good), default=-1)
    if len(samples) - stable < 3:
        bad.append(f'{leg} did not stay back through the end of the round')
        return None
    elapsed = samples[stable][0] - restored_ms
    if elapsed > RECV_RECOVER_S * 1000:
        bad.append(f'{leg} resumed after {elapsed} ms (limit {RECV_RECOVER_S}s)')
    return elapsed // 1000


def combined_verdict(out: str, events: list[dict], iso_result: dict | None, recv_seconds: dict[int, tuple[int, int]] | None) -> dict:
    """Pure. Return playing and ISO recording through the cut, judged from the per-second ticks around the event
    wall clock; the ISO file must be frame-complete (no >100 ms picture gap, no regression, strict decode)."""
    ticks = combined_ticks(out)
    # Ticks carry the device clock; events the host's, converted with each event's measured offset.
    off = next((dev_ms(e) for e in events if e['event'] == 'network-off' and e.get('unix_ms') is not None), None)
    on = next((dev_ms(e) for e in events if e['event'] == 'network-on' and e.get('unix_ms') is not None), None)
    bad = [p for p in (clock_problem(e) for e in events) if p]
    bad.extend(network_command_failures(events))
    def window(t):
        ms = int(t.get('unix_ms', 0))
        return 'before' if off is None or ms < off else 'cut' if on is None or ms < on else 'after'
    by = {'before': [], 'cut': [], 'after': []}
    for t in ticks:
        by[window(t)].append(t)
    after = by['after']
    if off is None or on is None or off >= on or not any(t.get('sending') == 'false' for t in by['cut']):
        bad.append('no sending interruption observed inside the cut')
    if not any(t.get('sending') == 'true' and int(t.get('video', 0)) > 0 for t in by['before']):
        bad.append('sending not observed before the cut')
    # The instrument sleeps a second between counter deltas. Reject a lost tick (allow scheduling jitter)
    # or a truncated transcript: neither proves continuous media through the requested round.
    stamps = [int(t.get('unix_ms', 0)) for t in ticks]
    elapsed_ms = stamps[-1] - stamps[0] if stamps else 0
    if elapsed_ms < (COMBINED_S - COMBINED_EDGE_S) * 1000 or any(not 0 < b - a < 2000 for a, b in zip(stamps, stamps[1:])):
        bad.append('incomplete combined tick timeline')
    sent = [(int(t['unix_ms']), t.get('sending') == 'true' and int(t.get('video', 0)) > 0
             and int(t.get('audio', 0)) > 0) for t in after]
    played = [(int(t['unix_ms']), t.get('return_playing') == 'true' and int(t.get('return_frames', 0)) > 0)
              for t in after]
    sent_back = sustained_recovery(sent, on, 'sending', 'sending never resumed after the cut', bad)
    return_back = sustained_recovery(played, on, 'return', 'return never resumed after the cut', bad)
    iso_on = [t.get('iso') == 'true' for t in ticks]
    if not ticks:
        bad.append('no ticks')
    if any(not x for x in iso_on[3:]):
        bad.append('ISO not recording for a whole second after start')
    if not by['before'] or not any(int(t.get('return_frames', 0)) > 0 for t in by['before']):
        bad.append('return never played before the cut')
    # Receiver buckets use host time. Exclude the boundary bucket, which can include pre-restore media.
    restore = next((e for e in events if e['event'] == 'network-on'), None)
    buckets = []
    if restore and on is not None and after and not clock_problem(restore):
        start = restore['unix_ms'] // 1000 + 1
        end = int((stamps[-1] - restore['offset_ms'] - restore['clock_error_ms']) // 1000)
        jitter = receiver_jitter(recv_seconds or {})
        buckets = [(sec * 1000, min((recv_seconds or {}).get(sec, (0, 0))) > 0) for sec in range(start, end)
                   if not (sec < end - 1 and sec in jitter)]
    # Fewer than three observations (including a stray late bucket) never confirm recovery.
    receiver_back = sustained_recovery(buckets if sum(good for _, good in buckets) >= 3 else [],
                                       restore.get('unix_ms') if restore else None, 'receiver',
                                       'receiver did not confirm audio and video after the cut', bad)
    if iso_result is None:
        bad.append('no ISO file')
    else:
        minimum_us = (max(COMBINED_S * 1000, elapsed_ms) - COMBINED_EDGE_S * 1000) * 1000
        span = iso_result.get('picture_span_us_floor')
        if not isinstance(span, int) or span < minimum_us:
            bad.append(f'ISO picture span {span} us, need at least {minimum_us} us')
        for k in ('gaps_over_100ms', 'regressions', 'repeats'):
            if iso_result.get(k):
                bad.append(f'ISO {k}={iso_result[k]}')
        if iso_result.get('video_packet_order_violations'):
            bad.append(f"ISO packet order violations={iso_result['video_packet_order_violations']}")
        if iso_result.get('audio_coverage_ok') is False:
            bad.append('ISO audio coverage')
        bad += iso_sound_holes(iso_result)
    return dict(ticks=len(ticks), cut_ticks=len(by['cut']), send_back_after_s=sent_back, return_back_after_s=return_back,
                iso=iso_result, receiver_back_after_full_second_s=receiver_back, ok=not bad, failures=bad)


def run_combined(device, receiver, logs: Path, probe_port_refill: Path, work: Path, run_instrument=None,
                 play_fingerprint: str = '') -> dict:
    """Probe-based (the return is the probe's stream, not an engine mix-minus): the real receiver takes the send."""
    run_instrument = run_instrument or instrument
    for perm in ('CAMERA', 'RECORD_AUDIO', 'POST_NOTIFICATIONS'):
        device.raw('shell', 'pm', 'grant', es.APP_ID, 'android.permission.' + perm, timeout=30)
    result: dict = {}
    with RefillForwarder(device, probe_port_refill):
        worker = threading.Thread(target=lambda: result.setdefault(
            'out', run_instrument(device, 'combined', receiver.fingerprint, [], receiver,
                                  play_fingerprint=play_fingerprint)), daemon=True)
        began = time.monotonic()
        worker.start()
        done = []
        for at, label, cmds in combined_events():
            time.sleep(max(0.0, at - (time.monotonic() - began)))
            clk = clock_offset(lambda: device_now(lambda *a, t=30: device.raw('shell', *a, timeout=t).stdout.decode('utf-8', 'replace')))
            codes = [device.raw('shell', *c, timeout=30).returncode for c in cmds]
            done.append(dict(t=at, event=label, exit=codes, unix_ms=int(time.time() * 1000), **clk))
        worker.join(timeout=COMBINED_S + 240)
    leg_log(device, 'combined', logs)
    out = result.get('out', '')
    (logs / 'combined-instrumentation.log').write_text(redact(out))
    iso_result = None
    m = re.search(r'moq_combined_iso=path=([A-Za-z0-9_./-]+\.mp4),bytes=(\d+)', out)
    if m and '..' not in m.group(1):
        data = device.checked('exec-out', 'run-as', es.APP_ID, 'cat', m.group(1), timeout=120)
        clip = work / 'combined-iso.mp4'
        clip.write_bytes(data)
        try:
            iso_result = inspect_iso.inspect(clip, True, require_ordered_video=True)
        except ValueError as exc:
            iso_result = dict(error=str(exc), gaps_over_100ms=None)
            iso_result['regressions'] = 'strict decode failed'
        iso_result['bytes'] = len(data)
    pull_raw_iso(device, COMBINED_RAW.search(out), logs, 'combined-iso-raw.mp4')
    recv = receiver_seconds(receiver.text())
    rows = event_gaps(recv, [d for d in done if d['event'] == 'network-off'], window_s=60) if recv else None
    v = combined_verdict(out, done, iso_result, recv)
    v['receiver'] = rows
    v['return'] = (re.search(r'moq_combined_return=([^\r\n]*)', out) or [None, None])[1]
    # Item 8 (lead): frames the camera offered the ISO vs frames its encoder refused vs samples written, last tick.
    v['iso_frames'] = next((r['iso_frames'] for r in reversed(combined_ticks(out)) if r.get('iso_frames', 'none') != 'none'), None)
    print('combined: ' + json.dumps({k: v[k] for k in v if k != 'iso'}), file=sys.stderr)
    print('combined iso: ' + json.dumps(iso_result), file=sys.stderr)
    (logs / 'combined.json').write_text(json.dumps(v, indent=1, default=str))
    inst = instrument_result(out, BG_METHODS['combined'])
    if not v['ok'] or inst:
        raise cc.fail('combined round: ' + '; '.join(v['failures'] + inst))
    return v


def run_background_with(device, fingerprint, logs, probe, receiver, work) -> dict:
    """The background leg against the real receiver when one is built, else against the probe. The live-screen
    screenshots run first and on their own (lead: one failing leg must never hide them); evidence only."""
    if receiver is None:
        return run_background(device, fingerprint, logs, receiver_text=probe.text)
    receiver.start(work)
    shots = screens_first(device, receiver, logs)
    # The combined round runs whatever the background leg does, and both are reported.
    failures, bg = [], None
    if shots.get('failed'):
        failures.append('live screens: ' + ' | '.join(shots['failed']))
    try:
        bg = run_background(device, fingerprint, logs, receiver=receiver)
    except es.Fail as exc:
        failures.append(f'background: {exc}')
    try:
        bg = dict(bg or {}, combined=run_combined(device, receiver, logs, work / 'tickets.txt.refill', work,
                                                  play_fingerprint=fingerprint))
    except es.Fail as exc:
        failures.append(f'combined: {exc}')
    try:
        bg = dict(bg or {}, iso_kill=iso_kill_round(device, receiver, logs, work))
    except es.Fail as exc:
        failures.append(f'ISO kill: {exc}')
    try:
        # Lead item 3: the same take at a small size. Sound holes and iso_encode gone here, present at 720p:
        # the software encoder starved the CPU. Reported only.
        bg = dict(bg or {}, iso_headroom=iso_kill_round(device, receiver, logs, work, iso_size=ISO_HEADROOM_SIZE))
    except es.Fail as exc:
        print(f'ISO headroom (reported only): {exc}', file=sys.stderr)
    try:
        bg = dict(bg or {}, faults=fault_round(device, receiver, logs))
    except es.Fail as exc:
        failures.append(f'faults: {exc}')
    if failures:
        raise cc.fail('; '.join(failures))
    return bg


def screens_first(device, receiver, logs: Path) -> dict:
    """The design-gate screenshots, independent of every verdict: any error is recorded, never raised."""
    for perm in ('CAMERA', 'RECORD_AUDIO', 'POST_NOTIFICATIONS'):
        device.raw('shell', 'pm', 'grant', es.APP_ID, 'android.permission.' + perm, timeout=30)
    try:
        shots = live_screens(device, receiver.fingerprint, receiver, logs / 'screens')
    except Exception as exc:
        shots = dict(error=type(exc).__name__)
    print('live screens: ' + json.dumps(shots), file=sys.stderr)
    (logs / 'screens.json').write_text(json.dumps(shots, indent=1))
    failed = screens_failed(shots) + real_source_failed(shots) + switch_failed(shots)
    for f in failed:
        print('live screens FAILED: ' + f, file=sys.stderr)
    shots['failed'] = failed
    return shots


def screens_failed(shots: dict) -> list[str]:
    """Pure: required screenshot failures, plus failed screen-state and crash checks."""
    bad = [f"{n}: {'; '.join(v.get('why') or [])}" for n, v in shots.items()
           if isinstance(v, dict) and v.get('state') == 'FAILED']
    required = ('live-preview', 'live-camera-off', 'live-connecting', 'live-after-failed-start', 'live-sending',
                'live-sending-muted', 'live-reconnecting', 'live-landscape', 'live-switched', 'live-tablet', 'live-font-2',
                'live-tablet-landscape', 'live-font-2-landscape', 'live-interrupted', 'live-recording-sending')
    if 'skipped' not in shots and not shots.get('error'):
        for name in required:
            shot = shots.get(name)
            if not isinstance(shot, dict) or shot.get('error') or not shot.get('file'):
                bad.append(f'{name}: screenshot unavailable')
    if shots.get('error'):
        bad.append(f"screens leg raised {shots['error']}")
    if shots.get('fatal'):
        bad.append(shots['fatal'][0] if shots['fatal'][0].startswith('NATIVE CRASH') else 'FATAL EXCEPTION: ' + shots['fatal'][0])
    if shots.get('missing_acks'):
        bad.append('lab ops not acknowledged: ' + ', '.join(shots['missing_acks']))
    return bad


def run(binary: Path, out: Path, receiver_binary: Path | None = None) -> None:
    head = os.environ.get('HEAD_SHA', '')
    if os.environ.get('GITHUB_ACTIONS') != 'true' or not re.fullmatch('[0-9a-f]{40}', head):
        raise cc.fail('requires GitHub Actions and an exact head')
    logs = out / 'logs'
    logs.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='conspect-moq-') as work:
        result = collect(binary, Path(work), logs, receiver_binary)
    evidence = out / 'evidence'
    evidence.mkdir(parents=True)
    record = dict(head_sha=head, mode='moq-probe', **result)
    if receiver_binary is not None:
        record['receiver_sha256'] = hashlib.sha256(receiver_binary.read_bytes()).hexdigest()
    (evidence / 'provenance.json').write_text(json.dumps(record, indent=2) + '\n')
    print(json.dumps(record))


if __name__ == '__main__':
    if len(sys.argv) not in (3, 4):
        sys.exit('usage: ci_moq_probe.py <probe-binary> <out-dir> [moq-ingest-receiver-binary]')
    run(Path(sys.argv[1]), Path(sys.argv[2]), Path(sys.argv[3]) if len(sys.argv) == 4 else None)

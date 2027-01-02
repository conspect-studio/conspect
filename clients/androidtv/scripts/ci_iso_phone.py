#!/usr/bin/env python3
"""Manual hosted-only #860 tests. Only sensor-free library review modes return screenshots, never raw clips.

ci_iso_phone.py <mode> <out-dir>   (same checkout and SDK prerequisites as ci_capture_shell)
"""
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile

import ci_capture as cc
import ci_capture_shell as cs
import emulator_smoke as es

PROFILE = cs.PROFILES['phone']
TEST_CLASS = es.APP_ID + '.iso.IsoCameraInstrumentedTest'
AVD = 'conspect-iso-phone-ci'
REVIEW = {'iso-review-phone': 'phone', 'iso-review-tablet': 'tablet'}
LIVE_REVIEW = {'live-review-phone': 'phone', 'live-review-tablet': 'tablet'}
REVIEW_CLASS = es.APP_ID + '.iso.IsoLibraryReviewTest'
LIVE_REVIEW_CLASS = es.APP_ID + '.live.LiveScreenReviewTest#capture'
LIVE_REVIEW_STATES = ['iso-only-muted', 'battery', 'sound-lost', 'sign-in-needed', 'retry-stall', 'interrupted-preview', 'studio-identity']
LIVE_REVIEW_OPTIONAL = ['iso-storage-failure']
REPAIR_REVIEW_STATES = ['unplayable', 'no-export', 'repair-delete-confirm', 'repair-delete-cancel']
REVIEW_STATES = ['list', 'normal', 'partial', 'export-warning', 'cancel', 'low-space', 'recovered', 'unknown'] + REPAIR_REVIEW_STATES
REVIEW_STATES += ['choice-off', 'choice-live-mic', 'choice-record-mic', 'choice-mic-only']
REVIEW_STATES += ['active-both', 'active-mic-only', 'active-saving', 'active-file-only']


def require_host(mode: str) -> str:
    head = os.environ.get('HEAD_SHA', '')
    if (mode not in ('iso-phone', 'iso-phone-mic', 'iso-phone-dual', 'iso-phone-reverse', *REVIEW, *LIVE_REVIEW)
            or os.environ.get('GITHUB_ACTIONS') != 'true'
            or os.environ.get('RUNNER_ENVIRONMENT') != 'github-hosted'
            or os.environ.get('GITHUB_EVENT_NAME') != 'workflow_dispatch'
            or not re.fullmatch('[0-9a-f]{40}', head) or head != os.environ.get('GITHUB_SHA')
            or head != subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=es.ROOT, text=True).strip()):
        raise cc.fail('requires explicit ISO mode, GitHub-hosted manual dispatch and exact checkout')
    return head


def verify_device(device: cs.OwnedDevice, form: str = 'phone') -> None:
    for key, value in {'ro.boot.qemu': '1', 'ro.hardware': 'ranchu', 'ro.build.version.sdk': '36',
                       'ro.product.cpu.abi': 'x86_64'}.items():
        if device.shell('getprop', key) != value:
            raise cc.fail(f'wrong emulator property: {key}')
    if not cs.form_matches(form, cs.parse_ui_mode(device.shell('am', 'get-config'))):
        raise cc.fail('unexpected form factor')


def parse_results(output: str, audio: bool) -> list[dict]:
    reasons = ['STOPPED'] if audio else ['STOPPED', 'FOREGROUND_LOST', 'LATCHED_DENIAL']
    return parse_takes(output, audio, reasons)


def parse_takes(output: str, audio: bool, reasons: list[str], extra_statuses: int = 0) -> list[dict]:
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    codes = [line.partition(': ')[2] for line in lines if line.startswith('INSTRUMENTATION_STATUS_CODE:')]
    if (lines[-1:] != ['INSTRUMENTATION_CODE: -1'] or codes != ['1'] + ['2'] * (len(reasons) + extra_statuses) + ['0']
            or sum(line.startswith('INSTRUMENTATION_CODE:') for line in lines) != 1
            or [line for line in lines if line.startswith('OK (')] != ['OK (1 test)']
            or lines.index('OK (1 test)') < lines.index('INSTRUMENTATION_STATUS_CODE: 0')
            or any(line.startswith(('FAILURES!!!', 'INSTRUMENTATION_FAILED', 'INSTRUMENTATION_ABORTED',
                                    'INSTRUMENTATION_RESULT: shortMsg=')) for line in lines)):
        raise cc.fail('expected one successful camera test and all take status records')
    prefix = 'INSTRUMENTATION_STATUS: iso_result='
    records = []
    pending = None
    for line in lines:
        if line.startswith(prefix):
            if pending is not None:
                raise cc.fail('multiple camera results in one status')
            pending = line[len(prefix):]
        elif line.startswith('INSTRUMENTATION_STATUS_CODE:') and pending is not None:
            if line != 'INSTRUMENTATION_STATUS_CODE: 2':
                raise cc.fail('camera result outside progress status')
            records.append(pending)
            pending = None
    if pending is not None or len(records) != len(reasons):
        raise cc.fail('wrong number of camera results')
    results = []
    for reason, record in zip(reasons, records):
        match = re.fullmatch(rf'{reason},{str(audio).lower()},([0-9]{{7,12}}),(720x1280|1280x720)', record)
        if not match or int(match[1]) < 1_000_000:
            raise cc.fail(f'missing valid decoded {reason} take')
        results.append(dict(reason=reason, aac=audio, duration_us=int(match[1]), decoded_frame=match[2]))
    return results


UI_STAGES = ['offline-start', 'shell', 'setup', 'preview', 'record', 'offline-record', 'save', 'decode', 'timing',
             'library', 'detail', 'play', 'render',
             'progress', 'pause', 'destination', 'export', 'picker', 'cancel', 'retry', 'save-copy', 'verify-copy',
             'decode-copy', 'delete', 'confirm', 'empty', 'timing-deleted', 'retained-copy', 'offline-result']


def parse_ui_results(output: str) -> dict:
    prefix = 'INSTRUMENTATION_STATUS: iso_stage='
    stages = [line[len(prefix):] for line in output.splitlines() if line.startswith(prefix)]
    try:
        if stages != UI_STAGES:
            raise cc.fail('missing or out-of-order UI steps')
        take, = parse_takes(output, False, ['UI_DELETED'], len(stages) + 1)
        records = re.findall(r'^INSTRUMENTATION_STATUS: iso_timing=([^\r\n]*)', output, re.M)
        if len(records) != 1 or not re.fullmatch(r'[0-9]{1,10}(?:,[0-9]{1,10}){10}', records[0]):
            raise cc.fail('missing or malformed timing summary')
        values = iter(map(int, records[0].split(',')))
        timing = {}
        for clock in ('sensor', 'media'):
            frames, span, gaps, regressions = (next(values) for _ in range(4))
            if (frames < 2 or span < 1_000_000 or abs(span - take['duration_us']) > 1_000_000
                    or regressions or gaps >= frames):
                raise cc.fail('implausible timing summary')
            timing.update({f'{clock}_frames': frames, f'{clock}_span_us': span,
                           f'{clock}_gaps': gaps, f'{clock}_regressions': regressions})
        exported, shortest, longest = values
        intervals = timing['media_frames'] - 1
        gaps = timing['media_gaps']
        normal = intervals - gaps
        # Count both extrema once, then constrain remaining intervals by their gap class.
        minimum = longest + (intervals - 1) * shortest
        maximum = shortest + (intervals - 1) * longest
        if gaps and normal:
            minimum += (gaps - 1) * (50_001 - shortest)
            maximum -= (normal - 1) * (longest - 50_000)
        if (exported != intervals + 1 or not 0 < shortest <= longest or (longest > 50_000) != bool(gaps)
                or (shortest <= 50_000) != bool(normal) or not minimum <= timing['media_span_us'] <= maximum):
            raise cc.fail('inconsistent export timing evidence')
        timing.update(export_samples=exported, min_delta_us=shortest, max_delta_us=longest,
                      nominal_span_seconds=f'{intervals}/30')
    except es.Fail as exc:
        # Never echo a stack trace, screen content, private filename or arbitrary status text.
        last = next((stage for stage in reversed(stages) if stage in UI_STAGES), 'preflight')
        raise cc.fail(f'ISO UI failed at {last}: {exc}') from None
    return dict(stages=stages, take=take, timing=timing)


def instrument_key(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', es.APP_ID + '.link.OfflineKeyProof',
                          '-e', 'offlineKey', 'b721d8a9', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=90)
    parse_takes(output, False, [], 1)
    records = re.findall(r'^INSTRUMENTATION_STATUS: offline_key=([^\r\n]*)', output, re.M)
    match = re.fullmatch(r'b721d8a9,(software|tee|strongbox|unknown),opaque,verified,changed-rejected,deleted,stale-rejected',
                         records[0]) if len(records) == 1 else None
    if not match:
        raise cc.fail('invalid offline key evidence')
    return dict(security_level=match[1], proof=records[0])


def instrument_recreate(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off', '-e', 'isoUi', 'recreate',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=240)
    stages = re.findall(r'^INSTRUMENTATION_STATUS: iso_stage=([^\r\n]*)', output, re.M)
    expected = ['offline-start', 'shell', 'setup', 'preview', 'record', 'offline-record', 'recreate',
                'replaced', 'interrupted', 'offline-result', 'unchanged']
    if stages != expected:
        raise cc.fail('ISO activity recreation proof incomplete')
    take, = parse_takes(output, False, ['RECREATED'], len(stages))
    return dict(stages=stages, take=take)


def instrument_screen_off(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off', '-e', 'isoUi', 'screen-off',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=240)
    stages = re.findall(r'^INSTRUMENTATION_STATUS: iso_stage=([^\r\n]*)', output, re.M)
    expected = ['shell', 'setup', 'preview', 'record', 'sleep', 'noninteractive', 'interrupted', 'wake', 'unchanged']
    if stages != expected:
        last = next((s for s in reversed(stages) if s in expected), 'preflight')
        raise cc.fail(f'ISO screen-off proof incomplete at {last}')
    take, = parse_takes(output, False, ['SCREEN_OFF'], len(stages))
    return dict(stages=stages, take=take)


def instrument_capacity(device: cs.OwnedDevice) -> list[dict]:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off',
                          '-e', 'isoCapacity', 'threshold-and-stall', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    return parse_takes(output, False, ['LOW_SPACE', 'STALLED_READ'])


def instrument_recovery(device: cs.OwnedDevice) -> dict:
    def run(phase: str, reason: str) -> dict:
        output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                              '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off',
                              '-e', 'isoRecovery', phase, f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                              timeout=240)
        take, = parse_takes(output, False, [reason])
        return take

    pending = run('prepare', 'PENDING')
    device.shell('am', 'force-stop', es.APP_ID)
    recovered = run('verify', 'RECOVERED')
    if recovered != dict(pending, reason='RECOVERED'):
        raise cc.fail('recovered clip does not match pending take')
    return recovered


def instrument_active_restart(device: cs.OwnedDevice, *, revoke: str | None = None) -> dict:
    if revoke not in (None, 'camera', 'mic'):
        raise cc.fail('unexpected permission')

    def run(phase: str) -> str:
        return device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                            '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic' if revoke == 'mic' else 'off',
                            '-e', 'isoRecovery', phase, f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                            timeout=180)

    # Death alone is not success: the second process must establish growth and disposition.
    death = run(f'revoke-{revoke}' if revoke else 'kill-writing').strip().splitlines()
    if ('INSTRUMENTATION_RESULT: shortMsg=Process crashed.' not in death or
            death[-1:] != ['INSTRUMENTATION_CODE: 0']):
        raise cc.fail('expected active writer process death')
    output = run(f'verify-revoke-{revoke}' if revoke else 'verify-writing')
    parse_takes(output, False, [], extra_statuses=1)
    prefix = 'INSTRUMENTATION_STATUS: iso_active='
    records = [line[len(prefix):] for line in output.splitlines() if line.startswith(prefix)]
    expected = f'{revoke},denied,' if revoke else ''
    pattern = expected + r'(quarantined|recovered),([1-9][0-9]{0,9}),([1-9][0-9]{0,9})'
    match = re.fullmatch(pattern, records[0]) if len(records) == 1 else None
    if not match or int(match[2]) >= int(match[3]):
        raise cc.fail('missing active recording growth or disposition')
    result = dict(outcome=match[1], first_bytes=int(match[2]), growing_bytes=int(match[3]))
    if revoke:
        result['revoked'] = revoke
    return result


def instrument_ui(device: cs.OwnedDevice) -> dict:
    # Start a fresh process after the recreation journey disconnected this disposable AVD.
    device.shell('am', 'force-stop', es.APP_ID)
    if device.shell('settings', 'get', 'global', 'airplane_mode_on') != '1':
        raise cc.fail('airplane mode required before ISO UI startup')
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off', '-e', 'isoUi', 'record-play-delete',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=360)
    return parse_ui_results(output)


DUAL_STAGES = ['dual-open', 'dual-frames', 'dual-avc', 'dual-detach', 'dual-quiet', 'dual-stop', 'dual-probe', 'dual-decode']


def parse_dual_results(output: str, *, loss: bool = False) -> dict:
    expected = [s.replace('dual-detach', 'dual-consumer-loss') for s in DUAL_STAGES] if loss else DUAL_STAGES
    stages = re.findall(r'^INSTRUMENTATION_STATUS: iso_stage=([^\r\n]*)', output, re.M)
    try:
        if stages != expected:
            raise cc.fail('missing or out-of-order dual steps')
        take, = parse_takes(output, False, ['CONSUMER_LOST' if loss else 'DUAL_DETACHED'], len(stages) + 1)
        records = re.findall(r'^INSTRUMENTATION_STATUS: iso_dual=([^\r\n]*)', output, re.M)
        if len(records) != 1 or not re.fullmatch(r'[0-9]{1,10}(?:,[0-9]{1,10}){8}', records[0]):
            raise cc.fail('missing dual counters')
        accepted, drained, final, detach_us, decoded, late_us, avc, pictures, span = map(int, records[0].split(','))
        if not (5 <= avc <= accepted and 10 <= accepted <= drained == final and decoded >= 2 and detach_us > 0
                and (not loss or drained > accepted) and 3 <= pictures <= avc and 100_000 <= span <= detach_us
                and detach_us + 1_000_000 <= late_us <= take['duration_us']):
            raise cc.fail('unconfirmed local continuation or live stop')
    except es.Fail as exc:
        last = next((stage for stage in reversed(stages) if stage in expected), 'preflight')
        raise cc.fail(f'ISO dual failed at {last}: {exc}') from None
    return dict(stages=stages, take=take, accepted_frames=accepted, drained_frames=drained, final_frames=final,
                detach_bound_us=detach_us, decoded_after_detach=decoded, last_decoded_us=late_us, secondary_avc_frames=avc,
                secondary_decoded_frames=pictures, secondary_span_us=span)


REVERSE_STAGES = ['reverse-open', 'reverse-both', 'reverse-finalize', 'reverse-decode', 'reverse-live',
                  'reverse-stop', 'reverse-closed']


def parse_reverse_results(output: str, *, iso_mic: bool = False) -> dict:
    expected = (['reverse-open', 'reverse-both', 'reverse-mic-active', 'reverse-finalize', 'reverse-decode',
                 'reverse-mic-idle', 'reverse-live', 'reverse-stop', 'reverse-closed'] if iso_mic else REVERSE_STAGES)
    stages = re.findall(r'^INSTRUMENTATION_STATUS: iso_stage=([^\r\n]*)', output, re.M)
    try:
        if stages != expected:
            raise cc.fail('missing or out-of-order reverse steps')
        take, = parse_takes(output, iso_mic, ['ISO_MIC_FIRST' if iso_mic else 'ISO_FIRST'], len(stages) + 1)
        records = re.findall(r'^INSTRUMENTATION_STATUS: iso_reverse=([^\r\n]*)', output, re.M)
        if len(records) != 1 or not re.fullmatch(r'(?:[0-9]{1,10},){4}stable,closed', records[0]):
            raise cc.fail('missing reverse counters or shutdown checks')
        both, live, sensor_us, elapsed_us = map(int, records[0].split(',')[:4])
        if both < 10 or live < 20 or min(sensor_us, elapsed_us) < 3_000_000:
            raise cc.fail('insufficient sustained live-only frames')
    except es.Fail as exc:
        last = next((stage for stage in reversed(stages) if stage in expected), 'preflight')
        raise cc.fail(f'ISO reverse failed at {last}: {exc}') from None
    return dict(stages=stages, take=take, both_frames=both, live_only_frames=live, sensor_span_us=sensor_us,
                elapsed_span_us=elapsed_us, unchanged_bytes=True, acceptance_closed=True)


def instrument_reverse(device: cs.OwnedDevice, *, iso_mic: bool = False) -> dict:
    # The virtual-mic lane already granted both permissions for the standalone take.
    if not iso_mic:
        grant_camera(device)
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic' if iso_mic else 'off',
                          '-e', 'isoReverse', 'stop-mic-iso-first' if iso_mic else 'stop-iso-first',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=240)
    return parse_reverse_results(output, iso_mic=iso_mic)


def grant_camera(device: cs.OwnedDevice) -> None:
    device.shell('settings', 'put', 'global', 'conspect_iso_test', 'synthetic-ci-avd')
    device.shell('pm', 'grant', es.APP_ID, 'android.permission.CAMERA')


def instrument_mic_only(device: cs.OwnedDevice) -> dict:
    device.shell('settings', 'put', 'global', 'conspect_iso_test', 'synthetic-ci-avd')
    device.shell('pm', 'grant', es.APP_ID, 'android.permission.RECORD_AUDIO')
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic',
                          '-e', 'micOnly', 'local-pcm', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=180)
    parse_takes(output, False, [], extra_statuses=1)
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_mic=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{5},){2}no-camera,idle', rows[0]):
        raise cc.fail('invalid local mic-only result')
    stopped, paused = map(int, rows[0].split(',')[:2])
    if not all(48000 <= n < 48960 for n in (stopped, paused)):
        raise cc.fail('invalid local mic-only sample counts')
    reviews = re.findall(r'^INSTRUMENTATION_STATUS: iso_mic_review=([^\r\n]*)', output, re.M)
    if reviews != ['stop,pause,no-file']:
        raise cc.fail('missing independent mic-only reviews or empty private library checks')
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_shared=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,7},){7}[0-9]{1,7}', rows[0]):
        raise cc.fail('missing shared mic counters')
    counts = list(map(int, rows[0].split(',')))
    shared = {}
    for name, (ordered, live, before, packets) in [('live_first', counts[:4]), ('iso_first', counts[4:])]:
        if not (ordered >= 48000 and live >= 24000 and packets >= before >= 20 and packets * 1024 >= ordered
                and (ordered >= 96000 and packets >= before + 40 if name == 'live_first' else live >= 72000)):
            raise cc.fail('insufficient shared mic continuation')
        shared[name] = dict(iso_samples=ordered, live_samples=live, aac_before=before, aac_total=packets)
    return dict(stopped_samples=stopped, paused_samples=paused, camera_granted=False, idle=True,
                native_mic_reviews=['stop', 'pause'], private_library_empty_at_checks=True, **shared)


def require_after_pcm(output: str, live: int, frozen: int, after: int) -> dict | None:
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_after_pcm=([^\r\n]*)', output, re.M)
    if not after and not rows:
        return None
    if not after or len(rows) != 1 or not re.fullmatch(r'[0-9]{1,9},[0-9]{1,9}', rows[0]):
        raise cc.fail('missing or unexpected post-save PCM boundary')
    boundary, end = map(int, rows[0].split(','))
    if boundary <= live or boundary < frozen or end - boundary < after:
        raise cc.fail('post-save PCM includes stale or overlapping samples')
    return dict(discarded_end=boundary, last_end=end)


def require_after_video(output: str, *counts: int) -> list[dict | None]:
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_after_video=([^\r\n]*)', output, re.M)
    if counts == (0,) and not rows:
        return [None]
    if len(rows) != 1 or not re.fullmatch(r'[0-9]{1,9}(?:,[0-9]{1,9}){1,3}', rows[0]):
        raise cc.fail('missing post-save video boundaries')
    values = list(map(int, rows[0].split(',')))
    if len(values) != 2 * len(counts):
        raise cc.fail('unexpected post-save video boundaries')
    previous = 5  # awaitFrames requires at least five encoded frames before saving.
    boundaries = []
    for submitted, decoded, count in zip(values[::2], values[1::2], counts):
        if submitted < previous or count < 5 or decoded - submitted != count:
            raise cc.fail('inconsistent post-save video continuation')
        previous = decoded
        boundaries.append(dict(submitted=submitted, decoded=decoded))
    return boundaries


def instrument_handoff(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic',
                          '-e', 'sharedMux', 'handoff', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    take, = parse_takes(output, True, ['BOTH_ISO_FIRST'])
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_handoff=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){4}[0-9]{1,9}', rows[0]):
        raise cc.fail('missing ISO-first controller evidence')
    live, frozen, after, frames, video_only = map(int, rows[0].split(','))
    if not (48000 <= live <= frozen and after >= 48000 and frames >= 5 and video_only >= 5):
        raise cc.fail('insufficient ISO-first controller continuation')
    pcm = require_after_pcm(output, live, frozen, after)
    saved, stopped = require_after_video(output, frames, video_only)
    return dict(take=take, live_before_stop=live, ordered_samples=frozen, live_after_save=after,
                pcm_after_save=pcm, video_after_save=saved, video_after_mic_stop=stopped,
                decoded_after_save=frames, decoded_after_mic_stop=video_only)


def instrument_survivor(device: cs.OwnedDevice, mode: str) -> dict:
    if mode not in ('mic', 'video', 'record_only', 'silent', 'live_only'):
        raise cc.fail('unknown remaining track')
    silent = mode == 'silent'
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off' if silent else 'virtual-mic',
                          '-e', 'sharedMux', f'keep-{mode}', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    take, = parse_takes(output, mode not in ('silent', 'live_only'), [f'KEEP_{mode.upper()}'])
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_survivor=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){3}[0-9]{1,9}', rows[0]):
        raise cc.fail('missing remaining track evidence')
    live, frozen, audio, video = map(int, rows[0].split(','))
    continued = (audio >= 48000 and video == 0) if mode in ('mic', 'live_only') else (audio == 0 and video >= 5)
    initial = (live == 0 and frozen >= 48000) if mode == 'record_only' else 48000 <= live <= frozen
    if silent:
        initial = live == frozen == 0
    elif mode == 'live_only':
        initial = live >= 48000 and frozen == 0
    if not (initial and continued):
        raise cc.fail('unexpected remaining track activity')
    pcm = require_after_pcm(output, live, frozen, audio)
    saved, = require_after_video(output, video)
    return dict(take=take, live_before_stop=live, ordered_samples=frozen,
                pcm_after_save=pcm, video_after_save=saved,
                live_after_save=audio, decoded_after_save=video)


def instrument_share_only(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic',
                          '-e', 'sharedMux', 'share-only', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    parse_takes(output, False, [], extra_statuses=1)
    result = {}
    for order in ('video_first', 'mic_first'):
        rows = re.findall(r'^INSTRUMENTATION_STATUS: share_' + order + r'=([^\r\n]*)', output, re.M)
        if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){9}no-file,idle', rows[0]):
            raise cc.fail('missing local share-only result')
        before, after, accepted, encoded, decoded, span, frames, submitted, observed = map(int, rows[0].split(',')[:9])
        if not (48000 <= before < 48960 and accepted >= 10 and 3 <= decoded <= encoded <= accepted
                and encoded >= 5 and span >= 100_000 and
                (48000 <= after < 48960 and frames == submitted == observed == 0 if order == 'video_first'
                 else after == 0 and submitted >= 5 and observed <= decoded and observed - submitted == frames >= 5)):
            raise cc.fail('insufficient local share-only continuation')
        result[order] = dict(samples=before, after_samples=after, decoded=decoded, span_us=span,
                              after_frames=frames, submitted_at_mic_stop=submitted, decoded_before_video_stop=observed,
                              private_media_at_checks=False)
    return result


def instrument_controller(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic',
                          '-e', 'sharedMux', 'controller', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    take, = parse_takes(output, True, ['BOTH_SAVED'])
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_both=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){6}[0-9]{1,9}', rows[0]):
        raise cc.fail('missing shared controller evidence')
    accepted, encoded, decoded, span, live, ordered, after = map(int, rows[0].split(','))
    if not (accepted >= 10 and 3 <= decoded <= encoded <= accepted and encoded >= 5 and span >= 100_000
            and 48000 <= live <= ordered and 96000 <= after <= ordered):
        raise cc.fail('insufficient shared controller continuation')
    stalls = re.findall(r'^INSTRUMENTATION_STATUS: iso_pcm_stall=([^\r\n]*)', output, re.M)
    if len(stalls) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){5}[0-9]{1,9}', stalls[0]):
        raise cc.fail('missing shared PCM stall evidence')
    elapsed, previous, before, advanced, resumed, end = map(int, stalls[0].split(','))
    # BothControllerProof waits for an extra full poll buffer past both cursors,
    # even if the first chunk returned after the stall is shorter than that buffer.
    poll_capacity = 960
    if not (2000 <= elapsed <= 15000 and live <= previous and advanced - max(before, previous) >= 96000 + poll_capacity
            and resumed - previous >= 96000 and 1 <= end - resumed <= poll_capacity
            and advanced <= ordered - after and advanced <= end <= ordered):
        raise cc.fail('insufficient ordered recording or stale PCM after stall')
    return dict(take=take, secondary_decoded=decoded, secondary_span_us=span, live_samples=live,
                ordered_samples=ordered, after_detach=after,
                stall=dict(elapsed_ms=elapsed, ordered_growth=advanced - before, skipped_live=resumed - previous))


def instrument_mux(device: cs.OwnedDevice) -> dict:
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic',
                          '-e', 'sharedMux', 'local-both', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=240)
    stages = re.findall(r'^INSTRUMENTATION_STATUS: iso_mux_stage=([^\r\n]*)', output, re.M)
    expected = ['open', 'camera', 'both', 'continued', 'released', 'muxed']
    clock = re.findall(r'^INSTRUMENTATION_STATUS: iso_codec_clock=([0-9]{1,10},[0-9]{1,10})\r?$', output, re.M)
    if stages != expected:
        last = next((stage for stage in reversed(stages) if stage in expected), 'preflight')
        diagnostic = re.search(r'^INSTRUMENTATION_STATUS: iso_mux_fault=((?:[0-9]{1,10},){4}-?[0-9]{1,10})\r?$', output, re.M)
        detail = f' line,video_us,samples,packets,offset_us={diagnostic[1]}' if diagnostic else ''
        raise cc.fail(f'incomplete shared mux after {last}{detail} codec_error_us,gaps_us={clock[:1]}')
    if len(clock) != 1 or int(clock[0].split(',')[0]) >= 21_333:
        raise cc.fail('unconfirmed AAC sample clock')
    error_us, gaps_us = map(int, clock[0].split(','))
    take, = parse_takes(output, True, ['SHARED_MUX'], extra_statuses=len(stages))
    rows = re.findall(r'^INSTRUMENTATION_STATUS: iso_mux=([^\r\n]*)', output, re.M)
    if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,9},){8}-?[0-9]{1,9}', rows[0]):
        raise cc.fail('missing shared mux evidence')
    accepted, encoded, decoded, span, live, ordered, after, packets, offset = map(int, rows[0].split(','))
    if not (accepted >= 10 and 3 <= decoded <= encoded <= accepted and encoded >= 5 and span >= 100_000
            and 48000 <= live <= ordered and 96000 <= after <= ordered and packets * 1024 >= ordered):
        raise cc.fail('insufficient shared mux continuation')
    return dict(take=take, secondary_decoded=decoded, secondary_span_us=span, live_samples=live,
                ordered_samples=ordered, after_detach=after, encoded_packets=packets, request_offset_us=offset,
                codec_max_error_us=error_us, codec_gaps_us=gaps_us)


def instrument_video_only(device: cs.OwnedDevice) -> dict:
    grant_camera(device)
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off',
                          '-e', 'isoDual', 'video-only', f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner',
                          timeout=180)
    parse_takes(output, False, [], extra_statuses=1)

    def counters(key, terminal):
        rows = re.findall(r'^INSTRUMENTATION_STATUS: ' + key + r'=([^\r\n]*)', output, re.M)
        if len(rows) != 1 or not re.fullmatch(r'(?:[0-9]{1,10},){4}no-file,no-mic,' + terminal, rows[0]):
            raise cc.fail('invalid local video-only result')
        accepted, encoded, decoded, span = map(int, rows[0].split(',')[:4])
        if not (accepted >= 10 and 3 <= decoded <= encoded <= accepted and encoded >= 5 and span >= 100_000):
            raise cc.fail('insufficient local video-only decode')
        return dict(accepted=accepted, encoded=encoded, decoded=decoded, span_us=span)

    return dict(**counters('iso_source', 'closed'), private_mp4=False, microphone_granted=False, closed=True,
                paused=counters('iso_source_pause', 'resumed-idle'), resumed_idle_ms=500)


def instrument_dual(device: cs.OwnedDevice, *, loss: bool = False) -> dict:
    grant_camera(device)
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'off',
                          '-e', 'isoDual', 'consumer-loss' if loss else 'drained-yuv',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=240)
    return parse_dual_results(output, loss=loss)


def instrument(device: cs.OwnedDevice, audio: bool) -> list[dict]:
    grant_camera(device)
    if audio:
        device.shell('pm', 'grant', es.APP_ID, 'android.permission.RECORD_AUDIO')
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', TEST_CLASS,
                          '-e', 'isoCamera', 'synthetic-ci-avd', '-e', 'isoAudio', 'virtual-mic' if audio else 'off',
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=240)
    return parse_results(output, audio)


def review_png(data: bytes) -> tuple[int, int, int]:
    width, height, lit = cc.png_stats(data)
    if not data.endswith(b'IEND\xaeB`\x82') or lit < cs.MIN_LIT_PIXELS:
        raise cc.fail('invalid library screenshot')
    return width, height, lit


def instrument_live_review(device: cs.OwnedDevice, staged: Path, form: str, *, large: bool = False) -> list[dict]:
    if form not in REVIEW.values():
        raise cc.fail('unsupported live review form')
    scale = '2.0' if large else '1.0'
    # Never accept a cached image from another invocation, even at the same scale.
    token = secrets.token_hex(16)
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', LIVE_REVIEW_CLASS,
                          '-e', 'isoScale', scale, '-e', 'liveRun', token, '-e', 'liveForm', form,
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=360)
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    states = [line.partition('=')[2] for line in lines if line.startswith('INSTRUMENTATION_STATUS: live_review=')]
    codes = [line.partition(': ')[2] for line in lines if line.startswith('INSTRUMENTATION_STATUS_CODE:')]
    expected = LIVE_REVIEW_STATES
    allowed = set(expected + LIVE_REVIEW_OPTIONAL)
    if (len(states) not in (len(expected), len(expected) + len(LIVE_REVIEW_OPTIONAL))
            or set(states) - allowed or len(states) != len(set(states)) or not set(expected).issubset(states)
            or codes != ['1'] + ['2'] * len(states) + ['0']
            or [line for line in lines if line.startswith('OK (')] != ['OK (1 test)']
            or lines[-1:] != ['INSTRUMENTATION_CODE: -1']
            or any(line.startswith(('FAILURES!!!', 'INSTRUMENTATION_FAILED', 'INSTRUMENTATION_ABORTED',
                                    'INSTRUMENTATION_RESULT: shortMsg=')) for line in lines)):
        raise cc.fail(f'live review at font scale {scale} did not capture the complete screenshot set')
    shots = []
    for state in expected + [name for name in LIVE_REVIEW_OPTIONAL if name in states]:
        data = device.checked('shell', '-T', 'run-as', es.APP_ID, 'cat', f'cache/live-review/{token}/{state}.png')
        width, height, lit = review_png(data)
        sha = hashlib.sha256(data).hexdigest()
        if any(shot['sha256'] == sha for shot in shots):
            raise cc.fail('duplicate live review screenshot')
        name = state + ('-200' if large else '') + '.png'
        (staged / name).write_bytes(data)
        shots.append(dict(state=state, file=name, font_scale=scale, width=width, height=height,
                          lit_pixels=lit, sha256=sha))
    return shots


def instrument_review(device: cs.OwnedDevice, staged: Path, form: str, *, large: bool = False) -> list[dict]:
    if form not in REVIEW.values():
        raise cc.fail('unsupported review form')
    scale = '2.0' if large else '1.0'
    expected = REPAIR_REVIEW_STATES if large else REVIEW_STATES
    cache = 'iso-review-large' if large else 'iso-review'
    output = device.shell('am', 'instrument', '-w', '-r', '-e', 'class', REVIEW_CLASS,
                          '-e', 'isoReview', 'private-blue-fixtures', '-e', 'isoForm', form,
                          '-e', 'isoScale', scale,
                          f'{es.TEST_APP_ID}/androidx.test.runner.AndroidJUnitRunner', timeout=360)
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    states = [line.partition('=')[2] for line in lines if line.startswith('INSTRUMENTATION_STATUS: iso_review=')]
    codes = [line.partition(': ')[2] for line in lines if line.startswith('INSTRUMENTATION_STATUS_CODE:')]
    if (states != expected or codes != ['1'] + ['2'] * len(expected) + ['0']
            or [line for line in lines if line.startswith('OK (')] != ['OK (1 test)']
            or lines[-1:] != ['INSTRUMENTATION_CODE: -1']
            or any(line.startswith(('FAILURES!!!', 'INSTRUMENTATION_FAILED', 'INSTRUMENTATION_ABORTED')) for line in lines)):
        last = next((state for state in reversed(states) if state in expected), 'preflight')
        raise cc.fail(f'library review at font scale {scale} failed at or after {last}')
    shots = []
    for state in expected:
        name = state + ('-200' if large else '') + '.png'
        data = device.checked('shell', '-T', 'run-as', es.APP_ID, 'cat', f'cache/{cache}/{state}.png')
        width, height, lit = review_png(data)
        sha = hashlib.sha256(data).hexdigest()
        if any(shot['sha256'] == sha for shot in shots):
            raise cc.fail('duplicate library screenshot')
        (staged / name).write_bytes(data)
        shots.append(dict(state=state, file=name, font_scale=scale, width=width, height=height, lit_pixels=lit, sha256=sha))
    return shots


def debug_profile(sdk: Path) -> dict:
    digest = hashlib.sha256(cs.DEBUG_APK.read_bytes()).hexdigest()
    aapt = sdk / 'build-tools' / cc.BUILD_TOOLS / 'aapt2'
    target = cs.apk_target(cc.tool(str(aapt), 'dump', 'badging', str(cs.DEBUG_APK)))
    if target < cs.MIN_APP_TARGET:
        raise cc.fail('ISO app target below unified mobile floor')
    return dict(debug_sha256=digest, debug_target_sdk=target)


def collect(work: Path, audio: bool, *, dual: bool = False, review: str | None = None,
            live: bool = False, reverse: bool = False) -> dict:
    if reverse and (audio or dual or review is not None):
        raise cc.fail('reverse is a separate silent mode')
    if review is not None and (review not in REVIEW.values() or audio or dual):
        raise cc.fail('review requires a supported sensor-free AVD')
    if live and review not in LIVE_REVIEW.values():
        raise cc.fail('live review requires a supported form')
    profile = cs.PROFILES[review] if review else PROFILE
    if dual and audio:
        raise cc.fail('dual is silent only')
    sdk = Path(os.environ['ANDROID_HOME'])
    if not all(cs.port_free(port) for port in (5037, cs.ADB_PORT, *cs.CONSOLE_PORTS)):
        raise cc.fail('refusing to use an existing adb server or emulator')
    os.environ['ANDROID_AVD_HOME'] = str(work / 'avd')
    (work / 'avd').mkdir()
    subprocess.run([str(sdk / 'cmdline-tools/latest/bin/avdmanager'), 'create', 'avd', '-n', AVD,
                    '-k', profile['image'], '-d', profile['device']], input='no\n', text=True, timeout=120, check=True)
    device = cs.OwnedDevice(sdk)
    server = emulator = None
    try:
        server = cs.start_adb_server(device.adb, work / 'adb-server.log')
        emulator = subprocess.Popen(
            [str(sdk / 'emulator/emulator'), '-avd', AVD, '-port', str(cc.PORT), '-accel', 'on',
             '-no-window', '-no-audio', '-no-boot-anim', '-no-snapshot', '-no-metrics', '-gpu', 'swiftshader_indirect',
             '-camera-back', 'none' if review else 'emulated', '-camera-front', 'none'],
            stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT, start_new_session=True, env=cs.owned_env())
        cc.wait_for_boot(device, emulator)
        verify_device(device, review or 'phone')
        cs.prepare_screen(device)
        app = debug_profile(sdk)
        test_sha = hashlib.sha256(cs.TEST_APK.read_bytes()).hexdigest()
        cs.install(device, cs.DEBUG_APK, app['debug_sha256'])
        if b'Success' not in device.checked('install', '-t', str(cs.TEST_APK), timeout=es.INSTALL_TIMEOUT):
            raise cc.fail('instrumentation install failed')
        if server.poll() is not None or emulator.poll() is not None:
            raise cc.fail('lost owned adb server or emulator')
        if review:
            staged = work / 'screens'
            staged.mkdir()
            capture = instrument_live_review if live else instrument_review
            capture_class = LIVE_REVIEW_CLASS if live else REVIEW_CLASS
            cc.set_font_scale(device, '1.0')
            shots = capture(device, staged, review)
            try:
                cc.set_font_scale(device, '2.0')
                shots += capture(device, staged, review, large=True)
            finally:
                cc.set_font_scale(device, '1.0')
            if len({shot['sha256'] for shot in shots}) != len(shots):
                raise cc.fail('duplicate screenshots across font scales')
            if live:
                return dict(screenshots=shots, **app, test_sha256=test_sha,
                            profile=profile['device'], image=profile['image'], test_class=capture_class, form_factor=review,
                            run_url=os.environ['RUN_URL'], fingerprint=device.shell('getprop', 'ro.build.fingerprint'),
                            limits='Sensor-free live screen review screenshots from synthetic, local UI states only. '
                                   'No receiver, pairing, network, recording or delivery. Host capture proves neither device '
                                   'qualification nor behavior on physical hardware.')
            return dict(screenshots=shots, **app, test_sha256=test_sha,
                        profile=profile['device'], image=profile['image'], test_class=capture_class, form_factor=review,
                        run_url=os.environ['RUN_URL'], fingerprint=device.shell('getprop', 'ro.build.fingerprint'),
                        fixture_sha256='66da9f3cc77b779a0f17e1f1eefaf737c73dcd36e760ad27ae2178468673daca',
                        limits='Debug library UI, private synthetic silent blue clips and a truncated fixture. '
                               'Choice and active screens are isolated native controls with test destination, storage, '
                               'frozen clock, simulated stop callbacks and meter readings; '
                               'no production route, pairing, sensor permissions, recording or live delivery. '
                               'Status fixtures, not actual low storage, crash or recording. Export cancelled; no picker or copy.')
        if dual or reverse:
            proof = {'dual': instrument_dual(device)} if dual else {'reverse': instrument_reverse(device)}
            if dual:
                proof['consumer_loss'] = instrument_dual(device, loss=True)
                proof['video_only'] = instrument_video_only(device)
            return dict(**proof, **app, test_sha256=test_sha,
                        profile=PROFILE['device'], image=PROFILE['image'], test_class=TEST_CLASS,
                        limits='Synthetic phone camera to silent private MP4 and local YUV; dual mode decodes AVC in memory. '
                               'No network, receiver, microphone, preview, physical device or live sharing proof.')
        # Separate instrumentation invocation before any camera or microphone permission grant.
        key = instrument_key(device) if not audio else None
        mic_only = instrument_mic_only(device) if audio else None
        result = dict(takes=instrument(device, audio), **app, test_sha256=test_sha,
                      profile=PROFILE['device'], image=PROFILE['image'], test_class=TEST_CLASS,
                      limits='Debug app, synthetic emulator camera, host audio disabled. Silent UI uses button listeners '
                              'and pre-granted camera permission. Mic-only, share-only and Both exercise native review clicks with '
                              'a test destination and pre-granted permissions; other mic tests use the backend. Not touch delivery, physical '
                             'sensors, audible sound, permission prompts, live sharing or full clip decode.')
        if not audio:
            result['offline_key'] = key
            result['silent_both'] = instrument_survivor(device, 'silent')
            result['restart_recovery'] = instrument_recovery(device)
            result['active_restart'] = instrument_active_restart(device)
            result['injected_capacity'] = instrument_capacity(device)
            result['recreation'] = instrument_recreate(device)
            result['ui'] = instrument_ui(device)
            result['screen_off'] = instrument_screen_off(device)
        else:
            result['mic_only'] = mic_only
            result['share_only'] = instrument_share_only(device)
            result['mic_iso_first'] = instrument_reverse(device, iso_mic=True)
            result['shared_mux'] = instrument_mux(device)
            result['both_controller'] = instrument_controller(device)
            result['both_iso_first'] = instrument_handoff(device)
            result['keep_mic'] = instrument_survivor(device, 'mic')
            result['keep_video'] = instrument_survivor(device, 'video')
            result['record_only_mic'] = instrument_survivor(device, 'record_only')
            result['live_only_mic'] = instrument_survivor(device, 'live_only')
        # Last on this disposable AVD. Never restore the revoked permission.
        result['permission_loss'] = instrument_active_restart(device, revoke='mic' if audio else 'camera')
        return result
    finally:
        cs.stop_owned(emulator, server)


def run(mode: str, out: Path) -> None:
    head = require_host(mode)
    with tempfile.TemporaryDirectory(prefix='conspect-iso-') as work:
        result = collect(Path(work), mode == 'iso-phone-mic', dual=mode == 'iso-phone-dual',
                         review=REVIEW.get(mode) or LIVE_REVIEW.get(mode),
                         live=mode in LIVE_REVIEW,
                         reverse=mode == 'iso-phone-reverse')
        evidence = out / 'evidence'
        evidence.mkdir(parents=True)
        record = dict(head_sha=head, mode=mode, **result)
        (evidence / 'provenance.json').write_text(json.dumps(record, indent=2) + '\n')
        if mode in REVIEW or mode in LIVE_REVIEW:
            for shot in result['screenshots']:
                name = shot['file']
                (evidence / name).write_bytes((Path(work) / 'screens' / name).read_bytes())
            cs.write_sums(evidence)
    print(json.dumps(record))


if __name__ == '__main__':
    if len(sys.argv) != 3:
        sys.exit('usage: ci_iso_phone.py iso-phone|iso-phone-mic|iso-phone-dual|iso-phone-reverse|iso-review-phone|iso-review-tablet|live-review-phone|live-review-tablet <out-dir>')
    run(sys.argv[1], Path(sys.argv[2]))

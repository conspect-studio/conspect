"""Local, aggregate-only inspection of a consented Android test export. No qualification verdict."""
import argparse
import json
import math
import os
import re
import subprocess
import sys
from fractions import Fraction
from pathlib import Path


class PictureStats:
    def __init__(self, time_base):
        try:
            self.scale = Fraction(time_base)
        except (ValueError, ZeroDivisionError, TypeError):
            raise ValueError('invalid time base') from None
        if self.scale <= 0:
            raise ValueError('invalid time base')
        self.count = self.maximum = self.gaps = self.repeats = self.regressions = 0
        self.over_50ms = 0
        self.first = self.last = None

    def add(self, pts):
        if self.last is None:
            self.first = pts
        else:
            delta = pts - self.last
            self.regressions += delta < 0
            self.repeats += delta == 0
            self.maximum = max(self.maximum, delta)
            self.over_50ms += delta * self.scale.numerator * 20 > self.scale.denominator
            self.gaps += delta * self.scale.numerator * 10 > self.scale.denominator
        self.count += 1
        self.last = pts

    def summary(self, minimum_span=None):
        if self.count < 2 or self.last <= self.first:
            raise ValueError('no usable picture span')
        span = (self.last - self.first) * self.scale
        rate = (self.count - 1) / span
        interval = self.maximum * self.scale * 1_000_000
        return dict(pictures=self.count, fps=f'{rate.numerator}/{rate.denominator}',
                    picture_span_us_floor=math.floor(span * 1_000_000), minimum_span_seconds=minimum_span,
                    minimum_span_met=None if minimum_span is None else span >= minimum_span,
                    max_interval_us_ceil=-(-interval.numerator // interval.denominator),
                    gaps_over_50ms=self.over_50ms, gaps_over_100ms=self.gaps,
                    repeats=self.repeats, regressions=self.regressions,
                    cadence_in_target=29 <= rate <= 31 and not (self.gaps or self.repeats or self.regressions))


class AudioStats:
    """Union of decoded sample intervals, clipped to the picture span as we go."""

    def __init__(self, time_base, pictures):
        self.scale = Fraction(time_base)
        if self.scale <= 0:
            raise ValueError('invalid audio clock')
        self.previous = None
        self.samples = self.supplied = 0
        self.first = pictures.first * pictures.scale
        self.last = pictures.last * pictures.scale
        self.end = self.first
        self.first_covered = self.last_covered = None
        self.gaps = self.longest_gap = self.longest_after_lead = 0

    def add(self, pts, count):
        if count <= 0 or (self.previous is not None and pts <= self.previous):
            raise ValueError('invalid audio frame')
        self.previous = pts
        self.samples += count
        start = pts * self.scale
        stop = start + Fraction(count, 48000)
        left = min(self.last, max(self.end, start))
        if left > self.end:
            self.gaps += 1
            if self.first_covered is not None:
                self.longest_after_lead = max(self.longest_after_lead, left - self.end)
            self.longest_gap = max(self.longest_gap, left - self.end)
        self.end = max(left, min(stop, self.last))
        if self.end > left:
            if self.first_covered is None:
                self.first_covered = left
            self.last_covered = self.end
        self.supplied += self.end - left

    def edge_gaps(self):
        # A packet after the picture span can advance the gap cursor, not coverage.
        if self.first_covered is None:
            return None, None
        return (math.ceil((self.first_covered - self.first) * 1_000_000),
                math.ceil((self.last - self.last_covered) * 1_000_000))

    def gap_summary(self):
        tail = self.last - self.end
        return self.gaps + (tail > 0), math.ceil(max(self.longest_gap, tail) * 1_000_000)

    def missing_us(self):
        return math.ceil((self.last - self.first - self.supplied) * 1_000_000)


def profile(streams, mic, size=('1280', '720')):
    video = [s for s in streams if s.get('codec_type') == 'video']
    audio = [s for s in streams if s.get('codec_type') == 'audio']
    if len(streams) != 1 + int(mic) or len(video) != 1 or len(audio) != int(mic):
        raise ValueError('unexpected tracks')
    v = video[0]
    if v.get('codec_name') != 'h264' or (str(v.get('width')), str(v.get('height'))) != size:
        raise ValueError('unexpected picture profile')
    if mic and (audio[0].get('codec_name') != 'aac' or audio[0].get('sample_rate') != '48000'):
        raise ValueError('unexpected audio profile')
    return PictureStats(v.get('time_base')), audio[0]['time_base'] if mic else None


def _lines(command):
    # Bound memory even for long takes. Never forward tool diagnostics, metadata or paths.
    env = os.environ.copy()
    env.pop('FFREPORT', None)
    with subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, env=env) as proc:
        try:
            while line := proc.stdout.readline(4096):
                if not line.endswith(b'\n'):
                    raise ValueError('invalid inspection output')
                yield line.decode('ascii').strip()
            if proc.wait() != 0:
                raise ValueError('media inspection failed')
        finally:
            if proc.poll() is None:
                proc.kill()


def _signal(source, pictures):
    # Preserve the original MP4 timeline, including nonzero stream starts. Keep
    # only complete 48 kHz samples between the first and last picture PTS.
    first = math.ceil(pictures.first * pictures.scale * 48000)
    last = math.floor(pictures.last * pictures.scale * 48000)
    if first >= last:
        return False
    key = 'lavfi.astats.Overall.Peak_level'
    filters = (f'atrim=start_pts={first}:end_pts={last},'
               'astats=metadata=1:reset=1:measure_perchannel=none:measure_overall=Peak_level,'
               f'ametadata=mode=print:key={key}:file=-')
    detected = False
    for line in _lines(['ffmpeg', '-nostdin', '-xerror', '-copyts', *source, '-map', '0:a:0',
                        '-af', filters, '-f', 'null', '-']):
        if line.startswith('frame:'):
            continue
        if not line.startswith(key + '='):
            raise ValueError('invalid level output')
        peak = float(line.split('=', 1)[1])
        if peak != -math.inf and not math.isfinite(peak):
            raise ValueError('invalid audio level')
        detected |= peak >= -40
    return detected


def _picture_runs(source, expected):
    # Compare adjacent decoded pictures without retaining a frame list or reporting fingerprints.
    previous = None
    count = pairs = run = longest = 0
    sha256 = raw = False
    for line in _lines(['ffmpeg', '-nostdin', '-xerror', *source, '-map', '0:v:0', '-threads:v', '1',
                        '-fps_mode', 'passthrough', '-f', 'framehash', '-hash', 'sha256', '-']):
        if line.startswith('#'):
            sha256 |= line == '#hash: SHA256'
            raw |= line == '#codec_id 0: rawvideo'
            continue
        fields = [part.strip() for part in line.split(',')]
        if not (sha256 and raw and len(fields) == 6 and fields[0] == '0'
                and re.fullmatch('[0-9a-f]{64}', fields[-1]) and int(fields[4]) > 0):
            raise ValueError('invalid picture comparison')
        count += 1
        same = fields[-1] == previous
        pairs += same
        run = run + 1 if same else 1
        longest = max(longest, run)
        previous = fields[-1]
    if count != expected:
        raise ValueError('picture comparison count mismatch')
    return dict(identical_adjacent_pairs=pairs, longest_identical_run_frames=longest)


def inspect(path, mic, minimum_span=None, *, require_signal=False, compare_pictures=False, require_ordered_video=False,
            size='1280x720'):
    """[size]: the picture size the recording was asked for, WxH (lead, run 51949868154: the 320x180 headroom take
    was refused as 'unexpected picture profile'). Every other caller records 1280x720."""
    if require_signal and not mic:
        raise ValueError('signal check requires microphone audio')
    if minimum_span is not None and (type(minimum_span) is not int or minimum_span <= 0):
        raise ValueError('expected positive whole seconds')
    path = path.resolve(strict=True)
    if not path.is_file():
        raise ValueError('not a local file')
    source = ['-v', 'error', '-protocol_whitelist', 'file', '-f', 'mov', '-enable_drefs', '0',
              '-use_absolute_path', '0', '-threads', '1', '-i', str(path)]
    probe = ['ffprobe', *source, '-of', 'compact=p=0:nk=0', '-show_entries']
    streams = []
    for line in _lines(probe + ['stream=codec_type,codec_name,width,height,time_base,sample_rate,nb_frames:stream_side_data=']):
        if not line:
            continue
        if len(streams) >= 2:
            raise ValueError('unexpected stream count')
        streams.append(dict(field.split('=', 1) for field in line.split('|') if field))
    pictures, audio_scale = profile(streams, mic, tuple(size.split('x', 1)))
    indexed = next(s.get('nb_frames') for s in streams if s['codec_type'] == 'video')
    if indexed not in (None, 'N/A') and not re.fullmatch('[1-9][0-9]*', indexed):
        raise ValueError('invalid video index count')
    for line in _lines(probe + ['frame=pts:frame_side_data=', '-select_streams', 'v:0']):
        if not line:
            continue
        frame = dict(field.split('=', 1) for field in line.split('|') if field)
        pictures.add(int(frame.get('pts', '')))
    result = pictures.summary(minimum_span)
    # A clean decoded prefix can still disagree with the MP4 index. Edit lists
    # can also cause disagreement; flag for review rather than diagnose loss.
    result['indexed_pictures'] = None if indexed in (None, 'N/A') else int(indexed)
    result.update(audio_samples=0, uncovered_audio_us=None, audio_coverage_ok=None, signal_detected=None,
                  max_post_lead_audio_gap_us_ceil=None, audio_gap_count=None, max_audio_gap_us_ceil=None,
                  leading_audio_gap_us_ceil=None, trailing_audio_gap_us_ceil=None)
    if mic:
        audio = AudioStats(audio_scale, pictures)
        for line in _lines(probe + ['frame=pts,nb_samples:frame_side_data=', '-select_streams', 'a:0']):
            if line:
                frame = dict(field.split('=', 1) for field in line.split('|') if field)
                audio.add(int(frame.get('pts', '')), int(frame.get('nb_samples', '')))
        if not audio.samples:
            raise ValueError('no decoded audio')
        span = (pictures.last - pictures.first) * pictures.scale
        # Preserve the existing trailing-gap check even when the lead-in dominates.
        result['max_post_lead_audio_gap_us_ceil'] = math.ceil(
            max(audio.longest_after_lead, audio.last - audio.end) * 1_000_000)
        result['audio_gap_count'], result['max_audio_gap_us_ceil'] = audio.gap_summary()
        result['leading_audio_gap_us_ceil'], result['trailing_audio_gap_us_ceil'] = audio.edge_gaps()
        result.update(audio_samples=audio.samples, uncovered_audio_us=audio.missing_us(),
                      audio_coverage_ok=span - audio.supplied <= min(Fraction(1, 2), span / 2))
    # ffprobe may recover from a damaged frame with a successful exit. Require strict decode too.
    decode = ['ffmpeg', '-nostdin', '-xerror', *source, '-map', '0:v:0', '-map', '0:a?', '-f', 'null', '-']
    for _ in _lines(decode):
        raise ValueError('decoder reported an error')
    if require_signal:
        result['signal_detected'] = _signal(source, pictures)
    result.update(identical_adjacent_pairs=None, longest_identical_run_frames=None)
    if compare_pictures:
        result.update(_picture_runs(source, pictures.count))
    result['video_packet_order_violations'] = None
    if require_ordered_video:
        # SharedMux checks extractor presentation timestamps in packet order,
        # not the potentially reordered frames returned by a decoder.
        previous = -1
        packets = violations = 0
        for line in _lines(probe + ['packet=pts:packet_side_data=', '-select_streams', 'v:0']):
            if not line:
                continue
            pts = int(dict(field.split('=', 1) for field in line.split('|') if field)['pts'])
            violations += pts < 0 or pts <= previous
            previous = pts
            packets += 1
        if packets != pictures.count:
            raise ValueError('cannot compare packet and picture sequences')
        result['video_packet_order_violations'] = violations
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--audio', required=True, choices=('silent', 'mic'))
    parser.add_argument('--require-signal', action='store_true', help='require a decoded peak of at least -40 dBFS during the picture span')
    parser.add_argument('--compare-pictures', action='store_true', help='count adjacent identical decoded pictures (extra decode)')
    parser.add_argument('--require-ordered-video', action='store_true', help='require nonnegative strictly increasing video packet PTS')
    parser.add_argument('--min-span-seconds', type=int, help='minimum first-to-last decoded picture span, whole seconds')
    parser.add_argument('clip', type=Path)
    args = parser.parse_args()
    try:
        result = inspect(args.clip, args.audio == 'mic', args.min_span_seconds, require_signal=args.require_signal,
                         compare_pictures=args.compare_pictures, require_ordered_video=args.require_ordered_video)
    except (OSError, ValueError, RuntimeError, KeyError, ZeroDivisionError):
        print('Inspection failed: check the local export, expected profile and FFmpeg tools.', file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0 if (result['cadence_in_target'] and result['audio_coverage_ok'] is not False
                 and result['indexed_pictures'] in (None, result['pictures'])
                 and result['video_packet_order_violations'] in (None, 0)
                 and result['minimum_span_met'] is not False and result['signal_detected'] is not False) else 1


if __name__ == '__main__':
    sys.exit(main())

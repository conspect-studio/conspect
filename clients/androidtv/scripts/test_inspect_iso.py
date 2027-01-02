import contextlib
import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import inspect_iso as iso


class TimingTests(unittest.TestCase):
    def test_optional_packet_order_is_separate_from_display_cadence(self):
        video = 'codec_type=video|codec_name=h264|width=1280|height=720|time_base=1/30'
        frames = [f'pts={i}' for i in range(90)]
        for prefix, expected in [(None, None), ([0, 1, 2], 0), ([0, 2, 1], 1),
                                 ([0, 1, 1], 1), ([-1, 0, 1], 1), ([2, 1, 0], 2)]:
            args = ['inspect_iso.py', '--audio', 'silent', __file__]
            probes = [[video], frames, []]
            if prefix is not None:
                args.append('--require-ordered-video')
                probes.append([f'pts={i}' for i in prefix] + frames[3:])
            with self.subTest(prefix=prefix), patch.object(iso, '_lines', side_effect=probes) as run, \
                    patch.object(sys, 'argv', args), contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(iso.main(), int(bool(expected)))
                report = json.loads(output.getvalue())
                self.assertTrue(report['cadence_in_target'])
                self.assertEqual(report['video_packet_order_violations'], expected)
                if prefix is not None:
                    self.assertIn('packet=pts', ' '.join(run.call_args.args[0]))

    def test_clean_decoded_prefix_does_not_hide_index_disagreement(self):
        video = 'codec_type=video|codec_name=h264|width=1280|height=720|time_base=1/30'
        frames = [f'pts={i}' for i in range(89)]
        for indexed, status in [('90', 1), ('88', 1), ('89', 0), ('N/A', 0), (None, 0)]:
            stream = video if indexed is None else video + '|nb_frames=' + indexed
            with self.subTest(indexed=indexed), patch.object(iso, '_lines', side_effect=[[stream], frames, []]) as run, \
                    patch.object(sys, 'argv', ['inspect_iso.py', '--audio', 'silent', __file__]), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(iso.main(), status)
                self.assertIn('nb_frames', ' '.join(run.call_args_list[0].args[0]))
                report = json.loads(output.getvalue())
                self.assertTrue(report['cadence_in_target'])
                self.assertEqual(report['pictures'], 89)
                self.assertEqual(report['indexed_pictures'], int(indexed) if indexed not in (None, 'N/A') else None)

    def test_audio_edges_distinguish_late_start_early_stop_and_interior_loss(self):
        video = 'codec_type=video|codec_name=h264|width=1280|height=720|time_base=1/30'
        audio = 'codec_type=audio|codec_name=aac|sample_rate=48000|time_base=1/48000'
        for frames, expected in [([(0, 1), (49024, 46976)], (21334, 0)),
                                 ([(48000, 46976), (97000, 1)], (0, 21334)),
                                 ([(48000, 24000), (73024, 22976)], (0, 0)),
                                 ([(48001, 47998)], (21, 21)),
                                 ([(47000, 50000)], (0, 0)),
                                 ([(0, 1), (96000, 1)], (None, None)),
                                 ([], (None, None))]:
            outputs = [[video, audio] if frames else [video], ['pts=30', 'pts=60']]
            if frames:
                outputs.append([f'pts={pts}|nb_samples={count}' for pts, count in frames])
            with patch.object(iso, '_lines', side_effect=outputs + [[]]):
                report = iso.inspect(Path(__file__), bool(frames))
            self.assertEqual((report['leading_audio_gap_us_ceil'], report['trailing_audio_gap_us_ceil']), expected)
            if frames and expected[0] is None:
                self.assertFalse(report['audio_coverage_ok'])
                self.assertEqual(report['uncovered_audio_us'], 1000000)

    def test_picture_runs_are_adjacent_only_and_do_not_expose_hashes(self):
        rows = ['#hash: SHA256', '#codec_id 0: rawvideo'] + [
            f'0, {i}, {i}, 1, 1382400, {x * 64}' for i, x in enumerate('aaabbacccc')]
        with patch.object(iso, '_lines', return_value=rows) as run:
            report = iso._picture_runs([], 10)
        self.assertEqual(report, dict(identical_adjacent_pairs=6, longest_identical_run_frames=4))
        command = run.call_args.args[0]
        self.assertEqual(command[command.index('-fps_mode') + 1], 'passthrough')
        for bad in (rows[:-1], rows + rows[-1:], rows[:-1] + ['decoder failure'],
                    rows[:-1] + [rows[-1][:-1]], rows[1:]):
            with patch.object(iso, '_lines', return_value=bad), self.assertRaises(ValueError):
                iso._picture_runs([], 10)

    def test_picture_comparison_is_optional_and_separate_from_cadence(self):
        streams = ['codec_type=video|codec_name=h264|width=1280|height=720|time_base=1/30']
        for compare in (False, True):
            with patch.object(iso, '_lines', side_effect=[streams, ['pts=0', 'pts=1'], []]), \
                    patch.object(iso, '_picture_runs', return_value={'identical_adjacent_pairs': 1,
                                                                   'longest_identical_run_frames': 2}) as run:
                report = iso.inspect(Path(__file__), False, compare_pictures=compare)
            self.assertTrue(report['cadence_in_target'])
            self.assertEqual(run.call_count, int(compare))
            self.assertEqual(report['identical_adjacent_pairs'], 1 if compare else None)
            self.assertEqual(report['longest_identical_run_frames'], 2 if compare else None)

    def test_leading_gap_does_not_mask_smaller_packet_hole(self):
        pictures = iso.PictureStats('1/48000')
        pictures.add(0)
        pictures.add(48000)
        audio = iso.AudioStats('1/48000', pictures)
        audio.add(4800, 4800)
        audio.add(13440, 34560)
        self.assertEqual(audio.gap_summary(), (2, 100000))
        self.assertEqual(audio.longest_after_lead * 1000000, 80000)

    def test_equal_uncovered_totals_can_hide_different_longest_gaps(self):
        pictures = iso.PictureStats('1/48000')
        pictures.add(48000)
        pictures.add(96000)
        for frames, expected in [([(48000, 12000), (84000, 12000)], (1, 500000)),
                                 ([(60000, 24000), (60100, 100)], (2, 250000)),
                                 ([(0, 1), (96000, 10), (97000, 10)], (1, 1000000)),
                                 ([(47999, 24001), (72000, 24000)], (0, 0)),
                                 ([(48000, 47999)], (1, 21))]:
            audio = iso.AudioStats('1/48000', pictures)
            for pts, count in frames:
                audio.add(pts, count)
            self.assertEqual(audio.gap_summary(), expected)
            self.assertEqual(audio.gap_summary(), expected)  # querying cannot consume the tail

    def test_inspector_reports_audio_gaps_only_for_selected_audio(self):
        video = 'codec_type=video|codec_name=h264|width=1280|height=720|time_base=1/30'
        audio = 'codec_type=audio|codec_name=aac|sample_rate=48000|time_base=1/48000'
        for mic in (True, False):
            outputs = [[video, audio] if mic else [video], ['pts=0', 'pts=30']]
            if mic:
                outputs.append(['pts=12000|nb_samples=24000'])
            with patch.object(iso, '_lines', side_effect=outputs + [[]]):
                report = iso.inspect(Path(__file__), mic)
            self.assertEqual(report['audio_gap_count'], 2 if mic else None)
            self.assertEqual(report['max_audio_gap_us_ceil'], 250000 if mic else None)
            self.assertIs(report['audio_coverage_ok'], True if mic else None)

    def test_single_frame_loss_visible_even_at_acceptable_average_rate(self):
        stats = iso.PictureStats('1/90000')
        for index in range(61):
            if index != 30:
                stats.add(index * 3000)
        report = stats.summary()
        self.assertTrue(report['cadence_in_target'])
        self.assertEqual(report['gaps_over_50ms'], 1)
        self.assertEqual(report['gaps_over_100ms'], 0)
        self.assertEqual(report['max_interval_us_ceil'], 66667)

    def test_gap_counts_use_strict_thresholds_without_rounding(self):
        stats = iso.PictureStats('1/27000000')
        pts = 10**17
        stats.add(pts)
        for delta in (1349999, 1350000, 1350001, 2700000, 2700001):
            pts += delta
            stats.add(pts)
        self.assertEqual(stats.summary()['gaps_over_50ms'], 3)
        self.assertEqual(stats.summary()['gaps_over_100ms'], 1)

    def test_nonpositive_or_fractional_minimum_rejected_before_open(self):
        for seconds in (0, -1, 0.5, True):
            with self.assertRaises(ValueError):
                iso.inspect(None, False, seconds)

    def test_span_check_does_not_round_up_or_credit_a_final_frame(self):
        origin = 9_000_000_000_000_000
        for delta, expected in [(-1, False), (0, True), (1, True)]:
            stats = iso.PictureStats('1/90000')
            for index in range(54000):
                stats.add(origin + 3000 * index)
            stats.add(origin + 162_000_000 + delta)
            report = stats.summary(1800)
            self.assertTrue(report['cadence_in_target'])
            self.assertEqual(report['minimum_span_met'], expected)
            self.assertEqual(report['picture_span_us_floor'], 1_800_000_000 + (delta * 1_000_000 // 90000))
            self.assertIsNone(stats.summary()['minimum_span_met'])

    def test_full_sample_count_cannot_mask_an_audio_hole(self):
        pictures = iso.PictureStats('1/30')
        for pts in range(61):
            pictures.add(pts)
        audio = iso.AudioStats('1/48000', pictures)
        audio.add(-48000, 72000)
        audio.add(52800, 72000)
        self.assertEqual(audio.missing_us(), 600000)
        with self.assertRaises(ValueError):
            audio.add(52800, 1024)

    def test_overlap_cannot_hide_leading_or_trailing_silence(self):
        pictures = iso.PictureStats('1/90000')
        pictures.add(90000)
        pictures.add(180000)
        audio = iso.AudioStats('1/48000', pictures)
        audio.add(60000, 18000)
        audio.add(66000, 18000)
        self.assertEqual(audio.missing_us(), 500000)

    def test_integer_time_base_and_exact_gap_threshold(self):
        stats = iso.PictureStats('1/90000')
        for pts in (9000000000000000, 9000000000003000, 9000000000012000):
            stats.add(pts)
        self.assertEqual(stats.summary()['fps'], '15/1')
        self.assertEqual(stats.summary()['gaps_over_100ms'], 0)
        stats.add(9000000000021001)
        self.assertEqual(stats.summary()['gaps_over_100ms'], 1)
        self.assertEqual(stats.summary()['max_interval_us_ceil'], 100012)

    def test_repeat_regression_and_no_positive_span_are_not_qualified(self):
        stats = iso.PictureStats('1/30')
        for pts in (2, 2, 1, 5):
            stats.add(pts)
        self.assertEqual(stats.summary()['repeats'], 1)
        self.assertEqual(stats.summary()['regressions'], 1)
        self.assertFalse(stats.summary()['cadence_in_target'])
        for scale in ['0/1', '1/0', '-1/2', 'n/a']:
            with self.assertRaises(ValueError):
                iso.PictureStats(scale)
        with self.assertRaises(ValueError):
            iso.PictureStats('1/30').summary()

    def test_unexpected_or_duplicate_tracks_never_pass(self):
        v = dict(codec_type='video', codec_name='h264', width=1280, height=720, time_base='1/30')
        a = dict(codec_type='audio', codec_name='aac', sample_rate='48000')
        for streams, mic in [([v, a], False), ([v], True), ([v, v], False), ([v, a, a], True),
                             ([v, dict(codec_type='data')], True), ([dict(v, width=800)], False),
                             ([v, dict(a, sample_rate='44100')], True)]:
            with self.assertRaises(ValueError):
                iso.profile(streams, mic)

    def test_the_asked_size_passes_and_only_that_size(self):
        # Lead, run 51949868154: the 320x180 headroom take was refused as 'unexpected picture profile'.
        v = dict(codec_type='video', codec_name='h264', width=320, height=180, time_base='1/30')
        a = dict(codec_type='audio', codec_name='aac', sample_rate='48000', time_base='1/48000')
        iso.profile([v, a], True, ('320', '180'))
        with self.assertRaises(ValueError):
            iso.profile([v, a], True)  # the default is still 1280x720
        with self.assertRaises(ValueError):
            iso.profile([dict(v, width=1280, height=720), a], True, ('320', '180'))


@unittest.skipUnless(shutil.which('ffprobe') and shutil.which('ffmpeg'), 'requires local FFmpeg tools')
class ExportTests(unittest.TestCase):
    def test_signal_check_excludes_silence_and_tone_outside_pictures(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'private signal.mp4'
            for start, amplitude, expected in [(0.1, 0.1, False), (1.3, 0.1, True), (1.3, 0.001, False),
                                               (2.3, 0.1, False), (4, 0.1, False)]:
                subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-y', '-itsoffset', '1', '-f', 'lavfi',
                                '-i', 'color=size=1280x720:rate=30:duration=1', '-f', 'lavfi', '-i',
                                f"aevalsrc='if(between(t,{start},{start + 0.2}),{amplitude}*sin(2*PI*440*t),0)':s=48000:d=3",
                                '-fps_mode', 'passthrough', '-threads', '1', '-c:v', 'libx264', '-c:a', 'aac',
                                str(path)], check=True)
                output = io.StringIO()
                with patch.object(sys, 'argv', ['inspect_iso', '--audio', 'mic', '--require-signal', str(path)]), \
                        contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                    self.assertEqual(iso.main(), 0 if expected else 1)
                report = json.loads(output.getvalue())
                self.assertTrue(report['audio_coverage_ok'])
                self.assertEqual(report['signal_detected'], expected)
                self.assertNotIn('private', output.getvalue())
            self.assertIsNone(iso.inspect(path, True)['signal_detected'])
            with self.assertRaises(ValueError):
                iso.inspect(path, False, require_signal=True)

    def test_short_playable_export_fails_requested_span_even_with_good_cadence(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'private take.mp4'
            subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i',
                            'color=size=1280x720:rate=30:duration=2', '-threads', '1', '-c:v', 'libx264',
                            str(path)], check=True)
            for seconds, code in [(1, 0), (2, 1), (1800, 1)]:
                output = io.StringIO()
                with patch.object(sys, 'argv', ['inspect_iso', '--audio', 'silent', '--min-span-seconds',
                                                str(seconds), str(path)]), contextlib.redirect_stdout(output):
                    self.assertEqual(iso.main(), code)
                result = json.loads(output.getvalue())
                self.assertEqual(result['picture_span_us_floor'], 1_966_666)
                self.assertEqual(result['minimum_span_seconds'], seconds)
                self.assertEqual(result['minimum_span_met'], code == 0)
                self.assertNotIn('private', output.getvalue())

    @classmethod
    def setUpClass(cls):
        encoders = subprocess.check_output(['ffmpeg', '-v', 'error', '-encoders'], text=True)
        if ' libx264 ' not in encoders:
            raise unittest.SkipTest('fixture generation requires libx264')

    def test_decode_silent_audio_mismatch_and_broken_export_without_path_disclosure(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'private test scene.mp4'
            for mic in (False, True):
                args = ['ffmpeg', '-nostdin', '-v', 'error', '-y', '-f', 'lavfi', '-i',
                        'color=size=1280x720:rate=30:duration=1']
                if mic:
                    args += ['-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000:duration=1']
                subprocess.run(args + ['-threads', '1', '-c:v', 'libx264', '-c:a', 'aac',
                                       '-movflags', '+faststart', str(path)], check=True)
                result = iso.inspect(path, mic)
                self.assertTrue(result['cadence_in_target'])
                self.assertEqual(result['pictures'], 30)
                self.assertEqual(result['audio_samples'] > 0, mic)
                self.assertEqual(result['uncovered_audio_us'], 0 if mic else None)
                self.assertNotIn('private', json.dumps(result))
                with self.assertRaises(ValueError):
                    iso.inspect(path, not mic)
            # Keep the index and first decodable pictures but lose the tail.
            with path.open('r+b') as media:
                media.truncate(path.stat().st_size * 3 // 4)
            output = io.StringIO()
            with patch.object(sys, 'argv', ['inspect_iso', '--audio', 'mic', str(path)]), \
                    contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                self.assertEqual(iso.main(), 2)
            self.assertNotIn('private', output.getvalue())
            self.assertNotIn('pictures', output.getvalue())
            path.write_bytes(b'not an MP4')
            with self.assertRaises(ValueError) as error:
                iso.inspect(path, False)
            self.assertNotIn('private', str(error.exception))

    def test_early_audio_end_does_not_pass_on_video_cadence_alone(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'short audio.mp4'
            subprocess.run(['ffmpeg', '-nostdin', '-v', 'error', '-f', 'lavfi', '-i',
                            'color=size=1280x720:rate=30:duration=1', '-f', 'lavfi', '-i',
                            'sine=sample_rate=48000:duration=0.2', '-threads', '1', '-c:v',
                            'libx264', '-c:a', 'aac', str(path)], check=True)
            output = io.StringIO()
            with patch.object(sys, 'argv', ['inspect_iso', '--audio', 'mic', str(path)]), \
                    contextlib.redirect_stdout(output):
                self.assertEqual(iso.main(), 1)
            result = json.loads(output.getvalue())
            self.assertTrue(result['cadence_in_target'])
            self.assertGreater(result['uncovered_audio_us'], 500000)

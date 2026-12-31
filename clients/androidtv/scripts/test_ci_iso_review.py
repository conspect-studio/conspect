import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest
from unittest.mock import Mock, patch

import ci_iso_phone as iso
import emulator_smoke as es


class ReviewTests(unittest.TestCase):
    def test_paired_workflow_only_publishes_complete_matching_evidence(self):
        workflow = (es.ROOT.parents[1] / '.github/workflows/android-tv-capture.yml').read_text()
        step = workflow.split('      - name: boot and capture\n', 1)[1].split('\n      - ', 1)[0]
        script = textwrap.dedent(step.split('        run: |\n', 1)[1])
        fixture = '''
python3() {
  if [[ $1 != scripts/ci_iso_phone.py ]]; then command python3 "$@"; return; fi
  [[ "$2" == "${FORM_FACTOR%-pair}-${3##*/}" ]] || return 8
  debug=app; test=instrumentation
  if [[ $2 == *-review-tablet ]]; then
    case "$FAILURE" in
      capture) return 9 ;;
      app) debug=other ;;
      test) test=other ;;
    esac
  fi
  mkdir -p "$3/evidence"
  printf '{"debug_sha256":"%s","test_sha256":"%s"}\\n' "$debug" "$test" > "$3/evidence/provenance.json"
}
'''
        for pair in ('iso-review-pair', 'live-review-pair'):
            self.assertIn(pair, workflow.split('options:', 1)[1].splitlines()[0])
            for failure, status in (('', 0), ('capture', 9), ('app', 1), ('test', 1)):
                self.check_pair(script, fixture, pair, failure, status)

    def check_pair(self, script, fixture, pair, failure, status):
        with self.subTest(pair=pair, failure=failure), tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                ['bash', '-euo', 'pipefail', '-c', fixture + script],
                env=dict(os.environ, FORM_FACTOR=pair, RUNNER_TEMP=tmp, FAILURE=failure),
                capture_output=True, text=True, timeout=15,
            )
            self.assertEqual(result.returncode, status, result.stdout + result.stderr)
            evidence = Path(tmp) / 'android-shell-capture' / 'evidence'
            self.assertEqual(evidence.exists(), status == 0)
            if status == 0:
                self.assertEqual({p.name for p in evidence.iterdir()}, {'phone', 'tablet'})
                for form in ('phone', 'tablet'):
                    self.assertTrue((evidence / form / 'provenance.json').is_file())

    def test_fresh_review_avds_have_no_camera_or_audio(self):
        for form in ('phone', 'tablet'):
            with self.subTest(form=form), tempfile.TemporaryDirectory() as tmp, patch.dict(iso.os.environ, ANDROID_HOME=tmp), \
                    patch.object(iso.cs, 'port_free', return_value=True), patch.object(iso.subprocess, 'run') as create, \
                    patch.object(iso.subprocess, 'Popen') as launch, patch.object(iso.cs, 'start_adb_server'), \
                    patch.object(iso.cs, 'stop_owned'), patch.object(iso.cc, 'wait_for_boot'), \
                    patch.object(iso.cs, 'OwnedDevice') as device:
                with self.assertRaises(es.Fail):
                    iso.collect(Path(tmp), False, review=form)
                self.assertIn(iso.cs.PROFILES[form]['image'], create.call_args.args[0])
                args = launch.call_args.args[0]
                self.assertIn('-no-audio', args)
                for camera in ('-camera-back', '-camera-front'):
                    self.assertEqual(args[args.index(camera) + 1], 'none')
                device.return_value.checked.assert_not_called()
        for form, audio, dual in [('phone', True, False), ('tablet', False, True), ('tv', False, False)]:
            with self.assertRaises(es.Fail):
                iso.collect(Path('.'), audio, dual=dual, review=form)

    def test_only_complete_label_checked_screenshot_sequence_and_no_media(self):
        device = Mock()
        library = ['list', 'normal', 'partial', 'export-warning', 'cancel', 'low-space', 'recovered', 'unknown',
                   'unplayable', 'no-export', 'repair-delete-confirm', 'repair-delete-cancel']
        prior = library + ['choice-off', 'choice-live-mic', 'choice-record-mic', 'choice-mic-only']
        names = prior + ['active-both', 'active-mic-only', 'active-saving', 'active-file-only']
        start = 'INSTRUMENTATION_STATUS_CODE: 1\n'
        body = ''.join(f'INSTRUMENTATION_STATUS: iso_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n' for name in names)
        end = 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1'
        good = start + body + end
        old = start + ''.join(f'INSTRUMENTATION_STATUS: iso_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n' for name in library) + end
        incomplete = start + ''.join(f'INSTRUMENTATION_STATUS: iso_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n' for name in prior) + end
        for bad in (old, incomplete, good.replace('INSTRUMENTATION_STATUS: iso_review=no-export\nINSTRUMENTATION_STATUS_CODE: 2\n', ''),
                    good.replace('active-saving', 'active-both'),
                    good.replace('choice-live-mic', 'choice-record-mic'), good.replace('cancel', 'other'),
                    good.replace('CODE: 0', 'CODE: -3'), start + end, good + good):
            device.shell.return_value = bad
            with self.assertRaises(es.Fail):
                iso.instrument_review(device, Path('.'), 'phone')
        device.checked.assert_not_called()
        device.shell.return_value = good
        device.checked.side_effect = [f'{name}IEND'.encode() + b'\xaeB`\x82' for name in names]
        with tempfile.TemporaryDirectory() as tmp, patch.object(iso.cc, 'png_stats', return_value=(1080, 2400, 100000)):
            shots = iso.instrument_review(device, Path(tmp), 'tablet')
            self.assertEqual([shot['state'] for shot in shots], names)
            self.assertEqual(sorted(p.name for p in Path(tmp).iterdir()), sorted(f'{name}.png' for name in names))
        for call in device.shell.call_args_list:
            self.assertNotIn('grant', call.args)
        self.assertEqual([c.args[-1] for c in device.checked.call_args_list], [f'cache/iso-review/{name}.png' for name in names])

    def test_large_text_requires_both_repair_states_and_separate_files(self):
        states = ['unplayable', 'no-export', 'repair-delete-confirm', 'repair-delete-cancel']
        device = Mock()
        start = 'INSTRUMENTATION_STATUS_CODE: 1\n'
        body = ''.join(f'INSTRUMENTATION_STATUS: iso_review={state}\nINSTRUMENTATION_STATUS_CODE: 2\n' for state in states)
        end = 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1'
        with tempfile.TemporaryDirectory() as tmp, patch.object(iso, 'review_png', return_value=(1080, 2400, 100000)):
            staged = Path(tmp)
            device.shell.return_value = start + body.replace('no-export', 'unplayable') + end
            with self.assertRaises(es.Fail):
                iso.instrument_review(device, staged, 'phone', large=True)
            device.checked.assert_not_called()
            device.shell.return_value = start + body + end
            device.checked.side_effect = [state.encode() for state in states]
            shots = iso.instrument_review(device, staged, 'phone', large=True)
            self.assertEqual([s['font_scale'] for s in shots], ['2.0'] * len(states))
            self.assertEqual([s['file'] for s in shots], [f'{state}-200.png' for state in states])
            self.assertEqual([c.args[-1] for c in device.checked.call_args_list],
                             [f'cache/iso-review-large/{state}.png' for state in states])
            args = device.shell.call_args.args
            self.assertEqual(args[args.index('isoScale') + 1], '2.0')

    def test_run_publishes_large_text_files_with_normal_evidence(self):
        def collect(work, *args, **kwargs):
            (work / 'screens').mkdir()
            shots = []
            for name, scale in [('unplayable.png', '1.0'), ('unplayable-200.png', '2.0')]:
                (work / 'screens' / name).write_bytes(name.encode())
                shots.append(dict(file=name, font_scale=scale))
            return dict(screenshots=shots)

        with tempfile.TemporaryDirectory() as tmp, patch.object(iso, 'require_host', return_value='a' * 40), \
                patch.object(iso, 'collect', side_effect=collect):
            out = Path(tmp)
            iso.run('iso-review-phone', out)
            evidence = out / 'evidence'
            for name in ('unplayable.png', 'unplayable-200.png'):
                self.assertEqual((evidence / name).read_bytes(), name.encode())
            provenance = json.loads((evidence / 'provenance.json').read_text())
            self.assertEqual(provenance['head_sha'], 'a' * 40)
            self.assertEqual({s['file']: s['font_scale'] for s in provenance['screenshots']},
                             {'unplayable.png': '1.0', 'unplayable-200.png': '2.0'})
            checksums = (evidence / 'SHA256SUMS').read_text().splitlines()
            self.assertCountEqual(checksums, [f'{hashlib.sha256((evidence / name).read_bytes()).hexdigest()}  {name}'
                                              for name in ('unplayable.png', 'unplayable-200.png', 'provenance.json')])

    def test_rejects_blank_or_untrusted_screenshot(self):
        with self.assertRaises(es.Fail):
            iso.review_png(b'not a png')
        with patch.object(iso.cc, 'png_stats', return_value=(1080, 2400, 0)), self.assertRaises(es.Fail):
            iso.review_png(b'IEND\xaeB`\x82')

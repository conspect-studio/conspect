from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

import ci_iso_phone as iso
import emulator_smoke as es


class IsoPhoneTests(unittest.TestCase):
    def test_dispatch_keeps_iso_and_live_phone_and_tablet_separate(self):
        for mode, form in {**iso.REVIEW, **iso.LIVE_REVIEW}.items():
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as tmp:
                with patch.object(iso, 'require_host', return_value='a' * 40), \
                        patch.object(iso, 'collect', return_value={'screenshots': []}) as collect:
                    iso.run(mode, Path(tmp))
                    self.assertEqual(collect.call_args.kwargs['review'], form)
                    self.assertEqual(collect.call_args.kwargs['live'], mode in iso.LIVE_REVIEW)

    def test_iso_app_profile_requires_actual_mobile_target(self):
        header = f"package: name='{es.APP_ID}' versionCode='1' compileSdkVersion='37'\nsdkVersion:'23'\n"
        with patch.object(Path, 'read_bytes', return_value=b'abc'), patch.object(iso.cc, 'tool') as tool:
            for target in ('', "targetSdkVersion:'35'", "targetSdkVersion:'36'\ntargetSdkVersion:'35'"):
                tool.return_value = header + target
                with self.assertRaises(es.Fail):
                    iso.debug_profile(Path('sdk'))
            tool.return_value = header + "targetSdkVersion:'36'"
            self.assertEqual(iso.debug_profile(Path('sdk')), dict(
                debug_target_sdk=36, debug_sha256='ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'))
            tool.assert_called_with(str(Path('sdk/build-tools') / iso.cc.BUILD_TOOLS / 'aapt2'),
                                    'dump', 'badging', str(iso.cs.DEBUG_APK))

    def test_share_only_requires_both_stop_orders_and_surviving_media(self):
        first = 'INSTRUMENTATION_STATUS: share_video_first=48000,48001,22,18,12,500000,0,0,0,no-file,idle\n'
        second = 'INSTRUMENTATION_STATUS: share_mic_first=48200,0,28,24,19,600000,7,11,18,no-file,idle\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n' + first + second +
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        result = iso.instrument_share_only(device)
        self.assertEqual(result['video_first']['after_samples'], 48001)
        self.assertEqual(result['mic_first']['after_frames'], 7)
        self.assertEqual(result['mic_first']['submitted_at_mic_stop'], 11)
        self.assertEqual(result['mic_first']['decoded_before_video_stop'], 18)
        self.assertIn('share-only', device.shell.call_args.args)
        for original, altered in [(first, ''), (second, ''), (second, second * 2), ('48000', '47999'),
                                  ('48001', '47999'), ('48200,0', '48200,1'), ('500000,0', '500000,1'),
                                  ('600000,7', '600000,4'), ('600000,7', '600000,17'), ('22,18', '17,18'),
                                  ('7,11,18,no-file', '7,11,17,no-file'), ('7,11,18,no-file', '7,13,20,no-file'),
                                  ('7,11,18,no-file', '7,4,11,no-file'), ('7,11,18,no-file', '7,no-file'),
                                  ('0,0,0,no-file', '0,5,5,no-file'),
                                  ('18,12', '18,19'), ('500000', '99999'), ('no-file', 'saved'), ('idle', 'busy')]:
            device.shell.return_value = good.replace(original, altered)
            with self.assertRaises(es.Fail, msg=altered):
                iso.instrument_share_only(device)

    def test_offline_key_requires_verified_bytes_deletion_and_one_clean_result(self):
        result = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: offline_key='
                  'b721d8a9,software,opaque,verified,changed-rejected,deleted,stale-rejected\n'
                  'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = result
        self.assertEqual(iso.instrument_key(device)['security_level'], 'software')
        self.assertNotIn('grant', device.shell.call_args.args)
        for value in ('software', 'opaque', 'verified', 'changed-rejected', 'deleted', 'stale-rejected',
                      'b721d8a9', 'OK (1 test)', 'CODE: 0'):
            device.shell.return_value = result.replace(value, 'sensitive')
            with self.assertRaises(es.Fail) as failure:
                iso.instrument_key(device)
            self.assertNotIn('sensitive', str(failure.exception))

    def test_recreation_requires_new_activity_interrupted_file_and_no_restart(self):
        stages = ['offline-start', 'shell', 'setup', 'preview', 'record', 'offline-record', 'recreate',
                  'replaced', 'interrupted', 'offline-result', 'unchanged']
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n' + ''.join(
            f'INSTRUMENTATION_STATUS: iso_stage={s}\nINSTRUMENTATION_STATUS_CODE: 2\n' for s in stages)
            + 'INSTRUMENTATION_STATUS: iso_result=RECREATED,false,4123000,720x1280\n'
              'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_recreate(device)['stages'], stages)
        self.assertIn('recreate', device.shell.call_args.args)
        for checkpoint in ('offline-start', 'offline-record', 'offline-result'):
            device.shell.return_value = good.replace(
                f'INSTRUMENTATION_STATUS: iso_stage={checkpoint}\nINSTRUMENTATION_STATUS_CODE: 2\n', '')
            with self.assertRaises(es.Fail):
                iso.instrument_recreate(device)
        for old, new in [('replaced', 'recreate'), ('interrupted', 'saved'), ('unchanged', 'restarted'),
                         ('false', 'true'), ('RECREATED', 'SCREEN_OFF'), ('4123000', '0000001')]:
            device.shell.return_value = good.replace(old, new)
            with self.assertRaises(es.Fail):
                iso.instrument_recreate(device)

    def test_screen_off_requires_finalization_before_wake_and_no_restart(self):
        stages = ['shell', 'setup', 'preview', 'record', 'sleep', 'noninteractive', 'interrupted', 'wake', 'unchanged']
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n' + ''.join(
            f'INSTRUMENTATION_STATUS: iso_stage={s}\nINSTRUMENTATION_STATUS_CODE: 2\n' for s in stages)
            + 'INSTRUMENTATION_STATUS: iso_result=SCREEN_OFF,false,4123000,720x1280\n'
              'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_screen_off(device)['take']['duration_us'], 4123000)
        self.assertIn('screen-off', device.shell.call_args.args)
        for old, new in [('noninteractive', 'interactive'), ('interrupted', 'wake'), ('unchanged', 'restarted'),
                         ('false', 'true'), ('SCREEN_OFF', 'STOPPED'), ('4123000', '0000001')]:
            device.shell.return_value = good.replace(old, new)
            with self.assertRaises(es.Fail):
                iso.instrument_screen_off(device)

    def test_reverse_silent_only_no_grants_for_invalid_combinations(self):
        for kwargs in [{'audio': True}, {'audio': False, 'dual': True}, {'audio': False, 'review': 'phone'}]:
            with self.assertRaises(es.Fail):
                iso.collect(Path('.'), reverse=True, **kwargs)
        device = Mock()
        with patch.object(iso, 'parse_reverse_results'):
            iso.instrument_reverse(device)
        calls = [c.args for c in device.shell.call_args_list]
        self.assertIn(('pm', 'grant', es.APP_ID, 'android.permission.CAMERA'), calls)
        self.assertFalse(any('android.permission.RECORD_AUDIO' in args for args in calls))
        for key, value in [('isoCamera', 'synthetic-ci-avd'), ('isoAudio', 'off'), ('isoReverse', 'stop-iso-first')]:
            self.assertEqual(calls[-1][calls[-1].index(key) + 1], value)

    def test_mic_reverse_requires_distinct_arguments_and_never_grants_permissions(self):
        device = Mock()
        with patch.object(iso, 'parse_reverse_results') as parse:
            iso.instrument_reverse(device, iso_mic=True)
        device.shell.assert_called_once()
        args = device.shell.call_args.args
        self.assertEqual(args[args.index('isoAudio') + 1], 'virtual-mic')
        self.assertEqual(args[args.index('isoReverse') + 1], 'stop-mic-iso-first')
        parse.assert_called_once_with(device.shell.return_value, iso_mic=True)

    def test_reverse_needs_advancing_frames_stable_clip_and_closed_gate(self):
        def event(field, value):
            return f'INSTRUMENTATION_STATUS: {field}={value}\nINSTRUMENTATION_STATUS_CODE: 2\n'
        stages = ['reverse-open', 'reverse-both', 'reverse-finalize', 'reverse-decode', 'reverse-live',
                  'reverse-stop', 'reverse-closed']
        prefix = 'INSTRUMENTATION_STATUS_CODE: 1\n' + ''.join(event('iso_stage', stage) for stage in stages)
        counters = '25,81,3200000,3300000,stable,closed'
        good = (prefix + event('iso_reverse', counters) + event('iso_result', 'ISO_FIRST,false,4100000,1280x720')
                + 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        self.assertEqual(iso.parse_reverse_results(good)['live_only_frames'], 81)
        mic = good.replace('ISO_FIRST,false', 'ISO_MIC_FIRST,true').replace(
            event('iso_stage', 'reverse-finalize'), event('iso_stage', 'reverse-mic-active') + event('iso_stage', 'reverse-finalize')).replace(
            event('iso_stage', 'reverse-live'), event('iso_stage', 'reverse-mic-idle') + event('iso_stage', 'reverse-live'))
        self.assertTrue(iso.parse_reverse_results(mic, iso_mic=True)['take']['aac'])
        with self.assertRaises(es.Fail):
            iso.parse_reverse_results(mic)
        for bad in (good, mic.replace('true', 'false'), mic.replace('reverse-mic-active', 'reverse-mic-idle'),
                    mic.replace('reverse-mic-idle', 'reverse-live'), mic.replace('ISO_MIC_FIRST', 'ISO_FIRST')):
            with self.assertRaises(es.Fail):
                iso.parse_reverse_results(bad, iso_mic=True)
        for old, new in [('25,81', '0,81'), ('25,81', '25,1'), ('3200000', '0'), ('3300000', '999'),
                         ('stable', 'changed'), ('closed', 'open'), ('ISO_FIRST', 'STOPPED'), ('false', 'true'),
                         ('reverse-finalize', 'unexpected'), ('CODE: 0', 'CODE: -3'), (counters, 'sensitive')]:
            with self.assertRaises(es.Fail):
                iso.parse_reverse_results(good.replace(old, new))
        with self.assertRaises(es.Fail) as failure:
            iso.parse_reverse_results(prefix + event('iso_stage', 'sensitive') + 'sensitive' * 500)
        self.assertIn('reverse-closed', str(failure.exception))
        self.assertNotIn('sensitive', str(failure.exception))

    def test_dual_requires_distinct_silent_invocation_and_no_ui_or_mic(self):
        device = Mock()
        with patch.object(iso, 'parse_dual_results'):
            iso.instrument_dual(device)
        calls = [c.args for c in device.shell.call_args_list]
        self.assertIn(('pm', 'grant', es.APP_ID, 'android.permission.CAMERA'), calls)
        self.assertFalse(any('android.permission.RECORD_AUDIO' in args for args in calls))
        self.assertNotIn('isoUi', calls[-1])
        for key, value in [('isoCamera', 'synthetic-ci-avd'), ('isoAudio', 'off'), ('isoDual', 'drained-yuv')]:
            self.assertEqual(calls[-1][calls[-1].index(key) + 1], value)
        with self.assertRaises(es.Fail):
            iso.collect(Path('.'), True, dual=True)

    def test_dual_needs_confirmed_detach_quiet_sink_and_late_decoded_samples(self):
        def event(field, value):
            return f'INSTRUMENTATION_STATUS: {field}={value}\nINSTRUMENTATION_STATUS_CODE: 2\n'
        stages = ['dual-open', 'dual-frames', 'dual-avc', 'dual-detach', 'dual-quiet', 'dual-stop', 'dual-probe', 'dual-decode']
        prefix = 'INSTRUMENTATION_STATUS_CODE: 1\n' + ''.join(event('iso_stage', stage) for stage in stages)
        counts = '31,32,32,2100000,10,3540000,19,14,310000'
        good = (prefix + event('iso_dual', counts) + event('iso_result', 'DUAL_DETACHED,false,6100000,1280x720')
                + 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        proof = iso.parse_dual_results(good)
        self.assertEqual(proof['stages'], stages)
        self.assertEqual(proof['decoded_after_detach'], 10)
        self.assertEqual(proof['secondary_avc_frames'], 19)
        self.assertEqual(proof['secondary_decoded_frames'], 14)
        self.assertEqual(proof['secondary_span_us'], 310000)
        fault = good.replace('dual-detach', 'dual-consumer-loss').replace('DUAL_DETACHED', 'CONSUMER_LOST')
        self.assertEqual(iso.parse_dual_results(fault, loss=True)['decoded_after_detach'], 10)
        with self.assertRaises(es.Fail):
            iso.parse_dual_results(fault)
        for bad in [good, fault.replace('CONSUMER_LOST', 'DUAL_DETACHED'), fault.replace('dual-consumer-loss', 'dual-detach'),
                    fault.replace('31,32,32', '31,32,33'), fault.replace('3540000', '2200000')]:
            with self.assertRaises(es.Fail):
                iso.parse_dual_results(bad, loss=True)
        for invalid in ['19,2,310000', '19,20,310000', '19,14,0', '19,14,99999999', '19']:
            with self.assertRaises(es.Fail):
                iso.parse_dual_results(good.replace('19,14,310000', invalid))
        for old, new in [('31,32,32', '0,32,32'), ('31,32,32', '31,30,30'), ('31,32,32', '31,32,33'),
                         ('2100000', '5000000'), ('10,3540000', '1,3540000'), ('3540000', '7000000'),
                         ('6100000', '3000000'), ('false', 'true'), ('DUAL_DETACHED', 'STOPPED'),
                         ('dual-avc', 'missing'), (',19', ',4'), (',19', ',32'),
                         ('dual-detach', 'unsupported'), ('CODE: 0', 'CODE: -3'), (counts, 'untrusted')]:
            with self.assertRaises(es.Fail):
                iso.parse_dual_results(good.replace(old, new))
        with self.assertRaises(es.Fail) as failure:
            iso.parse_dual_results(prefix + event('iso_stage', 'untrusted') + 'untrusted' * 1000)
        self.assertIn('dual-decode', str(failure.exception))
        self.assertNotIn('untrusted', str(failure.exception))

    def test_capacity_faults_require_both_silent_stops_in_order(self):
        def event(reason):
            return f'INSTRUMENTATION_STATUS: iso_result={reason},false,5312345,720x1280\nINSTRUMENTATION_STATUS_CODE: 2\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n' + event('LOW_SPACE') + event('STALLED_READ') +
                'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(len(iso.instrument_capacity(device)), 2)
        device.shell.assert_called_once()
        args = device.shell.call_args.args
        self.assertEqual(args[args.index('isoCapacity') + 1], 'threshold-and-stall')
        self.assertEqual(args[args.index('isoAudio') + 1], 'off')
        for bad in [good.replace('LOW_SPACE', 'STALLED_READ'), good.replace('false', 'true'),
                    good.replace(event('STALLED_READ'), ''), good.replace('STALLED_READ', 'STOPPED')]:
            device.shell.return_value = bad
            with self.assertRaises(es.Fail):
                iso.instrument_capacity(device)

    def test_recovery_requires_matching_silent_takes_across_force_stop(self):
        def case(reason):
            return ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_result=' + reason +
                    ',false,4123456,720x1280\nINSTRUMENTATION_STATUS_CODE: 2\n'
                    'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        seed, verify = case('PENDING'), case('RECOVERED')
        device = Mock()
        device.shell.side_effect = [seed, '', verify]
        self.assertEqual(iso.instrument_recovery(device)['duration_us'], 4123456)
        first, stop, last = [c.args for c in device.shell.call_args_list]
        self.assertEqual(stop, ('am', 'force-stop', es.APP_ID))
        for args, phase in [(first, 'prepare'), (last, 'verify')]:
            self.assertEqual(args[args.index('isoRecovery') + 1], phase)
            self.assertEqual(args[args.index('isoAudio') + 1], 'off')
        for bad in (seed, verify.replace('false', 'true'), verify.replace('4123456', '4123457'),
                    verify.replace('720x1280', '1280x720'), verify + 'sensitive'):
            device.shell.side_effect = [seed, '', bad]
            with self.assertRaises(es.Fail) as failure:
                iso.instrument_recovery(device)
            self.assertNotIn('sensitive', str(failure.exception))

    def test_active_restart_needs_growth_death_and_fresh_verification(self):
        dead = 'INSTRUMENTATION_RESULT: shortMsg=Process crashed.\nINSTRUMENTATION_CODE: 0'
        verified = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_active=quarantined,65536,256000\n'
                    'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.side_effect = [dead, verified]
        self.assertEqual(iso.instrument_active_restart(device),
                         dict(outcome='quarantined', first_bytes=65536, growing_bytes=256000))
        for call, phase in zip(device.shell.call_args_list, ['kill-writing', 'verify-writing']):
            self.assertEqual(call.args[call.args.index('isoRecovery') + 1], phase)
            self.assertEqual(call.args[call.args.index('isoAudio') + 1], 'off')
        for bad in ([verified, verified], [dead, verified.replace('256000', '65536')],
                    [dead, verified.replace('65536', '0')], [dead, verified.replace('quarantined', 'complete')],
                    [dead, verified.replace('OK (1 test)', 'private')], [dead, dead]):
            device.shell.side_effect = bad
            with self.assertRaises(es.Fail) as failure:
                iso.instrument_active_restart(device)
            self.assertNotIn('private', str(failure.exception))

    def test_revoke_requires_exact_permission_and_denied_restart(self):
        dead = 'INSTRUMENTATION_RESULT: shortMsg=Process crashed.\nINSTRUMENTATION_CODE: 0'
        for permission, audio in [('camera', 'off'), ('mic', 'virtual-mic')]:
            verified = (f'INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_active={permission},denied,recovered,1234,9000\n'
                        'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
            device = Mock()
            device.shell.side_effect = [dead, verified]
            result = iso.instrument_active_restart(device, revoke=permission)
            self.assertEqual(result['revoked'], permission)
            self.assertEqual(result['outcome'], 'recovered')
            for call, phase in zip(device.shell.call_args_list, ['revoke-', 'verify-revoke-']):
                self.assertEqual(call.args[call.args.index('isoRecovery') + 1], phase + permission)
                self.assertEqual(call.args[call.args.index('isoAudio') + 1], audio)
            for bad in [verified.replace('denied', 'granted'), verified.replace(permission, 'other'),
                        verified.replace(permission + ',denied,', '')]:
                device.shell.side_effect = [dead, bad]
                with self.assertRaises(es.Fail):
                    iso.instrument_active_restart(device, revoke=permission)

    def test_mic_only_never_grants_camera_and_checks_both_stops(self):
        review = 'INSTRUMENTATION_STATUS: iso_mic_review=stop,pause,no-file\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_mic=48000,48320,no-camera,idle\n'
                'INSTRUMENTATION_STATUS: iso_shared=96800,34000,42,96,48120,74320,40,49\n' + review +
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_mic_only(device)['paused_samples'], 48320)
        self.assertNotIn('android.permission.CAMERA', str(device.shell.call_args_list))
        for replacement in ['', review * 2, review.replace('pause', 'stop'), review.replace('no-file', 'file')]:
            device.shell.return_value = good.replace(review, replacement)
            with self.assertRaises(es.Fail):
                iso.instrument_mic_only(device)
        for old, bad in [('96800', '95000'), ('34000', '0'), ('42', '60'), ('96,48', '90,48'),
                         ('74320', '71000'), ('40,49', '40,41'), ('iso_shared', 'other')]:
            device.shell.return_value = good.replace(old, bad)
            with self.assertRaises(es.Fail):
                iso.instrument_mic_only(device)
        for token in ['48000', '48320', 'no-camera', 'idle', 'OK (1 test)']:
            device.shell.return_value = good.replace(token, '47999')
            with self.assertRaises(es.Fail):
                iso.instrument_mic_only(device)

    def test_handoff_requires_both_tracks_after_save_and_video_after_mic_stop(self):
        cursor = 'INSTRUMENTATION_STATUS: iso_after_pcm=110000,158000\n'
        video = 'INSTRUMENTATION_STATUS: iso_after_video=60,72,75,80\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_result=BOTH_ISO_FIRST,true,2300000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_handoff=48100,106000,48000,12,5\n' + cursor + video +
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        result = iso.instrument_handoff(device)
        self.assertEqual(result['live_after_save'], 48000)
        self.assertEqual(result['pcm_after_save'], dict(discarded_end=110000, last_end=158000))
        self.assertEqual(result['video_after_save'], dict(submitted=60, decoded=72))
        self.assertEqual(result['video_after_mic_stop'], dict(submitted=75, decoded=80))
        for row in ['', video * 2, video.replace('72', '71'), video.replace('75,80', '71,76'),
                    video.replace('80', '79'), video.replace(',75,80', ''), video.replace('60,72', '0,12')]:
            device.shell.return_value = good.replace(video, row)
            with self.assertRaises(es.Fail):
                iso.instrument_handoff(device)
        for row in ['', cursor * 2, cursor.replace('158000', '157999'), cursor.replace('110000', '105999')]:
            device.shell.return_value = good.replace(cursor, row)
            with self.assertRaises(es.Fail):
                iso.instrument_handoff(device)
        for token in ['true', '720x1280', '48100', '106000', '48000', '12', ',5', 'BOTH_ISO_FIRST']:
            device.shell.return_value = good.replace(token, '0')
            with self.assertRaises(es.Fail):
                iso.instrument_handoff(device)

    def test_single_survivor_requires_matching_track_and_no_revoked_media(self):
        for mode, counts in [('mic', '48000,0'), ('video', '0,8')]:
            cursor = 'INSTRUMENTATION_STATUS: iso_after_pcm=110000,159000\n'
            video = 'INSTRUMENTATION_STATUS: iso_after_video=60,68\n'
            good = ('INSTRUMENTATION_STATUS_CODE: 1\n'
                    f'INSTRUMENTATION_STATUS: iso_result=KEEP_{mode.upper()},true,2300000,720x1280\n'
                    f'INSTRUMENTATION_STATUS: iso_survivor=48100,106000,{counts}\n' + (cursor if mode == 'mic' else video) +
                    'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
            device = Mock()
            device.shell.return_value = good
            result = iso.instrument_survivor(device, mode)
            self.assertEqual(result['ordered_samples'], 106000)
            self.assertEqual(result['pcm_after_save'], dict(discarded_end=110000, last_end=159000) if mode == 'mic' else None)
            self.assertEqual(result['video_after_save'], dict(submitted=60, decoded=68) if mode == 'video' else None)
            device.shell.return_value = good.replace(video, '') if mode == 'video' else video + good
            with self.assertRaises(es.Fail):
                iso.instrument_survivor(device, mode)
            device.shell.return_value = good.replace(cursor, '') if mode == 'mic' else cursor + good
            with self.assertRaises(es.Fail):
                iso.instrument_survivor(device, mode)
            for bad in ['0,0', '48000,8', '47999,0', '0,4', '48000,0,0']:
                device.shell.return_value = good.replace(counts + '\n', bad + '\n')
                with self.assertRaises(es.Fail):
                    iso.instrument_survivor(device, mode)

    def test_record_only_microphone_requires_no_live_audio_at_any_point(self):
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n'
                'INSTRUMENTATION_STATUS: iso_result=KEEP_RECORD_ONLY,true,2300000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_survivor=0,106000,0,8\n'
                'INSTRUMENTATION_STATUS: iso_after_video=60,68\n'
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_survivor(device, 'record_only')['ordered_samples'], 106000)
        for bad in ['1,106000,0,8', '0,106000,1,8', '0,47999,0,8', '0,106000,0,4']:
            device.shell.return_value = good.replace('0,106000,0,8', bad)
            with self.assertRaises(es.Fail):
                iso.instrument_survivor(device, 'record_only')

    def test_live_only_microphone_never_enters_the_silent_file(self):
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n'
                'INSTRUMENTATION_STATUS: iso_result=KEEP_LIVE_ONLY,false,2300000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_survivor=48000,0,48600,0\n'
                'INSTRUMENTATION_STATUS: iso_after_pcm=49000,97600\n'
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_survivor(device, 'live_only')['live_after_save'], 48600)
        self.assertIn('virtual-mic', device.shell.call_args.args)
        device.shell.return_value = good.replace('49000,97600', '48000,97600')
        with self.assertRaises(es.Fail):
            iso.instrument_survivor(device, 'live_only')
        for bad in ['47999,0,48600,0', '48000,1,48600,0', '48000,0,47999,0', '48000,0,48600,1']:
            device.shell.return_value = good.replace('48000,0,48600,0', bad)
            with self.assertRaises(es.Fail):
                iso.instrument_survivor(device, 'live_only')
        device.shell.return_value = good.replace('false', 'true')
        with self.assertRaises(es.Fail):
            iso.instrument_survivor(device, 'live_only')

    def test_silent_both_requires_no_permission_audio_or_ordered_samples(self):
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n'
                'INSTRUMENTATION_STATUS: iso_result=KEEP_SILENT,false,2300000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_survivor=0,0,0,8\n'
                'INSTRUMENTATION_STATUS: iso_after_video=60,68\n'
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_survivor(device, 'silent')['decoded_after_save'], 8)
        self.assertIn('off', device.shell.call_args.args)
        for bad in ['1,0,0,8', '0,1,0,8', '0,0,1,8', '0,0,0,4']:
            device.shell.return_value = good.replace('0,0,0,8', bad)
            with self.assertRaises(es.Fail):
                iso.instrument_survivor(device, 'silent')
        device.shell.return_value = good.replace('false', 'true')
        with self.assertRaises(es.Fail):
            iso.instrument_survivor(device, 'silent')

    def test_controller_requires_secondary_media_continuation_and_saved_picture(self):
        stall = 'INSTRUMENTATION_STATUS: iso_pcm_stall=2100,51000,50000,147960,147200,148160\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_result=BOTH_SAVED,true,5600000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_both=30,25,22,500000,48000,258000,96000\n' + stall +
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        result = iso.instrument_controller(device)
        self.assertEqual(result['ordered_samples'], 258000)
        self.assertEqual(result['stall'], dict(elapsed_ms=2100, ordered_growth=97960, skipped_live=96200))
        # Either cursor can lead. Require two seconds plus one full PCM buffer past both.
        device.shell.return_value = good.replace('51000,50000', '50000,51000')
        self.assertEqual(iso.instrument_controller(device)['stall']['ordered_growth'], 96960)
        for token in ['true', '720x1280', '22', '48000', '96000', '258000', 'BOTH_SAVED']:
            device.shell.return_value = good.replace(token, '0')
            with self.assertRaises(es.Fail):
                iso.instrument_controller(device)
        for row in ['', stall * 2, stall.replace('2100', '1999'), stall.replace('51000', '47000'),
                    stall.replace('50000', '51001'), stall.replace('51000', '51201'),
                    stall.replace('147960', '148161'), stall.replace('147960', '146999'),
                    stall.replace('147960', '147000'), stall.replace('147960', '147959'),
                    stall.replace('51000,50000,147960', '50000,51000,147959'),
                    stall.replace('147960,147200,148160', '162001,162001,162961'),
                    stall.replace('148160', '148161'), stall.replace('148160', '147200'),
                    stall.replace('147200,148160', '257041,258001'), stall.replace('50000', 'nan')]:
            device.shell.return_value = good.replace(stall, row)
            with self.assertRaises(es.Fail, msg=row):
                iso.instrument_controller(device)

    def test_mux_needs_both_secondary_consumers_and_a_decoded_clip(self):
        steps = ''.join(f'INSTRUMENTATION_STATUS: iso_mux_stage={s}\nINSTRUMENTATION_STATUS_CODE: 2\n'
                        for s in ['open', 'camera', 'both', 'continued', 'released', 'muxed'])
        good = (f'INSTRUMENTATION_STATUS_CODE: 1\n{steps}INSTRUMENTATION_STATUS: iso_result=SHARED_MUX,true,3600000,720x1280\n'
                'INSTRUMENTATION_STATUS: iso_mux=30,25,22,500000,48000,168000,96100,166,32000\n'
                'INSTRUMENTATION_STATUS: iso_codec_clock=1234,54321\n'
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_mux(device)['after_detach'], 96100)
        for token in ['true', '720x1280', '22', '48000', '96100', '166', 'iso_mux']:
            device.shell.return_value = good.replace(token, '0')
            with self.assertRaises(es.Fail):
                iso.instrument_mux(device)

    def test_video_only_requires_clean_detach_and_no_file_or_audio(self):
        review = 'INSTRUMENTATION_STATUS: iso_source_pause=14,10,5,170000,no-file,no-mic,resumed-idle\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\nINSTRUMENTATION_STATUS: iso_source=15,12,6,200000,no-file,no-mic,closed\n' + review +
                'INSTRUMENTATION_STATUS_CODE: 2\nINSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        device.shell.return_value = good
        self.assertEqual(iso.instrument_video_only(device)['decoded'], 6)
        args = device.shell.call_args.args
        self.assertEqual(args[args.index('isoDual') + 1], 'video-only')
        self.assertEqual(args[args.index('isoAudio') + 1], 'off')
        for altered in ['', review * 2, review.replace('resumed-idle', 'closed'), review.replace('14,10,5', '14,10,11'),
                        review.replace('170000', '99999'), review.replace('no-mic', 'mic'), review.replace('no-file', 'saved')]:
            device.shell.return_value = good.replace(review, altered)
            with self.assertRaises(es.Fail):
                iso.instrument_video_only(device)
        for bad in ('1,12,6', '15,12,13', '15,12,0', '15,2,2'):
            device.shell.return_value = good.replace('15,12,6', bad)
            with self.assertRaises(es.Fail):
                iso.instrument_video_only(device)
        for token in ['no-file', 'no-mic', 'closed', 'OK (1 test)', '200000']:
            device.shell.return_value = good.replace(token, '0')
            with self.assertRaises(es.Fail):
                iso.instrument_video_only(device)

    def test_ui_is_a_separate_silent_invocation_with_all_guards(self):
        device = Mock()
        device.shell.side_effect = ['', '1', 'proof']
        with patch.object(iso, 'parse_ui_results') as parse:
            iso.instrument_ui(device)
        parse.assert_called_once_with('proof')
        self.assertEqual([c.args for c in device.shell.call_args_list[:-1]], [
            ('am', 'force-stop', es.APP_ID), ('settings', 'get', 'global', 'airplane_mode_on')])
        args = device.shell.call_args.args
        for key, value in [('isoCamera', 'synthetic-ci-avd'), ('isoAudio', 'off'), ('isoUi', 'record-play-delete')]:
            self.assertEqual(args[args.index(key) + 1], value)
        self.assertNotIn('android.permission.RECORD_AUDIO', args)

    def test_cold_ui_refuses_missing_airplane_mode_before_launch(self):
        for value in ('0', 'null', '', '1\n0'):
            device = Mock()
            device.shell.side_effect = ['', value]
            with self.assertRaises(es.Fail):
                iso.instrument_ui(device)
            self.assertEqual(device.shell.call_count, 2)

    def test_requires_silent_ui_decode_and_delete_and_reports_only_safe_stage(self):
        start = 'INSTRUMENTATION_STATUS_CODE: 1\n'
        def event(field, value):
            return f'INSTRUMENTATION_STATUS: {field}={value}\nINSTRUMENTATION_STATUS_CODE: 2\n'
        stages = ['offline-start', 'shell', 'setup', 'preview', 'record', 'offline-record', 'save', 'decode', 'timing', 'library', 'detail', 'play', 'render',
                  'progress', 'pause', 'destination', 'export', 'picker', 'cancel', 'retry', 'save-copy', 'verify-copy',
                  'decode-copy', 'delete', 'confirm', 'empty', 'timing-deleted', 'retained-copy', 'offline-result']
        body = ''.join(event('iso_stage', stage) for stage in stages)
        result = event('iso_result', 'UI_DELETED,false,3456000,720x1280')
        end = 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1'
        counts = '100,3450000,2,0,98,3420000,3,0,98,30000,100000'
        timing = event('iso_timing', counts)
        good = start + body + timing + result + end
        self.assertEqual(iso.parse_ui_results(good)['stages'], stages)
        self.assertEqual(iso.parse_ui_results(good)['timing'], dict(sensor_frames=100, sensor_span_us=3450000,
                         sensor_gaps=2, sensor_regressions=0, media_frames=98, media_span_us=3420000,
                         media_gaps=3, media_regressions=0, export_samples=98, min_delta_us=30000,
                         max_delta_us=100000, nominal_span_seconds='97/30'))
        for media in ('101,3333333,0,0,101,33333,33334', '51,3500000,50,0,51,70000,70000',
                      '3,3450000,1,0,3,50000,3400000', '2,3450000,1,0,2,3450000,3450000'):
            valid = good.replace(counts, '100,3450000,2,0,' + media)
            self.assertEqual(iso.parse_ui_results(valid)['timing']['export_samples'], int(media.split(',')[0]))
        for invalid in ['97,30000,100000', '98,0,100000', '98,40000,100000', '98,30000,50000',
                        '98,60000,30000', '98,30000,3000000', '98,30000']:
            with self.assertRaises(es.Fail):
                iso.parse_ui_results(good.replace('98,30000,100000', invalid))
        for bad in (good.replace(timing, ''), good.replace(timing, timing * 2), good.replace(counts, counts + ',sensitive'),
                    good.replace('100,', '1,'), good.replace('98,', '0,'), good.replace('3450000', '1'),
                    good.replace('3420000', '9900000'), good.replace('2,0,', '2,1,'), good.replace('3,0,', '3,1,'),
                    good.replace('2,0,', '100,0,'), good.replace('3,0,', '98,0,')):
            with self.assertRaises(es.Fail) as failure:
                iso.parse_ui_results(bad)
            self.assertNotIn('sensitive', str(failure.exception))
        for name in ('offline-start', 'offline-record', 'offline-result', 'timing', 'timing-deleted', 'detail', 'play', 'render', 'progress', 'pause', 'picker', 'cancel', 'save-copy',
                     'verify-copy', 'decode-copy', 'delete', 'confirm', 'retained-copy'):
            with self.assertRaises(es.Fail):
                iso.parse_ui_results(good.replace(event('iso_stage', name), ''))
            partial = start + ''.join(event('iso_stage', stage) for stage in stages[:stages.index(name) + 1])
            with self.assertRaisesRegex(es.Fail, f'ISO UI failed at {name}:'):
                iso.parse_ui_results(partial + 'INSTRUMENTATION_STATUS_CODE: -2')
        for bad in (good.replace('false', 'true'), good.replace('720x1280', ''), good.replace('empty', 'play'),
                    good.replace('CODE: 0', 'CODE: -2'), start + body + end, start + result + end):
            with self.assertRaises(es.Fail):
                iso.parse_ui_results(bad)
        with self.assertRaises(es.Fail) as failure:
            iso.parse_ui_results(start + event('iso_stage', 'shell') + event('iso_stage', 'setup') +
                                 event('iso_stage', 'sensitive') + 'sensitive' * 500)
        self.assertIn('setup', str(failure.exception))
        self.assertNotIn('sensitive', str(failure.exception))

    def test_live_review_requires_complete_unique_named_screenshots(self):
        names = iso.LIVE_REVIEW_STATES
        def event(name):
            return f'INSTRUMENTATION_STATUS: live_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n'
        good = ('INSTRUMENTATION_STATUS_CODE: 1\n' + ''.join(event(name) for name in names)
                + 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device = Mock()
        png = b'valid-png-fixture'
        with patch.object(iso, 'review_png', return_value=(720, 1280, 1000)), \
                patch.object(iso.hashlib, 'sha256') as sha:
            sha.return_value.hexdigest.side_effect = [f'{i:064x}' for i in range(12)]
            device.shell.return_value = good
            device.checked.return_value = png
            with tempfile.TemporaryDirectory() as tmp:
                shots = iso.instrument_live_review(device, Path(tmp), 'phone')
                self.assertEqual([shot['state'] for shot in shots], names)
                args = device.shell.call_args.args
                token = args[args.index('liveRun') + 1]
                self.assertEqual([call.args[-1] for call in device.checked.call_args_list],
                                 [f'cache/live-review/{token}/{name}.png' for name in names])
                device.shell.return_value = good.replace(event(names[-1]), '')
                with self.assertRaises(es.Fail):
                    iso.instrument_live_review(device, Path(tmp), 'phone')
                device.shell.return_value = good + event('unexpected')
                with self.assertRaises(es.Fail):
                    iso.instrument_live_review(device, Path(tmp), 'phone')
                device.shell.return_value = good.replace(event(names[0]), event(names[0]) + event(names[0]))
                with self.assertRaises(es.Fail):
                    iso.instrument_live_review(device, Path(tmp), 'phone')
                device.shell.return_value = good.replace('INSTRUMENTATION_CODE: -1', 'INSTRUMENTATION_RESULT: shortMsg=crash\nINSTRUMENTATION_CODE: -1')
                with self.assertRaises(es.Fail):
                    iso.instrument_live_review(device, Path(tmp), 'phone')

    def test_live_review_never_reads_a_previous_capture_even_at_the_same_scale(self):
        device = Mock()
        device.shell.return_value = ('INSTRUMENTATION_STATUS_CODE: 1\n' +
            ''.join(f'INSTRUMENTATION_STATUS: live_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n' for name in iso.LIVE_REVIEW_STATES) +
            'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device.checked.side_effect = lambda *args: args[-1].encode()
        with patch.object(iso, 'review_png', return_value=(720, 1280, 1000)), tempfile.TemporaryDirectory() as tmp:
            runs = []
            for large in (False, True, True):
                device.checked.reset_mock()
                iso.instrument_live_review(device, Path(tmp), 'phone', large=large)
                paths = {call.args[-1] for call in device.checked.call_args_list}
                self.assertTrue(all(paths.isdisjoint(previous) for previous in runs))
                args = device.shell.call_args.args
                token = args[args.index('liveRun') + 1]
                self.assertRegex(token, r'^[0-9a-f]{32}$')
                self.assertEqual(paths, {f'cache/live-review/{token}/{state}.png' for state in iso.LIVE_REVIEW_STATES})
                runs.append(paths)

    def test_live_review_invokes_exact_test_class_at_each_scale_without_permissions(self):
        device = Mock()
        device.shell.return_value = ('INSTRUMENTATION_STATUS_CODE: 1\n' +
            ''.join(f'INSTRUMENTATION_STATUS: live_review={name}\nINSTRUMENTATION_STATUS_CODE: 2\n' for name in iso.LIVE_REVIEW_STATES) +
            'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1')
        device.checked.return_value = b'png'
        with patch.object(iso, 'review_png', return_value=(720, 1280, 1000)), \
                patch.object(iso.hashlib, 'sha256') as sha, tempfile.TemporaryDirectory() as tmp:
            sha.return_value.hexdigest.side_effect = [f'{i:064x}' for i in range(12)]
            iso.instrument_live_review(device, Path(tmp), 'tablet', large=True)
            args = device.shell.call_args.args
            self.assertEqual(args[args.index('-e') + 2], iso.LIVE_REVIEW_CLASS)
            self.assertIn(('isoScale', '2.0'), [tuple(args[i:i + 2]) for i in range(len(args) - 1)])
            self.assertNotIn('android.permission.RECORD_AUDIO', args)

    def test_fresh_emulator_has_no_host_sensors_and_is_stopped_on_failed_verification(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(iso.os.environ, ANDROID_HOME=tmp), \
                patch.object(iso.cs, 'port_free', return_value=False) as free, \
                patch.object(iso.subprocess, 'run'), patch.object(iso.subprocess, 'Popen') as launch, \
                patch.object(iso.cs, 'start_adb_server') as start, patch.object(iso.cs, 'stop_owned') as stop, \
                patch.object(iso.cc, 'wait_for_boot'), patch.object(iso.cs, 'OwnedDevice') as device:
            with self.assertRaises(es.Fail):
                iso.collect(Path(tmp), False)
            launch.assert_not_called()
            start.assert_not_called()
            free.return_value = True
            with self.assertRaises(es.Fail):
                iso.collect(Path(tmp), False)
            options = launch.call_args.args[0]
            self.assertEqual(options[options.index('-camera-back') + 1], 'emulated')
            self.assertEqual(options[options.index('-camera-front') + 1], 'none')
            self.assertIn('-no-audio', options)
            self.assertIn('-no-snapshot', options)
            device.return_value.checked.assert_not_called()
            stop.assert_called_once_with(launch.return_value, start.return_value)

    def test_requires_hosted_manual_dispatch_and_exact_mode(self):
        hosted = dict(GITHUB_ACTIONS='true', GITHUB_EVENT_NAME='workflow_dispatch', RUNNER_ENVIRONMENT='github-hosted',
                      HEAD_SHA='a' * 40, GITHUB_SHA='a' * 40)
        with patch.dict(iso.os.environ, hosted, clear=True), patch.object(iso.subprocess, 'check_output', return_value='a' * 40):
            for key in hosted:
                with patch.dict(iso.os.environ, {key: ''}), self.assertRaises(es.Fail):
                    iso.require_host('iso-phone')
            with self.assertRaises(es.Fail):
                iso.require_host('phone')
            self.assertEqual(iso.require_host('iso-phone-mic'), 'a' * 40)
            self.assertEqual(iso.require_host('iso-phone-dual'), 'a' * 40)
            self.assertEqual(iso.require_host('iso-phone-reverse'), 'a' * 40)

    def test_deny_before_grants(self):
        device = Mock()
        device.shell.return_value = '0'
        with self.assertRaises(es.Fail):
            iso.verify_device(device)
        self.assertFalse(any('grant' in call.args for call in device.shell.call_args_list))

    def test_no_mic_grant_without_separate_mode(self):
        for audio in (False, True):
            device = Mock()
            with patch.object(iso, 'parse_results'):
                iso.instrument(device, audio)
            calls = [c.args for c in device.shell.call_args_list]
            self.assertIn(('pm', 'grant', es.APP_ID, 'android.permission.CAMERA'), calls)
            self.assertEqual(('pm', 'grant', es.APP_ID, 'android.permission.RECORD_AUDIO') in calls, audio)
            self.assertIn('virtual-mic' if audio else 'off', calls[-1])

    def test_decoded_take_must_belong_to_one_successful_progress_event(self):
        start = 'INSTRUMENTATION_STATUS_CODE: 1\n'
        row = 'INSTRUMENTATION_STATUS: iso_result=STOPPED,true,3456000,720x1280\n'
        progress = 'INSTRUMENTATION_STATUS_CODE: 2\n'
        finish = 'INSTRUMENTATION_STATUS_CODE: 0\n'
        summary = 'OK (1 test)\nINSTRUMENTATION_CODE: -1'
        good = start + row + progress + finish + summary
        self.assertEqual(len(iso.parse_results(good, True)), 1)
        for bad in (row + start + progress + finish + summary,
                    start + progress + row + finish + summary,
                    start + progress + finish + row + summary,
                    'INSTRUMENTATION_CODE: 0\n' + good,
                    good.replace(finish, finish + 'INSTRUMENTATION_RESULT: shortMsg=Process crashed.\n'),
                    start + row + progress + 'OK (1 test)\n' + finish + 'INSTRUMENTATION_CODE: -1'):
            with self.subTest(bad=bad), self.assertRaises(es.Fail):
                iso.parse_results(bad, True)

    def test_rejects_missing_decode_wrong_mode_or_unclean_instrumentation(self):
        def case(reason, audio):
            return f'INSTRUMENTATION_STATUS: iso_result={reason},{audio},3456000,720x1280\nINSTRUMENTATION_STATUS_CODE: 2\n'
        start = 'INSTRUMENTATION_STATUS_CODE: 1\n'
        end = 'INSTRUMENTATION_STATUS_CODE: 0\nOK (1 test)\nINSTRUMENTATION_CODE: -1'
        loss = case('LATCHED_DENIAL', 'false')
        silent = start + case('STOPPED', 'false') + case('FOREGROUND_LOST', 'false') + loss + end
        mic = start + case('STOPPED', 'true') + end
        self.assertEqual(len(iso.parse_results(silent, False)), 3)
        self.assertEqual(len(iso.parse_results(mic, True)), 1)
        for bad in (mic, start + end, silent.replace('720x1280', ''), silent.replace('3456000', '0'),
                    silent.replace(loss, ''), silent.replace(loss, loss * 2), silent.replace('LATCHED_DENIAL', 'STOPPED'),
                    silent.replace('FOREGROUND_LOST', 'STOPPED'), silent.replace('OK (1 test)', 'OK (0 tests)'),
                    silent.replace('CODE: 0', 'CODE: -3'), silent + '\nFAILURES!!!', silent + '\n' + silent):
            with self.assertRaises(es.Fail):
                iso.parse_results(bad, False)

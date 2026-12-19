"""HOLD: offline #852 comparison only. No runtime import, rights or capture."""

import hashlib
import json
from pathlib import Path
import sys
import unittest


VECTORS = 'cfa99735d3fd3759b3427bd589067b21a7dd97b2348afafd22a32219494085dc'
FIELDS = ('session proof tenant device instance object grant grantEpoch destination '
          'destinationRevision revokeGeneration operation cameraResource micResource').split()
TRACKS = ('camera', 'mic')


def event(action, track='none', **changes):
    identity = {key: key.lower() + '_a' for key in FIELDS}
    identity['operation'] = 'publish'
    return dict(action=action, track=track, tuple=identity, cameraRight=True,
                micRight=True, cameraConsent=True, micConsent=True) | changes


def selected(step, track):
    return step[track + 'Right'] and step[track + 'Consent']


def replay(steps):
    # The fixture is a single session. A removed track cannot re-enter the
    # eligible set, even if a later event presents a wider permission mask.
    binding = None
    eligible = set()
    live = set()
    results = []
    for step in steps:
        action, track, identity = step['action'], step['track'], step['tuple']
        result = 'denied'
        if action in ('broker', 'pair', 'reconnect'):
            result = 'ignored'
        elif action == 'approve':
            if (binding is None and identity.keys() == set(FIELDS)
                    and identity['operation'] == 'publish'
                    and identity['cameraResource'] != identity['micResource']):
                binding = identity.copy()
                eligible = {t for t in TRACKS if selected(step, t)}
                result = 'accepted'
        elif identity == binding and binding is not None:
            if action in ('revokeSession', 'lock', 'background', 'offline', 'expire'):
                eligible.clear()
                live.clear()
                result = 'stopped'
            elif track in TRACKS:
                if action in ('stop', 'loss', 'revokeTrack'):
                    eligible.discard(track)
                    live.discard(track)
                    result = 'stopped'
                elif action in ('start', 'callback') and track in eligible:
                    if not selected(step, track):
                        if track in live:
                            live.remove(track)
                            eligible.remove(track)
                    elif action == 'start' and track not in live:
                        live.add(track)
                        result = 'accepted'
                    elif action == 'callback' and track in live:
                        result = 'accepted'
        results.append(result)
    return results


class OfflineComparison(unittest.TestCase):
    def test_pin_and_operation(self):
        with self.assertRaises(ValueError):
            compare(b'{}')
        wrong = event('approve')['tuple'] | {'operation': 'inventory'}
        self.assertEqual(replay([event('approve', tuple=wrong),
                                 event('start', 'camera', tuple=wrong)]), ['denied', 'denied'])
        self.assertEqual(replay([event('pair'), event('broker'), event('start', 'camera')]),
                         ['ignored', 'ignored', 'denied'])

    def test_wrong_identity_cannot_start_or_mutate_either_live_track(self):
        for key in FIELDS:
            for track in TRACKS:
                wrong = event('start', track)['tuple']
                wrong[key] = 'changed'
                for action in ('start', 'callback', 'stop', 'loss', 'revokeTrack', 'revokeSession'):
                    with self.subTest(key=key, track=track, action=action):
                        probe = event(action, 'none' if action == 'revokeSession' else track,
                                      tuple=wrong)
                        steps = [event('approve'), event('start', 'camera'), event('start', 'mic'),
                                 probe, event('callback', 'camera'), event('callback', 'mic')]
                        self.assertEqual(replay(steps), ['accepted'] * 3 + ['denied'] + ['accepted'] * 2)
                        self.assertEqual(replay([event('approve'), event('start', track, tuple=wrong)]),
                                         ['accepted', 'denied'])

    def test_right_and_consent_cannot_widen_or_resurrect(self):
        for track, peer in (TRACKS, TRACKS[::-1]):
            for suffix in ('Right', 'Consent'):
                lost = {track + suffix: False}
                self.assertEqual(replay([event('approve', **lost), event('start', track),
                                         event('start', peer)]), ['accepted', 'denied', 'accepted'])
                for action in ('start', 'callback'):
                    steps = [event('approve'), event('start', track), event('start', peer),
                             event('callback', peer, **lost), event(action, track, **lost),
                             event('reconnect'), event('start', track), event('callback', track),
                             event('callback', peer)]
                    self.assertEqual(replay(steps), ['accepted'] * 4 + ['denied', 'ignored',
                                                                        'denied', 'denied', 'accepted'])

    def test_distinct_resources_and_terminal_boundaries(self):
        same = event('approve')
        same['tuple']['cameraResource'] = same['tuple']['micResource']
        self.assertEqual(replay([same, event('start', 'mic')]), ['denied', 'denied'])
        for end in ('revokeSession', 'lock', 'background', 'expire', 'offline'):
            steps = [event('approve'), event('start', 'mic'), event('start', 'camera'),
                     event('start', 'mic'), event(end), event('approve'), event('start', 'camera'),
                     event('callback', 'mic')]
            self.assertEqual(replay(steps), ['accepted'] * 3 + ['denied', 'stopped'] + ['denied'] * 3)

    def test_independent_stop(self):
        for track, peer in (TRACKS, TRACKS[::-1]):
            for end in ('stop', 'loss', 'revokeTrack'):
                steps = [event('approve'), event('start', track), event('start', peer),
                         event(end, track), event('callback', track), event('start', track),
                         event('callback', peer)]
                self.assertEqual(replay(steps), ['accepted'] * 3 + ['stopped', 'denied', 'denied', 'accepted'])


def compare(raw):
    if hashlib.sha256(raw).hexdigest() != VECTORS:
        raise ValueError('not the pinned Web #770 offline fixture')
    fixture = json.loads(raw)
    if fixture['status'] != 'HOLD_OFFLINE':
        raise ValueError('not offline')
    count = 0
    for case in fixture['cases']:
        actual = replay(case['steps'])
        if actual != case['expected']:
            raise ValueError('transition disagreement: ' + case['id'])
        count += len(actual)
    print(f"HOLD_OFFLINE: {len(fixture['cases'])} cases, {count} transitions match")


if __name__ == '__main__':
    if len(sys.argv) == 2:
        compare(Path(sys.argv[1]).read_bytes())
    else:
        unittest.main()

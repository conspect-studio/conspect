"""Aggregate calibrated, continuous two-camera observations; never assign sync quality."""

import json
import sys
from fractions import Fraction


def require(condition):
    if not condition:
        raise ValueError('invalid observation')


def integer(value, signed=False):
    require(type(value) is int and abs(value) < 2**63 and (signed or value >= 0))
    return value


def endpoint(obs):
    require(type(obs) is dict and obs.keys() == {'a_us', 'b_us', 'a_error_us', 'b_error_us'})
    return {'offset_us': integer(obs['b_us'], True) - integer(obs['a_us'], True),
            'uncertainty_us': integer(obs['a_error_us']) + integer(obs['b_error_us'])}


def ppm(value, direction=0):
    # Convert a dimensionless ratio to millionths of a ppm without float rounding.
    scaled = value * 10**12
    if direction == 0:
        units = round(scaled)
    else:
        units = -direction * ((-direction * scaled) // 1)
    whole, fraction = divmod(abs(units), 10**6)
    return f'{"-" if units < 0 else ""}{whole}.{fraction:06d}'


def measure(run):
    require(type(run) is dict and run.keys() == {
        'continuous', 'calibrated', 'elapsed_us', 'elapsed_error_us', 'start', 'end'})
    require(run['continuous'] is True and run['calibrated'] is True)
    elapsed = integer(run['elapsed_us'])
    error = integer(run['elapsed_error_us'])
    require(elapsed > error)
    start, end = endpoint(run['start']), endpoint(run['end'])
    change = end['offset_us'] - start['offset_us']
    uncertainty = start['uncertainty_us'] + end['uncertainty_us']
    corners = [Fraction(delta, duration)
               for delta in (change - uncertainty, change + uncertainty)
               for duration in (elapsed - error, elapsed + error)]
    return {'start': start, 'end': end, 'change_us': change,
            'elapsed_us': elapsed, 'elapsed_error_us': error,
            'drift_ppm': ppm(Fraction(change, elapsed)),
            'bounds_ppm': [ppm(min(corners), -1), ppm(max(corners), 1)],
            'covers_30_minutes': elapsed - error >= 1800 * 10**6,
            'within_endpoint_targets': all(abs(point['offset_us']) <= 20000 and
                                           point['uncertainty_us'] <= 20000 for point in (start, end))}


def unique(pairs):
    result = dict(pairs)
    require(len(pairs) == len(result))
    return result


def main():
    try:
        raw = sys.stdin.buffer.read(4097)
        require(len(raw) <= 4096)
        result = measure(json.loads(raw.decode('utf-8'), object_pairs_hook=unique))
    except (ValueError, OSError, RecursionError):
        print('No estimate: supply one calibrated, uninterrupted observation.', file=sys.stderr)
        return 2
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())

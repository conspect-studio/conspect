"""Replay the moq-probe verdicts over a saved run's artifacts (lead, #1070: script errors show in seconds, not after a
50-minute emulator run). Usage: replay_moq_artifacts.py <artifact dir> [<run log>]. The run log (gh run view --log)
supplies the events; without it there are none and the receiver rows are skipped. The stored command timings
(started_ms, applied_ms) come from each event line, or from older results lines or provenance.json. Without any of
these timings, replay uses the timestamp of the event line, printed after its commands returned."""
import json
import re
import sys
from pathlib import Path

import ci_moq_probe as mp


def events_from_log(text: str) -> list[dict]:
    out = []
    for m in re.finditer(r'(\d{4}-\d\d-\d\dT[\d:.]+)Z background event t=(\d+)s (\S+) exit=\[((?:-?\d+(?:, -?\d+)*)?)\]'
                         r'(?: offset_ms=(-?\d+|None) clock_error_ms=([\d.]+|None))?'
                         r'(?: started_ms=(\d+) applied_ms=(\d+))?', text):
        from datetime import datetime, timezone
        ts = datetime.fromisoformat(m.group(1)[:26]).replace(tzinfo=timezone.utc).timestamp()
        codes = [int(code) for code in m.group(4).split(',') if code.strip()]
        row = dict(t=int(m.group(2)), event=m.group(3), exit=codes, unix_ms=int(ts * 1000))
        # Runs before the measured offset (9e82f26c and older) log none: their events replay as "clock not measured".
        if m.group(5) not in (None, 'None') and m.group(6) not in (None, 'None'):
            row.update(offset_ms=int(m.group(5)), clock_error_ms=float(m.group(6)))
        if m.group(7) is not None:
            row.update(started_ms=int(m.group(7)), applied_ms=int(m.group(8)))
        out.append(row)
    return out


def stored_timings(art: Path, log_text: str) -> dict[str, dict]:
    """Command timings the run stored, by event label. A failed run may have stored none."""
    records = []
    for m in re.finditer(r'Z results: (\{[^\r\n]*\})', log_text):
        records += (json.loads(m.group(1)).get('background') or {}).get('events', [])
    for p in art.rglob('provenance.json'):
        records += json.loads(p.read_text()).get('background_network_commands', [])
    return {r['event']: {k: r[k] for k in ('started_ms', 'applied_ms') if k in r} for r in records}


def replay(art: Path, log: Path | None) -> dict:
    found = {p.name: p for p in art.rglob('*.log')}
    result = {}
    for leg, key in (('play', 'moq_play'), ('publish', 'moq_publish'), ('renew', 'moq_renew')):
        p = found.get(f'{leg}-instrumentation.log')
        if p is None:
            continue
        try:
            result[leg] = mp.parse_status(p.read_text(), key, mp.TEST_METHODS[leg])
        except Exception as exc:
            result[leg] = f'{type(exc).__name__}: {exc}'
    bg = found.get('background-instrumentation.log')
    if bg is not None:
        out = bg.read_text()
        result['bg_verdict'] = mp.bg_verdict(out, mp.bg_events(), mp.NET_LOSS_S)
        recv = found.get('receiver.log')
        log_text = log.read_text() if log is not None else ''
        stored = stored_timings(art, log_text)
        done = [{**stored.get(event['event'], {}), **event} for event in events_from_log(log_text)]
        result['state_change'] = mp.state_changes(out, done)
        result['path_cuts'] = mp.path_cuts(out, done)
        result['unproven_outside_cuts'] = mp.unproven_outside_cuts(out, done)
        if recv is not None and done:
            rtext = recv.read_text()
            rows = mp.receiver_seconds(rtext)
            result['receiver'] = mp.event_gaps(rows, done) if rows else 'no RECV-SECOND lines'
            result['receiver_bad'] = mp.require_receiver(result['receiver']) if rows else []
            result['delivery'] = mp.delivery(out, rtext, done, mp.NET_LOSS_S, offset_ms=mp.median_offset(done))
    return result


if __name__ == '__main__':
    r = replay(Path(sys.argv[1]), Path(sys.argv[2]) if len(sys.argv) > 2 else None)
    print(json.dumps(r, indent=1, default=str)[:20000])

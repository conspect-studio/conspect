// Unit checks of the on-TV remote panel's pure logic in receiver.js (P1): key classification (DOM keys and Android
// TV / Google TV keyCodes), track rows, focus movement, status line, string catalogs. No browser needed.
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { check as mk, finish } from './lib.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const src = readFileSync(path.join(here, '../../crates/multiview-control/src/cast_receiver/receiver.js'), 'utf8');
const checks = [];
const check = (name, pass, got) => checks.push(mk(name, !!pass, String(got), 'pass'));
const pure = src.match(/\/\/ <remote-pure>([\s\S]*?)\/\/ <\/remote-pure>/);
const cat = src.match(/var STRINGS = \{[\s\S]*?\n {2}\};/);
const lang = src.match(/function langName\(code\) \{[\s\S]*?\n {2}\}/);
const clean = src.match(/function cleanText\(v\) \{[\s\S]*?\n {2}\}/);
check('pure block, catalog and cleanText found', pure && cat && clean && lang, pure && cat && clean ? 'found' : 'missing');
if (pure && cat && clean && lang) {
  const api = new Function(`var MAX_TRACKS = 16; var MAX_TRACK_TEXT = 64; var STRINGS_UNUSED = 0; ${cat[0]} ${clean[0]} ${lang[0]} ${pure[1]}
    return { pickStrings, fmt, classifyKey, trackLabel, buildRows, moveFocus, initialFocus, statusLine, STRINGS, statsRows, errorCopy, channelLabel, isRtl };`)();
  const k = (key, keyCode, open) => api.classifyKey({ key, keyCode }, open);
  // closed: every navigation key opens
  for (const [n, key, code] of [['OK/Enter', 'Enter', 13], ['DPAD_CENTER', '', 23], ['Menu', 'ContextMenu', 93], ['KEYCODE_MENU', '', 82],
    ['Info', 'Info', 457], ['Captions', 'ClosedCaptionToggle', 460], ]) {
    check(`closed: ${n} opens`, /^open/.test(k(key, code, false)), k(key, code, false));
  }
  check('closed: Captions lands on Subtitles, Info on stats', k('', 460, false) === 'open-text' && k('Info', 457, false) === 'open-stats' && k('', 457, false) === 'open-stats', 'ok');
  // P6: the first D-pad press opens our panel (CAF's native bar must never be the thing a Google TV user reaches)
  for (const [n, key, code] of [['ArrowUp', 'ArrowUp', 38], ['DPAD_UP', '', 19], ['DPAD_DOWN', '', 20], ['DPAD_LEFT', '', 21], ['DPAD_RIGHT', '', 22],
    ['ArrowRight', 'ArrowRight', 39], ['Settings', 'Settings', 0]]) {
    check(`closed: ${n} opens`, k(key, code, false) === 'open', k(key, code, false));
  }
  for (const [n, key, code] of [['Escape', 'Escape', 27], ['Android Back', '', 4], ['webOS Back', '', 461]]) check(`closed: ${n} is left to the platform`, k(key, code, false) === null, k(key, code, false));
  for (const [n, key, code] of [['letter a', 'a', 65], ['volume', 'AudioVolumeUp', 175], ['letter i', 'i', 73]]) {
    check(`closed: ${n} is ignored`, k(key, code, false) === null, k(key, code, false));
  }
  // open
  const open = { up: [['ArrowUp', 38], ['', 19]], down: [['ArrowDown', 40], ['', 20]], left: [['ArrowLeft', 37], ['', 21]], right: [['ArrowRight', 39], ['', 22]],
    select: [['Enter', 13], ['', 23], [' ', 32]], close: [['Escape', 27], ['', 4], ['GoBack', 0], ['', 461], ['', 10009], ['ContextMenu', 93]], stats: [['Info', 457], ['', 457]] };
  for (const [want, list] of Object.entries(open)) for (const [key, code] of list) check(`open: key=${key || '-'} code=${code} -> ${want}`, k(key, code, true) === want, k(key, code, true));
  check('open: an unrelated key is ignored', k('x', 88, true) === null, k('x', 88, true));
  check('a named key never matches a legacy keyCode (r with 82)', k('r', 82, false) === null && k('r', 82, true) === null, 'ok');
  check('Unidentified falls back to keyCode', k('Unidentified', 82, false) === 'open', 'ok');
  check('null event is ignored', api.classifyKey(null, false) === null && api.classifyKey(undefined, true) === null, 'ok');

  const S = api.STRINGS.en;
  const t = { audio: [{ trackId: 1, name: 'Program', language: 'en' }, { trackId: 2, name: 'Commentary', language: 'de' }, { trackId: 3 }],
    text: [{ trackId: 9, name: 'Captions', language: 'en' }], audioActive: 2, textActive: [] };
  let rows = api.buildRows(t, S);
  check('audio rows: names, active = Commentary', rows.audio.map((r) => r.label).join() === 'Program,Commentary,Track 3' && rows.audio[1].selected && !rows.audio[0].selected, JSON.stringify(rows.audio));
  check('language (named by Intl when available) shown beside a name that does not contain it', rows.audio[1].sub === 'Deutsch' || rows.audio[1].sub === 'de', rows.audio[1].sub);
  check('subtitle list starts with Off, selected when none active', rows.text[0].label === 'Off' && rows.text[0].id === null && rows.text[0].selected && !rows.text[1].selected, JSON.stringify(rows.text));
  rows = api.buildRows({ ...t, textActive: [9] }, S);
  check('active subtitle deselects Off', !rows.text[0].selected && rows.text[1].selected, JSON.stringify(rows.text));
  rows = api.buildRows(null, S);
  check('no tracks: empty audio, Off only', rows.audio.length === 0 && rows.text.length === 1, JSON.stringify(rows));
  check('track names are cleaned of control characters', api.trackLabel({ name: 'A\u0007B' }, 0, S).label === 'AB', api.trackLabel({ name: 'A\u0007B' }, 0, S).label);
  check('initialFocus lands on the active audio', JSON.stringify(api.initialFocus(api.buildRows(t, S))) === '{"tab":0,"row":1}', JSON.stringify(api.initialFocus(api.buildRows(t, S))));
  check('initialFocus with no audio goes to subtitles', api.initialFocus(api.buildRows(null, S)).tab === 1, 'ok');

  const lens = [3, 4, 4, 0];
  const mv = (p, d, l = lens, land) => JSON.stringify(api.moveFocus(p, d, l, land));
  check('down moves, stops at the end', mv({ tab: 0, row: 1 }, 'down') === '{"tab":0,"row":2}' && mv({ tab: 0, row: 2 }, 'down') === '{"tab":0,"row":2}', 'ok');
  check('up goes to the tab strip (row -1) and stops there', mv({ tab: 0, row: 0 }, 'up') === '{"tab":0,"row":-1}' && mv({ tab: 0, row: -1 }, 'up') === '{"tab":0,"row":-1}', 'ok');
  check('down from the strip enters the list', mv({ tab: 1, row: -1 }, 'down') === '{"tab":1,"row":0}', mv({ tab: 1, row: -1 }, 'down'));
  check('right changes tab; from a row it lands on the selected row of the new tab', mv({ tab: 0, row: 2 }, 'right', lens, [0, 2, 0, -1]) === '{"tab":1,"row":2}', mv({ tab: 0, row: 2 }, 'right', lens, [0, 2, 0, -1]));
  check('right from the strip stays on the strip', mv({ tab: 0, row: -1 }, 'right') === '{"tab":1,"row":-1}', 'ok');
  check('left switches back, clamps row to the list', mv({ tab: 1, row: 3 }, 'left', lens, [2, 0, 0, -1]) === '{"tab":0,"row":2}', mv({ tab: 1, row: 3 }, 'left', lens, [2, 0, 0, -1]));
  check('right from the last tab stays', mv({ tab: 3, row: -1 }, 'right') === '{"tab":3,"row":-1}', 'ok');
  check('a tab without rows keeps the focus on the strip', mv({ tab: 2, row: 1 }, 'right', lens) === '{"tab":3,"row":-1}', mv({ tab: 2, row: 1 }, 'right', lens));
  check('null direction re-clamps after the list shrank', mv({ tab: 0, row: 5 }, null) === '{"tab":0,"row":2}', mv({ tab: 0, row: 5 }, null));
  check('long-press jumps: top, bottom, first tab, last tab', mv({ tab: 1, row: 2 }, 'top') === '{"tab":1,"row":0}' && mv({ tab: 1, row: 0 }, 'bottom') === '{"tab":1,"row":3}' && mv({ tab: 2, row: 1 }, 'firsttab').startsWith('{"tab":0') && mv({ tab: 0, row: 1 }, 'lasttab') === '{"tab":3,"row":-1}', 'ok');
  check('open: Captions jumps to subtitles, Tab is swallowed', k('', 460, true) === 'text' && k('Tab', 9, true) === 'tab', 'ok');
  check('Info while open means stats', k('Info', 457, true) === 'stats' && k('', 457, true) === 'stats', 'ok');

  // stats rows: full object, partial object, hostile object
  const nerd = { rung: 'moq', rung_mode: 'locked', conn: 'playing', rtt_ms: 38, live_s: 1.2, lat_glass_s: 1, latency_ms: { median: 900, p95: 1400 }, buffer_s: { video: 1.4, audio: 0.2 },
    bitrate_bps: { video: 4200000, audio: 128000, net: 9e6 }, res: { w: 1920, h: 1080, fps: 29.97 }, frames: { decoded: 1000, dropped: 50, stalls: 2 }, avsync_ms: -12,
    codec: { video: 'avc1.640028', audio: 'mp4a.40.2' }, audio: { ch: 2, hz: 48000 }, sub: { fmt: 'WebVTT', cues: 14 }, seg_ms: 120, seg_avg_ms: 110,
    steps: [{ at_ms: 1000, from: 'webrtc', to: 'hls', reason: 'stall' }], env: { chrome: '126.0.1', build: 'ui2' } };
  const rowsOf = (n) => api.statsRows(n, S, { sid: 'abc123', caf: '3.0.0157', shaka: '4.15.56', keys: 'Enter', now: 6000 });
  const sr = rowsOf(nerd); const get = (sec, kk) => sr.find((r) => r.sec === sec && r.k === kk);
  check('stats: every requested figure is present', ['rung', 'RTT', 'stream', 'build'].every((x) => get(S.sec_conn, x)) && get(S.sec_latency, 'target') && get(S.sec_buffer, 'A/V skew') && get(S.sec_buffer, 'seg fetch') && get(S.sec_video, 'bitrate') && get(S.sec_audio, 'sample rate') && get(S.sec_subs, 'cues') && get(S.sec_sys, 'CAF') && get(S.sec_sys, 'Shaka') && get(S.sec_sys, 'keys'), sr.map((r) => r.k).join());
  check('stats: values formatted (rung, bitrate, skew, dropped, steps)', get(S.sec_conn, 'rung').v === 'MOQ (locked)' && get(S.sec_video, 'bitrate').v === '4.20 Mb/s + 128 kb/s' && get(S.sec_buffer, 'A/V skew').v === '-12 ms' && get(S.sec_video, 'dropped').v === '50 / 1000' && get(S.sec_steps, 'webrtc\u2192hls').v === 'stall 5s', JSON.stringify([get(S.sec_conn, 'rung'), get(S.sec_video, 'bitrate'), get(S.sec_steps, 'webrtc\u2192hls')]));
  check('stats: warnings (dropped > 2 %, low audio buffer)', get(S.sec_video, 'dropped').cls === 'warn' && get(S.sec_buffer, 'audio').cls === 'bad', 'ok');
  const empty = rowsOf(null);
  check('stats: a null or partial object gives n/a rows and never throws', empty.length > 10 && empty.filter((r) => r.v === S.na).length >= 10 && rowsOf({ buffer_s: null, res: null, steps: null }).length > 10, String(empty.length));
  check('stats: row count is bounded (fixed rows + at most 4 steps)', rowsOf({ steps: Array.from({ length: 50 }, (_, i) => ({ at_ms: 1, from: 'a', to: 'b', reason: 'stall' })) }).length <= 40, 'ok');
  check('errorCopy: every kind has title, cause and next step in every language', ['foreign', 'ended', 'network', 'decode', 'generic'].every((kind) => Object.values(api.STRINGS).every((L) => { const c = api.errorCopy(kind, L, 'avc1.64', '905'); return c.title && c.cause && c.next; })), 'ok');
  check('errorCopy: decode names the codec, generic the code, unknown kind falls back', /avc1\.640028/.test(api.errorCopy('decode', S, 'avc1.640028', '').cause) && /905/.test(api.errorCopy('generic', S, '', '905').cause) && api.errorCopy('weird', S).title === S.e_generic_t, 'ok');
  check('channelLabel', api.channelLabel(2, S) === 'Stereo' && api.channelLabel(6, S) === '5.1' && api.channelLabel(3, S) === '3 channels' && api.channelLabel(null, S) === '', 'ok');
  check('rows: audio channel layout is appended to the sub line', /Stereo$/.test(api.buildRows(t, S, () => 2).audio[0].sub) && api.buildRows(t, S, () => 6).audio[1].sub === 'Deutsch \u00b7 5.1' || api.buildRows(t, S, () => 6).audio[1].sub === 'de \u00b7 5.1', JSON.stringify(api.buildRows(t, S, () => 6).audio[1]));
  check('isRtl', api.isRtl('ar-EG') && api.isRtl('he') && !api.isRtl('de') && !api.isRtl(''), 'ok');

  check('status line: all parts', api.statusLine({ state: 'playing', latency: 6.84, width: 1280, height: 720, rung: 'hls' }, S) === 'Playing \u00b7 6.8 s behind live \u00b7 1280\u00d7720 via HLS', api.statusLine({ state: 'playing', latency: 6.84, width: 1280, height: 720, rung: 'hls' }, S));
  check('status line: unknown latency, buffering', api.statusLine({ state: 'buffering', latency: null }, S) === 'Buffering \u00b7 latency unknown', api.statusLine({ state: 'buffering', latency: null }, S));
  check('pickStrings: de-AT -> de, unknown -> en', api.pickStrings('de-AT') === api.STRINGS.de && api.pickStrings('xx') === api.STRINGS.en && api.pickStrings('') === api.STRINGS.en, 'ok');
  const keys = Object.keys(api.STRINGS.en).sort().join();
  const miss = Object.entries(api.STRINGS).filter(([, v]) => Object.keys(v).sort().join() !== keys).map(([l]) => l);
  check('every language has exactly the English keys', miss.length === 0, miss.join() || 'ok');
  check('fmt fills placeholders', api.fmt('{0} of {1}', [1, 2]) === '1 of 2' && api.fmt('{0}', []) === '', 'ok');
}
process.exit(finish('receiver-remote-unit', [{ name: 'remote', checks, metrics: {} }]) ? 1 : 0);

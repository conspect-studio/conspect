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
  const api = new Function(`var MAX_TRACKS = 16; var MAX_TRACK_TEXT = 64; ${cat[0]} ${clean[0]} ${lang[0]} ${pure[1]}
    return { pickStrings, fmt, classifyKey, trackLabel, buildRows, moveFocus, initialFocus, statusLine, STRINGS };`)();
  const k = (key, keyCode, open) => api.classifyKey({ key, keyCode }, open);
  // closed: every navigation key opens
  for (const [n, key, code] of [['OK/Enter', 'Enter', 13], ['DPAD_CENTER', '', 23], ['Menu', 'ContextMenu', 93], ['KEYCODE_MENU', '', 82],
    ['Info', 'Info', 457], ['Captions', 'ClosedCaptionToggle', 460], ]) {
    check(`closed: ${n} opens`, k(key, code, false) === 'open', k(key, code, false));
  }
  // P6: the first D-pad press opens our panel (CAF's native bar must never be the thing a Google TV user reaches)
  for (const [n, key, code] of [['ArrowUp', 'ArrowUp', 38], ['DPAD_UP', '', 19], ['DPAD_DOWN', '', 20], ['DPAD_LEFT', '', 21], ['DPAD_RIGHT', '', 22],
    ['ArrowRight', 'ArrowRight', 39], ['Settings', 'Settings', 0], ['Escape', 'Escape', 27], ['Android Back', '', 4]]) {
    check(`closed: ${n} opens`, k(key, code, false) === 'open', k(key, code, false));
  }
  for (const [n, key, code] of [['letter a', 'a', 65], ['volume', 'AudioVolumeUp', 175], ['letter i', 'i', 73]]) {
    check(`closed: ${n} is ignored`, k(key, code, false) === null, k(key, code, false));
  }
  // open
  const open = { up: [['ArrowUp', 38], ['', 19]], down: [['ArrowDown', 40], ['', 20]], left: [['ArrowLeft', 37], ['', 21]], right: [['ArrowRight', 39], ['', 22]],
    select: [['Enter', 13], ['', 23], [' ', 32]], close: [['Escape', 27], ['', 4], ['GoBack', 0], ['', 461], ['', 10009], ['Info', 457], ['ContextMenu', 93]] };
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
  check('initialFocus lands on the active audio', JSON.stringify(api.initialFocus(api.buildRows(t, S))) === '{"col":0,"row":1}', JSON.stringify(api.initialFocus(api.buildRows(t, S))));
  check('initialFocus with no audio goes to subtitles', api.initialFocus(api.buildRows(null, S)).col === 1, 'ok');

  const lens = [3, 2];
  const mv = (p, d, l = lens) => JSON.stringify(api.moveFocus(p, d, l));
  check('down moves, stops at the end', mv({ col: 0, row: 1 }, 'down') === '{"col":0,"row":2}' && mv({ col: 0, row: 2 }, 'down') === '{"col":0,"row":2}', 'ok');
  check('up stops at the top', mv({ col: 0, row: 0 }, 'up') === '{"col":0,"row":0}', 'ok');
  check('right switches list and clamps the row', mv({ col: 0, row: 2 }, 'right') === '{"col":1,"row":1}', mv({ col: 0, row: 2 }, 'right'));
  check('left switches back', mv({ col: 1, row: 1 }, 'left') === '{"col":0,"row":1}', 'ok');
  check('right from the last list stays', mv({ col: 1, row: 0 }, 'right') === '{"col":1,"row":0}', 'ok');
  check('empty audio list is skipped', mv({ col: 0, row: 0 }, 'left', [0, 2]) === '{"col":1,"row":0}', mv({ col: 0, row: 0 }, 'left', [0, 2]));
  check('null direction re-clamps after the list shrank', mv({ col: 1, row: 5 }, null) === '{"col":1,"row":1}', mv({ col: 1, row: 5 }, null));

  check('status line: all parts', api.statusLine({ state: 'playing', latency: 6.84, width: 1280, height: 720, rung: 'hls' }, S) === 'Playing \u00b7 6.8 s behind live \u00b7 1280\u00d7720 via HLS', api.statusLine({ state: 'playing', latency: 6.84, width: 1280, height: 720, rung: 'hls' }, S));
  check('status line: unknown latency, buffering', api.statusLine({ state: 'buffering', latency: null }, S) === 'Buffering \u00b7 latency unknown', api.statusLine({ state: 'buffering', latency: null }, S));
  check('pickStrings: de-AT -> de, unknown -> en', api.pickStrings('de-AT') === api.STRINGS.de && api.pickStrings('xx') === api.STRINGS.en && api.pickStrings('') === api.STRINGS.en, 'ok');
  const keys = Object.keys(api.STRINGS.en).sort().join();
  const miss = Object.entries(api.STRINGS).filter(([, v]) => Object.keys(v).sort().join() !== keys).map(([l]) => l);
  check('every language has exactly the English keys', miss.length === 0, miss.join() || 'ok');
  check('fmt fills placeholders', api.fmt('{0} of {1}', [1, 2]) === '1 of 2' && api.fmt('{0}', []) === '', 'ok');
}
process.exit(finish('receiver-remote-unit', [{ name: 'remote', checks, metrics: {} }]) ? 1 : 0);

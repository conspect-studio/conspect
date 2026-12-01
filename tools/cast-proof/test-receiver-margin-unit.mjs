// Unit checks of the fast preset's adaptive live margin in receiver.js (<margin-pure> block): step up per stall, cap,
// slow decay, the playhead-reposition constraint (seek range >= rebufferingGoal) at every margin, and the base preset.
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { check as mk, finish } from './lib.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const src = readFileSync(path.join(here, '../../crates/multiview-control/src/cast_receiver/receiver.js'), 'utf8');
const checks = [];
const check = (name, pass, got) => checks.push(mk(name, !!pass, String(got), 'pass'));
const pure = src.match(/\/\/ <margin-pure>([\s\S]*?)\/\/ <\/margin-pure>/);
const consts = [/var FAST_PRESENTATION_DELAY_S = [0-9.]+;/, /var FAST_REBUFFERING_GOAL_S = [0-9.]+;/, /var FAST_AUTO_RESUME_S = [0-9.]+;/, /var FAST_WINDOW_S = [0-9.]+;/,
  /var MARGIN_STEP_S = [0-9.]+;/, /var MARGIN_MAX_S = [0-9.]+;/, /var MARGIN_DECAY_MS = [0-9 *]+;/, /var RETRY = \{[^}]*\};/].map((r) => (r.exec(src) || [''])[0]).join('\n');
const cfg = src.match(/var FAST_SHAKA_CONFIG = \{[\s\S]*?\n {2}\};/);
check('margin-pure block and FAST_SHAKA_CONFIG found', pure && cfg, pure && cfg ? 'found' : 'missing');
if (pure && cfg) {
  const api = new Function(`${consts} ${cfg[0]} ${pure[1]}
    return { marginRaise, marginDecay, marginPlan, FAST_SHAKA_CONFIG, MARGIN_MAX_S, MARGIN_STEP_S, MARGIN_DECAY_MS, FAST_WINDOW_S };`)();
  const c = api.FAST_SHAKA_CONFIG;
  check('base preset: delay 5.5, rebufferingGoal 3, bufferingGoal 10, bufferBehind 10', c.manifest.defaultPresentationDelay === 5.5 && c.streaming.rebufferingGoal === 3 && c.streaming.bufferingGoal === 10 && c.streaming.bufferBehind === 10, JSON.stringify(c.streaming));
  const p0 = api.marginPlan(0);
  check('margin 0 = base: delay 5.5, goal 3, autoResume 3', p0.delay === 5.5 && p0.rebuffering === 3 && p0.autoResume === 3, JSON.stringify(p0));
  let m = 0; const seq = [];
  for (let i = 0; i < 12; i++) { m = api.marginRaise(m); seq.push(m); }
  check('each stall raises one step (0.5 s)', seq[0] === 0.5 && seq[1] === 1 && seq[2] === 1.5, seq.slice(0, 3).join(','));
  check('the raise is capped at +2.5 s', Math.max(...seq) === 2.5 && seq[11] === 2.5, seq.join(','));
  check('no decay before the stable period', api.marginDecay(2, api.MARGIN_DECAY_MS - 1) === 2, api.marginDecay(2, api.MARGIN_DECAY_MS - 1));
  check('one step back after the stable period, floor 0', api.marginDecay(2, api.MARGIN_DECAY_MS) === 1.5 && api.marginDecay(0.5, api.MARGIN_DECAY_MS) === 0 && api.marginDecay(0, 1e9) === 0, 'ok');
  check('stable period is 5 minutes', api.MARGIN_DECAY_MS === 300000, api.MARGIN_DECAY_MS);
  let bad = [];
  for (let k = 0; k <= 5; k++) {
    const p = api.marginPlan(k * 0.5);   // the goal rises with the margin until the 10 s window leaves no more seek range (then 1.5 s)
    // Shaka seek range = window - delay; reposition needs it >= rebufferingGoal. The delay rises by the whole margin.
    if (!(api.FAST_WINDOW_S - p.delay > p.rebuffering)) bad.push(`m${k * 0.5}: seek ${api.FAST_WINDOW_S - p.delay} <= goal ${p.rebuffering}`);
    if (!(p.rebuffering >= 1.5 && p.delay === 5.5 + k * 0.5)) bad.push(`m${k * 0.5}: goal ${p.rebuffering} < 1.5 or delay ${p.delay} off`);
  }
  check('seek range > rebufferingGoal (strict) at every margin step (0..2.5 s)', bad.length === 0, bad.join('; ') || 'ok');
  check('the receiver source has no Object.assign (ES5)', !/Object\.assign/.test(src), 'scan');
  check('own margin seek is not counted as a stall', /now\(\) >= selfSeekUntil/.test(src), 'scan');
  check('delay at the cap is 8 s (latency cost <= +2.5 s)', api.marginPlan(2.5).delay === 8, api.marginPlan(2.5).delay);
  check('autoResume equals rebufferingGoal in every plan', [0, 0.5, 1.5, 2.5].every((x) => api.marginPlan(x).autoResume === api.marginPlan(x).rebuffering), 'ok');
  check('receiver wires the margin: stall raises, tick decays, nerd reports margin_s and a stats row',
    /setMargin\(marginRaise\(marginS\), 'stall'\)/.test(src) && /marginDecay\(marginS,/.test(src) && /margin_s: rung === 'hls' && fast \? marginS : null/.test(src) && /'live margin'/.test(src), 'source scan');
}
process.exit(finish('receiver-margin-unit', [{ name: 'margin', checks, metrics: {} }]) ? 1 : 0);

'use strict';
// Run: node --test crates/multiview-webengine/tests/step_plan.cjs (driven by tests/step_plan.rs)
const test = require('node:test');
const assert = require('node:assert');
const path = require('node:path');
const sp = require(path.join(__dirname, '..', 'src', 'step_plan.cjs'));

const opts = (o = {}) => ({timing: 'equal', frame_ms: 600, end_hold_ms: 1000, max_steps: 12, ...o});
const MIN = 60000;

test('options are bounded like the Rust contract', () => {
  assert.doesNotThrow(() => sp.validateOptions(opts(), 10));
  for (const bad of [{frame_ms: 99}, {frame_ms: 5001}, {end_hold_ms: -1}, {end_hold_ms: 10001},
    {max_steps: 1}, {max_steps: 49}, {timing: 'real'}, {frame_ms: 600.5}, {max_steps: '12'}])
    assert.throws(() => sp.validateOptions(opts(bad), 10), /invalid capture limits/, JSON.stringify(bad));
  assert.throws(() => sp.validateOptions(opts(), 0));
  assert.throws(() => sp.validateOptions(opts(), 31));
  // 48 steps x 5000 ms at 30 fps = 7200 frames: over the 600-frame cap.
  assert.throws(() => sp.validateOptions(opts({max_steps: 48, frame_ms: 5000}), 30), /invalid capture limits/);
});

test('selects the most recent distinct steps in ascending order', () => {
  const ts = [5, 1, 3, 3, 2, 4, -1, 1.5, 6];
  assert.deepStrictEqual(sp.selectSteps(ts, 3), [4, 5, 6]);
  assert.deepStrictEqual(sp.selectSteps(ts, 48), [1, 2, 3, 4, 5, 6]);
  assert.throws(() => sp.selectSteps([7], 12), /radar timeline unavailable/);
  assert.throws(() => sp.selectSteps(null, 12), /radar timeline unavailable/);
  assert.throws(() => sp.selectSteps([1, 2], 1), /radar timeline unavailable/);
});

test('drops a step identical to the previous kept step only', () => {
  const s = (t, hash) => ({t, hash});
  const {kept, dropped} = sp.dedupe([s(1, 'a'), s(2, 'a'), s(3, 'b'), s(4, 'b'), s(5, 'a')]);
  assert.deepStrictEqual(kept.map(k => k.t), [1, 3, 5]);
  assert.strictEqual(dropped, 2);
  assert.throws(() => sp.dedupe([s(1, 'x'), s(2, 'x'), s(3, 'x')]), /fewer than 2 distinct frames/);
});

test('equal timing: integer frame counts and the hold on the last step', () => {
  const p = sp.planFrames({timestamps: [1, 2, 3], timing: 'equal', frameMs: 600, endHoldMs: 1000, fps: 10});
  assert.deepStrictEqual(p.counts, [6, 6, 16]);
  assert.strictEqual(p.holdFrames, 10);
  assert.strictEqual(p.total, 28);
  // 25 fps x 600 ms = 15 frames exactly, hold 0.
  const q = sp.planFrames({timestamps: [1, 2], timing: 'equal', frameMs: 600, endHoldMs: 0, fps: 25});
  assert.deepStrictEqual(q.counts, [15, 15]);
});

test('cumulative rounding keeps the clip length exact and every step >= 1 frame', () => {
  // 100 ms at 1 fps would round to 0 per step; each still gets >= 1.
  const p = sp.planFrames({timestamps: [1, 2, 3], timing: 'equal', frameMs: 100, endHoldMs: 0, fps: 1});
  assert.ok(p.counts.every(c => c >= 1));
  // 333 ms at 3 fps: cumulative 1,2,3,4 frames, never drifting.
  const q = sp.planFrames({timestamps: [1, 2, 3, 4], timing: 'equal', frameMs: 333, endHoldMs: 0, fps: 3});
  assert.deepStrictEqual(q.counts, [1, 1, 1, 1]);
  const r = sp.planFrames({timestamps: [1, 2, 3, 4, 5, 6], timing: 'equal', frameMs: 250, endHoldMs: 0, fps: 6});
  assert.strictEqual(r.total, sp.framesAt(1500, 6));
});

test('proportional timing follows real gaps, mean frame_ms, clamped', () => {
  // Gaps 10,10,20 min; last step gets the mean gap.
  const ts = [0, 10, 20, 40].map(m => 1e12 + m * MIN);
  const d = sp.durations(ts, 'proportional', 600);
  assert.strictEqual(d[0], d[1]);
  assert.ok(d[2] > d[0] * 1.9 && d[2] < d[0] * 2.1, JSON.stringify(d));
  const mean = d.reduce((a, b) => a + b, 0) / d.length;
  assert.ok(Math.abs(mean - 600) <= 1, String(mean));
  // A huge outage gap clamps to 4x and a tiny gap to 1/4.
  const c = sp.durations([0, 1, 2, 3, 4, 5, 6, 7, 1000].map(m => 1e12 + m * MIN), 'proportional', 600);
  assert.ok(c.every(x => x >= 150 && x <= 2400), JSON.stringify(c));
  assert.strictEqual(Math.max(...c), 2400);
  assert.strictEqual(Math.min(...c), 150);
  assert.deepStrictEqual(sp.durations(ts, 'equal', 600), [600, 600, 600, 600]);
});

test('preview durations sum actual planned duration, including end hold', () => {
  const timestamps = Array.from({length: 12}, (_, i) => 1000 + i * 60000);
  const p = sp.planFrames({timestamps, timing: 'equal', frameMs: 200, endHoldMs: 1000, fps: 10});
  const stride = Math.ceil(timestamps.length / 24);
  const selected = [];
  for (let i=0; i<timestamps.length; i+=stride) selected.push(i);
  const durations = selected.map((i,j) => p.counts.slice(i, selected[j+1] ?? timestamps.length).reduce((a,b)=>a+b,0) * 1000 / 10);
  assert.strictEqual(durations.reduce((a,b)=>a+b,0), 3400);
});

test('a plan over the 600-frame cap is refused', () => {
  const ts = Array.from({length: 48}, (_, i) => i + 1);
  assert.throws(() => sp.planFrames({timestamps: ts, timing: 'equal', frameMs: 5000, endHoldMs: 0, fps: 30}),
    /exceeds frame cap/);
});

test('step deadline is the step budget capped by the phase cutoff', () => {
  assert.strictEqual(sp.stepDeadline(1000, 100000, 15000), 16000);
  assert.strictEqual(sp.stepDeadline(1000, 5000, 15000), 5000);
  assert.throws(() => sp.stepDeadline(5000, 5000, 15000), /radar step did not settle/);
  assert.throws(() => sp.stepDeadline(6000, 5000, 15000), /radar step did not settle/);
  assert.doesNotThrow(() => sp.checkDeadline(10, 11));
  assert.throws(() => sp.checkDeadline(11, 11), /radar step did not settle/);
});

test('a stalled awaited call fails with the step error within the bound', async () => {
  // A never-resolving status/timestamp call (a stalled page).
  const start = Date.now();
  await assert.rejects(sp.withinDeadline(new Promise(() => {}), start + 80), /radar step did not settle/);
  const took = Date.now() - start;
  assert.ok(took >= 70 && took < 1000, String(took));
  // Already expired: rejects at once, and a late rejection of the loser is observed.
  await assert.rejects(sp.withinDeadline(Promise.reject(new Error('late')), Date.now() - 1), /did not settle/);
  // Fast calls pass through, including their own failures.
  assert.strictEqual(await sp.withinDeadline(Promise.resolve(7), Date.now() + 1000), 7);
  await assert.rejects(sp.withinDeadline(Promise.reject(new Error('boom')), Date.now() + 1000), /boom/);
});

test('quiescence requires timestamp, tiles, data, overlay and no inflight request', () => {
  const ok = {timestamp: 5, tilesPending: 0, noData: false, overlay: 'radar'};
  assert.ok(sp.stepQuiet(ok, 5, 'radar', 0));
  assert.ok(sp.stepQuiet({...ok, overlay: 'x'}, 5, null, 0));
  assert.ok(!sp.stepQuiet(null, 5, 'radar', 0));
  assert.ok(!sp.stepQuiet({...ok, timestamp: 4}, 5, 'radar', 0));
  assert.ok(!sp.stepQuiet({...ok, tilesPending: 1}, 5, 'radar', 0));
  assert.ok(!sp.stepQuiet({...ok, noData: true}, 5, 'radar', 0));
  assert.ok(!sp.stepQuiet({...ok, overlay: 'wind'}, 5, 'radar', 0));
  assert.ok(!sp.stepQuiet(ok, 5, 'radar', 1));
});

test('settling needs continuous quiescence and restarts on activity', () => {
  const tr = sp.settleTracker(300);
  // Old network activity (before the window) never satisfies settling immediately.
  assert.ok(!tr.observe(1000, true, 0));
  assert.ok(!tr.observe(1200, true, 0));
  // A tile starting mid-window breaks quiescence and restarts the window.
  assert.ok(!tr.observe(1250, false, 0));
  assert.ok(!tr.observe(1300, true, 0));
  assert.ok(!tr.observe(1550, true, 0));
  assert.ok(tr.observe(1600, true, 0));
  // Network activity inside the window pushes it forward.
  const tn = sp.settleTracker(300);
  assert.ok(!tn.observe(0, true, 0));
  assert.ok(!tn.observe(300, true, 200));
  assert.ok(tn.observe(500, true, 200));
  tn.reset();
  assert.ok(!tn.observe(600, true, 200));
});

const NOW = 1800000000000;
const calendar = {dataTsArray:Array.from({length:25},(_,i)=>NOW-(24-i)*5*MIN), timestamps:Array.from({length:37},(_,i)=>NOW-(24-i)*5*MIN)};
test('legacy observed window is sixty minutes without nowcast, sampled end to end', () => {
  assert.deepStrictEqual(sp.weatherSteps(calendar,{max_steps:3},'observed',NOW), [NOW-60*MIN,NOW-30*MIN,NOW]);
});
test('explicit observations and nowcast respect both bounds and require coverage', () => {
  assert.deepStrictEqual(sp.weatherSteps(calendar,{max_steps:3,history_minutes:0,forecast_minutes:60},'observed',NOW),[NOW,NOW+30*MIN,NOW+60*MIN]);
  assert.throws(()=>sp.weatherSteps(calendar,{max_steps:3,history_minutes:180,forecast_minutes:0},'observed',NOW),/range unavailable/);
  assert.throws(()=>sp.weatherSteps(calendar,{max_steps:3,history_minutes:0,forecast_minutes:0},'observed',NOW),/invalid capture/);
  assert.throws(()=>sp.weatherSteps({timestamps:calendar.timestamps},{max_steps:3},'observed',NOW),/timeline unavailable/);
  assert.throws(()=>sp.weatherSteps(calendar,{max_steps:3},'observed',NOW+61*MIN),/timeline unavailable/);
});
test('forecast uses actual nearest model frame, rejects history and short calendars', () => {
  const c={timestamps:Array.from({length:10},(_,i)=>NOW+(i-1)*180*MIN)};
  const o={max_steps:3,history_minutes:0,forecast_minutes:1440};
  assert.deepStrictEqual(sp.weatherSteps(c,o,'forecast',NOW+MIN),[NOW,NOW+720*MIN,NOW+1440*MIN]);
  assert.throws(()=>sp.weatherSteps(c,{...o,history_minutes:10},'forecast',NOW),/invalid capture/);
  assert.throws(()=>sp.weatherSteps(c,{...o,forecast_minutes:10080},'forecast',NOW),/range unavailable/);
  assert.throws(()=>sp.weatherSteps({timestamps:[NOW]},o,'forecast',NOW),/range unavailable/);
  assert.strictEqual(sp.currentWeather(calendar,'observed',NOW),NOW);
});
test('quiescence requires requested actual product readback', () => {
  const state={timestamp:NOW,tilesPending:0,noData:false,overlay:'wind',model:'gfs',mapReady:true};
  assert.strictEqual(sp.stepQuiet(state,NOW,'wind',0,'ecmwf'),false);
  assert.strictEqual(sp.stepQuiet(state,NOW,'wind',0,'gfs'),true);
});

test('public captures never deliver Premium-only history or a watermarked lead-in',()=>{
 const options={max_steps:12,require_premium:false,history_minutes:60,forecast_minutes:0};
 const live={...calendar,premiumEnd:NOW-55*MIN};
 const ts=sp.weatherSteps(live,options,'observed',NOW);
 assert.ok(ts.every(t=>t>live.premiumEnd));
 assert.throws(()=>sp.weatherSteps(live,{...options,history_minutes:120},'observed',NOW),/Premium/);
 assert.throws(()=>sp.weatherSteps(calendar,options,'observed',NOW),/Premium/);
 assert.equal(sp.weatherSteps(live,{...options,require_premium:true,history_minutes:120},'observed',NOW)[0],NOW-120*MIN);
});
test('a requested short forecast never silently produces observations only',()=>{
 const sparse={timestamps:[...calendar.dataTsArray,NOW+60*MIN],dataTsArray:calendar.dataTsArray};
 assert.throws(()=>sp.weatherSteps(sparse,{max_steps:12,history_minutes:60,forecast_minutes:15},'observed',NOW),/range unavailable/);
});

test('observed clock must match the actual requested local minute not just change',()=>{
 const t = new Date(2026,11,14,15,7,53).getTime();
 assert.ok(sp.clockMatches('3:07 PM - 12m ago', t));
 assert.ok(sp.clockMatches('15:07 - in 30m', t));
 assert.ok(sp.clockMatches('15:07', t+500));
 for(const label of ['3:08 PM','3:07 AM','15:06',null,''])assert.ok(!sp.clockMatches(label,t));
});
test('public satellite excludes hatched archive, even inside the provider history cutoff',()=>{
 const c={...calendar,premiumEnd:NOW-60*MIN};
 const req={max_steps:6,overlay:'satellite',history_minutes:60,forecast_minutes:60,require_premium:false};
 assert.throws(()=>sp.weatherSteps(c,req,'observed',NOW),/Premium/);
 assert.throws(()=>sp.weatherSteps(c,{...req,history_minutes:20},'observed',NOW),/Premium/);
 const shots=sp.weatherSteps(c,{...req,history_minutes:0},'observed',NOW);
 assert.equal(shots[0],NOW);
 assert.equal(shots.at(-1),NOW+60*MIN);
});

test('a missing or stale active Windy renderer prevents release even at the correct time',()=>{
 const state={timestamp:NOW,overlay:'radar',model:'radar',tilesPending:0,noData:false};
 for(const mapReady of [false,undefined])assert.equal(sp.stepQuiet({...state,mapReady},NOW,'radar',0,'radar'),false);
 assert.equal(sp.stepQuiet({...state,mapReady:true},NOW,'radar',0,'radar'),true);
});

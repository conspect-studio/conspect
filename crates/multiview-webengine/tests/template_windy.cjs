'use strict';
// Run: node --test crates/multiview-webengine/tests/template_windy.cjs (driven by tests/template_windy.rs)
const test = require('node:test');
const assert = require('node:assert');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const t = require(path.join(__dirname, '..', 'src', 'template_windy.cjs'));

// Minimal fake DOM: elements are {sel, rect, visibility, opacity, display}; querySelectorAll
// answers the guard's "<sel>,<sel> *" query by matching the element's own selector list.
const el = (sels, o = {}) => ({sels, rect: {left: 600, top: 20, right: 650, bottom: 60, width: 50, height: 40}, visibility: 'visible', opacity: '1', display: 'block', ...o});
function run(expression, elements, view = {w: 1280, h: 720}, head = []) {
  const doc = {
    head: {get lastElementChild() { return head[head.length - 1] || null; }, appendChild(n) { head.push(n); }},
    documentElement: {appendChild() {}},
    getElementById: id => head.find(n => n.id === id) || null,
    createElement: () => ({id: '', textContent: '', isConnected: true, remove() { head.splice(head.indexOf(this), 1); }}),
    querySelectorAll: q => {
      const sel = q.split(',')[0];
      return elements.filter(e => e.sels.includes(sel)).map(e => ({...e, getBoundingClientRect: () => e.rect}));
    },
  };
  const ctx = {document: doc, innerWidth: view.w, innerHeight: view.h, getComputedStyle: e => e};
  return vm.runInNewContext(expression, ctx);
}

test('CLEAN hides the hamburger menu icon, its bars and the mobile UI, children included', () => {
  for (const s of ['.rhitem__hamburger', '[class*="hamburger"]', '.mobile-ui__hamburger-icon', '.mobile-ui', '#plugin-search-input'])
    assert.ok(t.CHROME_SELECTORS.includes(s), s);
  assert.match(t.CLEAN, /\.rhitem__hamburger \*/);
  assert.match(t.CLEAN, /\[class\*="hamburger"\] \*/);
  assert.match(t.CLEAN, /\{visibility:hidden!important;transition:none!important;animation:none!important\}$/);
});

test('guard reports visible chrome and ignores hidden, off-screen, empty or transparent chrome', () => {
  const ok = [
    el(['.rhitem__hamburger'], {visibility: 'hidden'}),
    el(['#logo'], {rect: {left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0}}),
    el(['#search'], {rect: {left: 1300, top: 20, right: 1350, bottom: 60, width: 50, height: 40}}),
    el(['.timecode'], {opacity: '0'}),
    el(['.play-pause'], {display: 'none'}),
    el(['.not-chrome']),
  ];
  assert.strictEqual(run(t.CHROME_VISIBLE_EXPRESSION, ok), '');
  const bad = run(t.CHROME_VISIBLE_EXPRESSION, [...ok, el(['.rhitem__hamburger']), el(['#logo'])]);
  assert.deepStrictEqual(bad.split(','), ['#logo', '.rhitem__hamburger']);
});

test('ensure-clean style is idempotent and re-created if Windy removed it', () => {
  const head = [];
  run(t.ENSURE_CLEAN_EXPRESSION, [], undefined, head);
  run(t.ENSURE_CLEAN_EXPRESSION, [], undefined, head);
  assert.strictEqual(head.length, 1);
  assert.strictEqual(head[0].textContent, t.CLEAN);
  head.length = 0;
  run(t.ENSURE_CLEAN_EXPRESSION, [], undefined, head);
  assert.strictEqual(head.length, 1);
});

test('host wires the guard and registers its safe error', () => {
  const host = fs.readFileSync(path.join(__dirname, '..', 'src', 'browser_host.cjs'), 'utf8');
  assert.match(host, /'Windy page chrome visible in capture'\s*,/);
  assert.match(host, /CHROME_VISIBLE_EXPRESSION/);
  assert.match(host, /await bounded\(assertClean\(\)\);\s*\n\s*const shot = await bounded\(screenshot\(\)\)/);
});

test('catalog validates exact layer/model and uses radar startup for satellite', () => {
  const view={lat:50,lon:10,zoom:5,overlay:'satellite'};
  assert.match(t.url(view),/Weather-radar/);
  assert.strictEqual(t.model(view),'satellite');
  assert.match(t.url({...view,overlay:'temp',model:'gfs'}),/com\/\?50/);
  assert.throws(()=>t.validate({...view,overlay:'temp',model:'radar'}),/invalid Windy model/);
  assert.throws(()=>t.statusExpression("wind');alert(1)//"),/unsupported overlay/);
});
test('selection sets overlay and product; calendar comes from requested product', () => {
  const view={lat:50,lon:10,zoom:5,overlay:'temp',model:'gfs'};
  const calls=[];
  const window={W:{store:{set:(...a)=>calls.push(a)},products:{gfs:{calendar:{timestamps:[1,2],dataTsArray:[1]}}}}};
  vm.runInNewContext(t.selectExpression(view),{window});
  assert.deepStrictEqual(calls,[['overlay','temp'],['product','gfs']]);
  assert.deepStrictEqual(JSON.parse(vm.runInNewContext(t.calendarExpression(view),{window})),{timestamps:[1,2],dataTsArray:[1]});
});
test('host never starts uncontrolled Windy animation', () => {
  const host=fs.readFileSync(path.join(__dirname,'..','src','browser_host.cjs'),'utf8');
  assert.doesNotMatch(host,/play-pause.*click/);
  assert.match(host,/weather_timestamp_ms/);
});

test('radar and satellite use the displayed radsat clock, not just the forecast timestamp', () => {
  for (const overlay of ['radar','satellite','temp',null]) {
    const values = {timestamp:700, radsatTimestamp:600, overlay};
    const store = {get:k=>values[k],set:(k,v)=>{values[k]=v}};
    const ctx = {window:{W:{store}},document:{querySelector:()=>null,querySelectorAll:()=>[]}};
    vm.runInNewContext(t.setTimestampExpression(500,overlay),ctx);
    const observed=overlay==='radar'||overlay==='satellite';
    assert.equal(values.radsatTimestamp,observed?500:600);
    assert.equal(values.timestamp,observed?700:500);
    assert.equal(JSON.parse(vm.runInNewContext(t.statusExpression(overlay??'radar',overlay!==null),ctx)).timestamp,500);
  }
});

test('observed calendar reads the layer-specific service with its history boundary',()=>{
 for (const overlay of ['radar','satellite']) {
  const c={timestamps:[1,2,3],dataTsArray:[1,2],premiumEnd:1};
  const window={W:{products:{},store:{get:k=>k===overlay+'Calendar'?c:null}}};
  assert.deepEqual(JSON.parse(vm.runInNewContext(t.calendarExpression({lat:0,lon:0,zoom:4,overlay}),{window})),c);
 }
});

test('Windy 52 accepts only a loaded attached map canvas and never falls back to stale Leaflet tiles',()=>{
  const canvas={isConnected:true,width:1920,height:1080,getBoundingClientRect:()=>({width:1920,height:1080})};
  const ready={getCanvas:()=>canvas,loaded:()=>true,areTilesLoaded:()=>true,isStyleLoaded:()=>true,isMoving:()=>false};
  function check(gl,legacy=0){
    const document={querySelector:s=>s==='canvas.maplibregl-canvas'&&gl?canvas:null,querySelectorAll:s=>s==='canvas'?[canvas]:s==='.leaflet-tile-loaded'?Array(legacy):[]};
    const window={W:{map:{map:{_maplibreMap:gl}},store:{get:k=>['overlay','product'].includes(k)?'radar':null}}};
    return JSON.parse(vm.runInNewContext(t.statusExpression('radar'),{document,window})).mapReady;
  }
  assert.equal(check(ready),true);
  for(const bad of [{isStyleLoaded:()=>false},{loaded:()=>false},{isMoving:()=>true},{areTilesLoaded:()=>false},{getCanvas:()=>({...canvas,isConnected:false})},{getCanvas:()=>null},{loaded:()=>{throw Error('switching')}}])assert.equal(check({...ready,...bad},3),false);
  assert.equal(check(null,2),true);assert.equal(check(null,0),false);
});

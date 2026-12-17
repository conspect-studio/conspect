'use strict';
// Versioned site selectors. Kept separate from process and artifact ownership.
const TERMS_VERSION = 'windy-2023-09-01';
const CATALOG = (() => { /*WINDY_CATALOG*/ return require('./windy-catalog.json'); })();
function layer(overlay) {
  const entry = CATALOG.layers.find(l => l.id === overlay && l.kind !== 'special');
  if (!entry) throw new Error('unsupported overlay');
  return entry;
}
function model(view) {
  const entry = layer(view.overlay);
  const id = view.model ?? (entry.models.includes('ecmwf') ? 'ecmwf' : entry.models[0]);
  if (!entry.models.includes(id)) throw new Error('invalid Windy model');
  return id;
}
function selectExpression(view) {
  validate(view);
  return `(()=>{const s=window.W?.store;if(!s)return false;s.set('overlay',${JSON.stringify(view.overlay)});s.set('product',${JSON.stringify(model(view))});return true;})()`;
}
function calendarExpression(view) {
  validate(view);
  const source = layer(view.overlay).kind === 'observed'
    ? `window.W?.store?.get?.('${view.overlay}Calendar')`
    : `window.W?.products?.[${JSON.stringify(model(view))}]?.calendar`;
  return `JSON.stringify((()=>{const c=${source};return c?{premiumEnd:c.premiumEnd,timestamps:Array.isArray(c.timestamps)?c.timestamps:null,dataTsArray:Array.isArray(c.dataTsArray)?c.dataTsArray:null}:null;})())`;
}
// Chrome hidden in every capture. Children are listed too (`sel *`): Windy sets an
// explicit `visibility:visible` on some descendants (e.g. the hamburger bars), which
// beats an inherited `hidden` on the parent and leaks the icon back into the frame.
const CHROME_SELECTORS = ['#search', '#logo-wrapper', '#logo', '.rhpane', '#plugin-radar-plus', '#bottom-credits', '#contrib',
  '.rhpane__bottom-messages', '.radsat-logos', '.rhitem', '.avatar-wrapper', '.rhpane__top-icons',
  '#plugin-rhpane-top', '#plugin-rhbottom', '.leaflet-control-container', '.maplibregl-ctrl',
  '.maplibregl-ctrl-attrib', '.hide-on-picker-drag', '.rhbottom__legend', '#plugins-bottom-desktop',
  '#plugin-progress-bar', '#note-message', '.timecode', '.play-pause', '#model', '#models', '#plugin-model',
  '#bottom', '#progress-bar', '#plugin-calendar', '.model-selector', '.forecast-model',
  '#plugin-search-input', '#plugin-startup-weather', '.rhitem__hamburger', '[class*="hamburger"]',
  '.mobile-ui', '.mobile-ui__icon', '.mobile-ui__hamburger-icon', '#mobile-avatar'];
// transition/animation off: Windy's hamburger bars carry `transition: 0.3s ease-in-out 0.5s`, so a
// bare visibility:hidden only lands after the delay and the first step captured the icon (live, mda001).
const CLEAN = `${CHROME_SELECTORS.join(',')},${CHROME_SELECTORS.map(x => x + ' *').join(',')}{visibility:hidden!important;transition:none!important;animation:none!important}`;
const STYLE_ID = 'mv-clean-style';
// Idempotent: (re)creates the style if Windy replaced head/style, and keeps it last.
const ENSURE_CLEAN_EXPRESSION = `(()=>{let s=document.getElementById(${JSON.stringify(STYLE_ID)});
  if(!s||s.textContent!==${JSON.stringify(CLEAN)}){s?.remove();s=document.createElement('style');s.id=${JSON.stringify(STYLE_ID)};
    s.textContent=${JSON.stringify(CLEAN)};}
  if(!s.isConnected||document.head.lastElementChild!==s)(document.head||document.documentElement).appendChild(s);return true;})()`;
// Returns '' when clean, else the offending selectors (comma-joined). One evaluate per step.
const CHROME_VISIBLE_EXPRESSION = `(()=>{const bad=[];const W=innerWidth,H=innerHeight;
  for(const sel of ${JSON.stringify(CHROME_SELECTORS)}){let hit=false;
    for(const e of document.querySelectorAll(sel+','+sel+' *')){
      const r=e.getBoundingClientRect();
      if(r.width<=0||r.height<=0||r.right<=0||r.bottom<=0||r.left>=W||r.top>=H)continue;
      const c=getComputedStyle(e);
      if(c.visibility==='visible'&&Number(c.opacity)>0&&c.display!=='none'){hit=true;break;}}
    if(hit)bad.push(sel);}
  return bad.join(',');})()`;
function validate(view) {
  if (!view || !Number.isFinite(view.lat) || view.lat < -85 || view.lat > 85
      || !Number.isFinite(view.lon) || view.lon < -180 || view.lon > 180
      || !Number.isInteger(view.zoom) || view.zoom < 1 || view.zoom > 18
      || typeof view.overlay !== 'string') throw new Error('invalid Windy view');
  model(view);
  return view;
}
function url(view) {
  validate(view);
  const prefix = layer(view.overlay).kind === 'observed' ? '-Weather-radar-radar?radar,' : '?';
  return `https://www.windy.com/${prefix}${view.lat},${view.lon},${view.zoom}`;
}
// The general forecast clock accepts writes even while radar remains frozen.
// Windy drives both observed layers from its separate radar/satellite timecode.
function clockKey(overlay) {
  return overlay === 'radar' || overlay === 'satellite' ? 'radsatTimestamp' : 'timestamp';
}
function statusExpression(overlay, isWindy = true) {
  layer(overlay);
  return `JSON.stringify((()=>{
    const active=window.W?.store?.get?.('overlay');
    const text=document.body?.innerText||'';
    // Windy 52 draws the map in MapLibre. A canvas by itself can also be
    // the startup weather card, so validate the active map and its tiles.
    const mapReady=(()=>{
      try {
        const gl=window.W?.map?.map?._maplibreMap;
        const canvas=document.querySelector('canvas.maplibregl-canvas');
        if(!gl&&!canvas)return document.querySelectorAll('.leaflet-tile-loaded').length>0;
        if(!gl||!canvas?.isConnected||gl.getCanvas()!==canvas||!canvas.width||!canvas.height)return false;
        const rect=canvas.getBoundingClientRect();
        return rect.width>0 && rect.height>0 && gl.isStyleLoaded()===true && gl.areTilesLoaded()===true
          && gl.loaded()===true && gl.isMoving()===false;
      }catch{return false;}
    })();
    return {mapReady,overlay:active||null,model:window.W?.store?.get?.('product')??null,acRange:window.W?.store?.get?.('acRange')??null,timestamp:window.W?.store?.get?.('${clockKey(isWindy ? overlay : null)}')??null,noData:/No data!/i.test(text),
      loginVisible:!!document.querySelector('.rhpane__top-icons__login'),
      loginFailed:/Login failed/i.test(text),
      user:(()=>{try{return !!localStorage.getItem('settings_user');}catch{return false;}})(),
      subscription:(()=>{try{return localStorage.getItem('settings_subscription');}catch{return null;}})(),
      time:document.querySelector('.timecode .box,.main-timecode .box')?.textContent||null,
      canvases:document.querySelectorAll('canvas').length,
      tilesLoaded:document.querySelectorAll('.leaflet-tile-loaded').length,
      tilesPending:[...document.querySelectorAll('img.leaflet-tile')].filter(i=>!i.complete||i.naturalWidth===0).length};
  })())`;
}
// Premium session decision from one status sample (pure; tested in tests/windy_login.cjs).
// 'ready': logged in with a Premium subscription. 'rejected': the site refused the
// email/password. 'not_premium': logged in but the account has no Premium (callers
// require several consecutive samples). 'login': (re-)submit the login form; a session
// that expired or was dropped shows the login icon again and is retried up to
// maxLogins times. 'wait': keep sampling.
function premiumStep(state, logins, maxLogins = 2) {
  if (!state || typeof state !== 'object') return 'wait';
  if (state.loginFailed) return 'rejected';
  const premium = /premium/.test(state.subscription || '');
  if (state.loginVisible === false && premium) return 'ready';
  if (state.loginVisible === false && state.user === true && !premium) return 'not_premium';
  if (state.loginVisible === true) return logins < maxLogins ? 'login' : 'wait';
  return 'wait';
}
// Radar step timeline (spike-proven): the store's radarCalendar lists step timestamps.
const CALENDAR_EXPRESSION = `JSON.stringify((()=>{const c=window.W?.store?.get?.('radarCalendar');
  return Array.isArray(c?.timestamps)?c.timestamps.slice(-200):null;})())`;
// One-shot probe (never per poll: extra contexts can evict the map's own context).
const WEBGL_EXPRESSION = `(()=>{try{const c=document.createElement('canvas');const g=c.getContext('webgl2')||c.getContext('webgl');
  if(!g)return false;g.getExtension('WEBGL_lose_context')?.loseContext();return true;}catch{return false;}})()`;
function setTimestampExpression(t, overlay = null) {
  if (!Number.isSafeInteger(t) || t <= 0) throw new Error('invalid step');
  return `window.W.store.set('${clockKey(overlay)}',${t})`;
}
module.exports = {layer, model, selectExpression, calendarExpression, TERMS_VERSION, CLEAN, CHROME_SELECTORS, ENSURE_CLEAN_EXPRESSION, CHROME_VISIBLE_EXPRESSION, premiumStep, validate, url, statusExpression, CALENDAR_EXPRESSION, WEBGL_EXPRESSION, setTimestampExpression};

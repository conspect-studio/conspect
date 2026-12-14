import catalog from '../../../crates/multiview-webengine/src/windy-catalog.json';
import type { Draft } from './WindyFillDialog';
export const layerOf = (id: string) => catalog.layers.find((l) => l.id === id);
export const productOf = (id: string) => catalog.models.find((m) => m.id === id);
function contains(poly: number[][], lat: number, lon: number): boolean {
  let b = poly.at(-1),
    inside = false;
  for (const a of poly) {
    if (!b) return false;
    const [x, y] = a,
      [u, v] = b;
    if (x === undefined || y === undefined || u === undefined || v === undefined) return false;
    if (
      Math.abs((lon - v) * (x - u) - (lat - u) * (y - v)) < 1e-9 &&
      lat >= Math.min(x, u) &&
      lat <= Math.max(x, u) &&
      lon >= Math.min(y, v) &&
      lon <= Math.max(y, v)
    )
      return true;
    if (x > lat !== u > lat && lon < ((v - y) * (lat - x)) / (u - x) + y) inside = !inside;
    b = a;
  }
  return inside;
}
export function modelsFor(id: string, lat: number, lon: number) {
  const ids = layerOf(id)?.models ?? [];
  return catalog.models.filter(
    (m) => ids.includes(m.id) && (!m.bounds.length || m.bounds.some((p) => contains(p, lat, lon))),
  );
}
export function defaultsFor(id: string, d: Draft): Draft {
  const kind = layerOf(id)?.kind;
  const observed = kind === 'observed';
  const models = modelsFor(id, d.lat, d.lon);
  const model = observed
    ? ''
    : ((models.find((m) => m.id === d.model) ?? models.find((m) => m.id === 'ecmwf') ?? models[0])?.id ?? '');
  return {
    ...d,
    overlay: id,
    model,
    history: observed ? 60 : 0,
    forecast: kind === 'accumulation' || kind === 'forecast' ? 720 : 0,
    capture: kind === 'forecast' || observed ? 'steps' : 'realtime',
  };
}
export function weatherValid(d: Draft) {
  const layer = layerOf(d.overlay);
  if (
    !layer ||
    layer.kind === 'special' ||
    !Number.isInteger(d.history) ||
    !Number.isInteger(d.forecast) ||
    d.history < 0 ||
    d.forecast < 0
  )
    return false;
  if (layer.kind === 'observed')
    return d.capture === 'realtime'
      ? d.history === 0 && d.forecast === 0
      : d.history + d.forecast >= 10 &&
          d.history <= 1440 &&
          d.forecast <= 60 &&
          d.history % 5 === 0 &&
          d.forecast % 5 === 0;
  const m = modelsFor(d.overlay, d.lat, d.lon).find((m) => m.id === d.model);
  if (!m || d.history !== 0 || d.forecast % 60 !== 0) return false;
  if (layer.kind === 'accumulation')
    return d.capture === 'realtime' && d.forecast >= 60 && d.forecast <= Math.min(120, m.hours) * 60;
  if (d.capture === 'realtime') return d.forecast === 0;
  return layer.kind === 'forecast' && d.forecast >= 60 && d.forecast <= Math.min(168, m.hours) * 60;
}

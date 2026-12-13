import { useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import type { Map as MapLibreMap } from 'maplibre-gl';

function asGeoSource(value: unknown): { type: 'FeatureCollection'; features: { type: 'Feature'; geometry: { type: 'Point'; coordinates: [number, number] }; properties: Record<string, unknown> }[] } {
  if (!value || typeof value !== 'object' || !('type' in value) || value.type !== 'FeatureCollection' || !('features' in value) || !Array.isArray(value.features)) throw new Error('Invalid offline geography');
  const features: { type: 'Feature'; geometry: { type: 'Point'; coordinates: [number, number] }; properties: Record<string, unknown> }[] = [];
  const candidates: unknown[] = value.features;
  for (const candidate of candidates) {
    if (!candidate || typeof candidate !== 'object' || !('type' in candidate) || candidate.type !== 'Feature' || !('geometry' in candidate) || !candidate.geometry || typeof candidate.geometry !== 'object' || !('type' in candidate.geometry) || typeof candidate.geometry.type !== 'string' || !('properties' in candidate)) throw new Error('Invalid offline feature');
    // Geometry parsing (Polygon and MultiPolygon included) belongs to MapLibre.
    // eslint-disable-next-line @typescript-eslint/no-unsafe-type-assertion -- Static public-domain Natural Earth geometry is validated by MapLibre.
    features.push(candidate as never);
  }
  return { type: 'FeatureCollection', features };
}

interface Props {
  readonly lat: number;
  readonly lon: number;
  readonly zoom: number;
  readonly onChange: (lat: number, lon: number, zoom: number) => void;
}

/** Offline Natural Earth geography is a framing aid, never captured Windy footage. */
export function WindyStudioMap({ lat, lon, zoom, onChange }: Props): JSX.Element {
  const element = useRef<HTMLDivElement>(null);
  const mapRef = useRef<MapLibreMap | null>(null);
  const onChangeRef = useRef(onChange);
  const [error, setError] = useState(false);
  useEffect(() => { onChangeRef.current = onChange; }, [onChange]);
  useEffect(() => {
    let disposed = false;
    let map: MapLibreMap | null = null;
    const container = element.current;
    if (!container) return;
    void (async () => {
      try {
        const [lib, worker, countriesResponse, subsResponse] = await Promise.all([
          import('maplibre-gl'),
          import('maplibre-gl/dist/maplibre-gl-worker.mjs?url'),
          fetch(`${import.meta.env.BASE_URL}maps/countries.geojson`),
          fetch(`${import.meta.env.BASE_URL}maps/subdivisions.geojson`),
        ]);
        if (!countriesResponse.ok || !subsResponse.ok) throw new Error('Offline geography unavailable');
        const countries: unknown = await countriesResponse.json();
        const subs: unknown = await subsResponse.json();
        const countryData = asGeoSource(countries);
        const subdivisionData = asGeoSource(subs);
        lib.setWorkerUrl(worker.default);
        map = new lib.Map({
          container,
          style: { version: 8, sources: {}, layers: [{ id: 'background', type: 'background', paint: { 'background-color': '#283744' } }] },
          center: [lon, lat], zoom, attributionControl: false, dragRotate: false,
          renderWorldCopies: false, cooperativeGestures: false,
        });
        mapRef.current = map;
        map.touchZoomRotate.disableRotation();
        const mountedMap = map;
        map.on('load', () => {
          if (disposed) return;
          mountedMap.addSource('countries', { type: 'geojson', data: countryData });
          mountedMap.addSource('subdivisions', { type: 'geojson', data: subdivisionData });
          mountedMap.addLayer({ id: 'land', type: 'fill', source: 'countries', paint: { 'fill-color': '#455663' } });
          mountedMap.addLayer({ id: 'borders', type: 'line', source: 'countries', paint: { 'line-color': '#83909a', 'line-width': 1 } });
          mountedMap.addLayer({ id: 'regions', type: 'line', source: 'subdivisions', minzoom: 4, paint: { 'line-color': '#71808b', 'line-width': 0.6 } });
          mountedMap.addControl(new lib.AttributionControl({ compact: true, customAttribution: 'Natural Earth (public domain) · MapLibre' }));
        });
        map.on('moveend', () => {
          if (!map || disposed) return;
          const center = map.getCenter();
          onChangeRef.current(Number(center.lat.toFixed(4)), Number(center.lng.toFixed(4)), Number(map.getZoom().toFixed(2)));
        });
      } catch { setError(true); }
    })();
    return () => { disposed = true; map?.remove(); mapRef.current = null; };
    // Initial camera only: subsequent controlled changes are handled below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
  useEffect(() => {
    const map = mapRef.current;
    if (map && Number.isFinite(lat) && Number.isFinite(lon) && Number.isFinite(zoom)) {
      if (Math.abs(map.getCenter().lat - lat) > 0.001 || Math.abs(map.getCenter().lng - lon) > 0.001 || Math.abs(map.getZoom() - zoom) > 0.01) {
        map.jumpTo({ center: [lon, lat], zoom });
      }
    }
  }, [lat, lon, zoom]);
  return <div className="relative aspect-video w-full overflow-hidden bg-[#283744]" aria-label="Geographic framing map">
    <div ref={element} className="absolute inset-0" />
    <div className="pointer-events-none absolute inset-[5%] border border-dashed border-white/80" aria-hidden="true" />
    <div className="pointer-events-none absolute left-1/2 top-1/2 -translate-x-1/2 -translate-y-1/2 text-3xl text-white drop-shadow" aria-hidden="true">+</div>
    {error && <div role="alert" className="absolute bottom-2 left-2 rounded bg-[#121b28] p-2 text-sm"><Trans>Offline map unavailable. Enter coordinates to frame the capture.</Trans></div>}
    <div className="absolute right-2 top-2 flex flex-col gap-1">
      <button type="button" aria-label="Zoom in" className="rounded border border-[#344255] bg-[#192230] px-3 py-1 text-xl" onClick={() => mapRef.current?.zoomIn()}>+</button>
      <button type="button" aria-label="Zoom out" className="rounded border border-[#344255] bg-[#192230] px-3 py-1 text-xl" onClick={() => mapRef.current?.zoomOut()}>−</button>
    </div>
  </div>;
}

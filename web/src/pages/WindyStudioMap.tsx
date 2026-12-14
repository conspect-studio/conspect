import { useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import type { Map as MapLibreMap } from 'maplibre-gl';

// Label a small set of reference points without a remote tile, font or geocoder request.
const landmarks: [string, number, number][] = [
  ['Sydney', 151.21, -33.87],
  ['Melbourne', 144.96, -37.81],
  ['Canberra', 149.13, -35.28],
  ['Newcastle', 151.78, -32.93],
  ['Brisbane', 153.03, -27.47],
  ['Adelaide', 138.6, -34.93],
  ['Dubbo', 148.6, -32.25],
  ['Hobart', 147.33, -42.88],
  ['Perth', 115.86, -31.95],
  ['Darwin', 130.84, -12.46],
  ['Wagga Wagga', 147.37, -35.11],
  ['Broken Hill', 141.46, -31.95],
  ['Cairns', 145.77, -16.92],
  ['London', -0.13, 51.51],
  ['New York', -74.01, 40.71],
  ['Tokyo', 139.69, 35.68],
];

interface Props {
  readonly width: number;
  readonly lat: number;
  readonly lon: number;
  readonly zoom: number;
  readonly onChange: (lat: number, lon: number, zoom: number) => void;
}

/** Offline Natural Earth geography is a framing aid, never captured Windy footage. */
export function WindyStudioMap({ width, lat, lon, zoom, onChange }: Props): JSX.Element {
  const element = useRef<HTMLDivElement>(null);
  const mapRef = useRef<MapLibreMap | null>(null);
  const onChangeRef = useRef(onChange);
  const [error, setError] = useState(false);
  useEffect(() => {
    onChangeRef.current = onChange;
  }, [onChange]);
  useEffect(() => {
    const lifetime = new AbortController();
    let map: MapLibreMap | null = null;
    let resize: ResizeObserver | undefined;
    const container = element.current;
    if (!container) return;
    void (async () => {
      try {
        const [lib, worker] = await Promise.all([
          import('maplibre-gl'),
          import('maplibre-gl/dist/maplibre-gl-worker.mjs?url'),
          import('maplibre-gl/dist/maplibre-gl.css'),
        ]);
        if (lifetime.signal.aborted) return;
        // Windy uses a 256px world at z0; MapLibre uses 512px. Keep the
        // same geographic extent at every display width, not the same scale.
        const offset = (): number => Math.log2(Math.max(1, container.clientWidth) / width) - 1;
        lib.setWorkerUrl(worker.default);
        map = new lib.Map({
          container,
          style: {
            version: 8,
            sources: {},
            layers: [{ id: 'background', type: 'background', paint: { 'background-color': '#283744' } }],
          },
          center: [lon, lat],
          zoom: zoom + offset(),
          minZoom: -2,
          pitchWithRotate: false,
          touchPitch: false,
          attributionControl: false,
          dragRotate: false,
          renderWorldCopies: true,
          cooperativeGestures: false,
        });
        mapRef.current = map;
        map.touchZoomRotate.disableRotation();
        const mountedMap = map;
        let captureZoom = zoom;
        resize = new ResizeObserver(() => {
          if (!lifetime.signal.aborted && container.clientWidth) {
            mountedMap.resize();
            mountedMap.jumpTo({ zoom: captureZoom + offset() });
          }
        });
        resize.observe(container);
        map.on('load', () => {
          if (lifetime.signal.aborted) return;
          mountedMap.addSource('countries', {
            type: 'geojson',
            data: new URL(`${import.meta.env.BASE_URL}maps/countries.geojson`, location.href).href,
          });
          mountedMap.addSource('subdivisions', {
            type: 'geojson',
            data: new URL(`${import.meta.env.BASE_URL}maps/subdivisions.geojson`, location.href).href,
          });
          mountedMap.addLayer({
            id: 'land',
            type: 'fill',
            source: 'countries',
            paint: { 'fill-color': '#455663' },
          });
          mountedMap.addLayer({
            id: 'borders',
            type: 'line',
            source: 'countries',
            paint: { 'line-color': '#83909a', 'line-width': 1 },
          });
          mountedMap.addLayer({
            id: 'regions',
            type: 'line',
            source: 'subdivisions',
            minzoom: 1,
            paint: { 'line-color': '#71808b', 'line-width': 0.6 },
          });
          const markers = landmarks.map(([name, x, y]) => {
            const pin = document.createElement('span');
            pin.className = 'windy-landmark';
            pin.textContent = name;
            new lib.Marker({ element: pin, anchor: 'left', offset: [9, 0] }).setLngLat([x, y]).addTo(mountedMap);
            return { pin, x, y };
          });
          const arrange = (): void => {
            const placed: { left: number; top: number; right: number }[] = [];
            for (const { pin, x, y } of markers) {
              const pt = mountedMap.project([x, y]);
              const left = pt.x + 9,
                top = pt.y - 8,
                right = left + pin.offsetWidth;
              const visible =
                left >= 0 &&
                top >= 0 &&
                right < container.clientWidth - 8 &&
                top < container.clientHeight - 44 &&
                !placed.some((p) => Math.abs(top - p.top) < 18 && left < p.right + 6 && right + 6 > p.left);
              pin.style.visibility = visible ? 'visible' : 'hidden';
              if (visible) placed.push({ left, top, right });
            }
          };
          mountedMap.on('moveend', arrange);
          mountedMap.on('resize', arrange);
          arrange();
          mountedMap.addControl(
            new lib.AttributionControl({
              compact: true,
              customAttribution: 'Natural Earth (public domain) · MapLibre',
            }),
          );
        });
        map.on('moveend', () => {
          if (!map || lifetime.signal.aborted || !container.clientWidth) return;
          const center = map.getCenter().wrap();
          captureZoom = Math.min(18, Math.max(1, Math.round(map.getZoom() - offset())));
          onChangeRef.current(Number(center.lat.toFixed(4)), Number(center.lng.toFixed(4)), captureZoom);
        });
      } catch {
        setError(true);
      }
    })();
    return () => {
      lifetime.abort();
      resize?.disconnect();
      map?.remove();
      mapRef.current = null;
    };
    // Initial camera only: subsequent controlled changes are handled below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [width]);
  useEffect(() => {
    const map = mapRef.current;
    if (
      map &&
      element.current?.clientWidth &&
      Number.isFinite(lat) &&
      Math.abs(lat) <= 85 &&
      Number.isFinite(lon) &&
      Math.abs(lon) <= 180 &&
      Number.isInteger(zoom) &&
      zoom >= 1 &&
      zoom <= 18
    ) {
      const screenZoom = zoom + Math.log2(element.current.clientWidth / width) - 1;
      if (
        Math.abs(map.getCenter().lat - lat) > 0.001 ||
        Math.abs(map.getCenter().lng - lon) > 0.001 ||
        Math.abs(map.getZoom() - screenZoom) > 0.01
      ) {
        map.jumpTo({ center: [lon, lat], zoom: screenZoom });
      }
    }
  }, [lat, lon, zoom, width]);
  return (
    <div className="relative aspect-video w-full overflow-hidden bg-[#283744]" aria-label="Geographic framing map">
      <div ref={element} style={{ position: 'absolute', inset: 0 }} />
      <div
        className="pointer-events-none absolute inset-[5%] border border-dashed border-white/80"
        aria-hidden="true"
      />
      <div
        className="pointer-events-none absolute left-1/2 top-1/2 -translate-x-1/2 -translate-y-1/2 text-3xl text-white drop-shadow"
        aria-hidden="true"
      >
        +
      </div>
      {error && (
        <div role="alert" className="absolute bottom-2 left-2 rounded bg-[#121b28] p-2 text-sm">
          <Trans>Offline map unavailable. Enter coordinates to frame the capture.</Trans>
        </div>
      )}
      <div className="absolute right-2 top-2 flex flex-col gap-1">
        <button
          type="button"
          aria-label="Zoom in"
          className="rounded border border-[#344255] bg-[#192230] px-3 py-1 text-xl"
          onClick={() => mapRef.current?.zoomIn()}
        >
          +
        </button>
        <button
          type="button"
          aria-label="Zoom out"
          className="rounded border border-[#344255] bg-[#192230] px-3 py-1 text-xl"
          onClick={() => mapRef.current?.zoomOut()}
        >
          −
        </button>
      </div>
    </div>
  );
}

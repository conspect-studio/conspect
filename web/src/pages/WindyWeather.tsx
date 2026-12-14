import { useState, type JSX } from 'react';
import { useLingui, Trans } from '@lingui/react/macro';
import {
  Cloud,
  CloudRain,
  CloudSnow,
  CloudLightning,
  Satellite,
  Wind,
  Radar,
  Sun,
  Thermometer,
  Droplets,
  MapPin,
  ExternalLink,
  Waves,
  Flame,
  Compass,
  Gauge,
  CloudFog,
  Search,
  Layers,
  ArrowUpRight,
} from 'lucide-react';
import { Dialog, DialogContent, DialogTitle, DialogDescription } from '../components/ui/dialog';
import catalog from '../../../crates/multiview-webengine/src/windy-catalog.json';
import type { Draft } from './WindyFillDialog';
import { layerOf, modelsFor, defaultsFor, weatherValid } from './windyCatalog';
const symbols: Record<string, typeof Wind> = {
  radar: Radar,
  satellite: Satellite,
  wind: Wind,
  gust: Wind,
  gustAccu: Gauge,
  pressure: Gauge,
  temp: Thermometer,
  dewpoint: Droplets,
  rh: Droplets,
  wetbulbtemp: Thermometer,
  solarpower: Sun,
  uvindex: Sun,
  heatmaps: MapPin,
  rain: CloudRain,
  rainAccu: CloudRain,
  snowAccu: CloudSnow,
  snowcover: CloudSnow,
  ptype: Droplets,
  thunder: CloudLightning,
  fog: CloudFog,
  fwi: Flame,
  hurricanes: Compass,
};
const groups = [...new Set(catalog.layers.map((l) => l.group))];
const toolPaths: Record<string, string> = {
  hurricanes: '-Hurricane-tracker/hurricanes',
  heatmaps: '-City-heatmaps-heatmaps?heatmaps',
  topoMap: '?topoMap',
  avalancheDanger: '?avalancheDanger',
  capAlerts: '?capAlerts',
};
export function WeatherPicker({ draft, onChange }: { draft: Draft; onChange: (d: Draft) => void }): JSX.Element {
  const { t } = useLingui();
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const id = draft.overlay;
  const layer = layerOf(id);
  const Icon = symbols[id] ?? Layers;
  const matches = catalog.layers.filter((l) =>
    (l.name + ' ' + l.group + ' ' + l.id).toLowerCase().includes(query.trim().toLowerCase()),
  );
  return (
    <>
      <button
        type="button"
        className="wx-browse"
        onClick={() => {
          setQuery('');
          setOpen(true);
        }}
      >
        <Icon aria-hidden size={23} />
        <strong>{layer?.name}</strong>
        <span>
          <Trans>Browse layers</Trans> ▾
        </span>
      </button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="wx-picker windy-confirm">
          <DialogTitle>
            <Trans>Choose a weather layer</Trans>
          </DialogTitle>
          <DialogDescription>
            <Trans>Models depend on your map centre. External tools open in Windy, outside the recorder.</Trans>
          </DialogDescription>
          <label className="wx-search">
            <Search size={18} />
            <input
              aria-label={t`Search layers`}
              placeholder={t`Search layers…`}
              value={query}
              onChange={(e) => {
                setQuery(e.target.value);
              }}
            />
          </label>
          <div className="wx-results">
            {!matches.length && (
              <p>
                <Trans>No matching weather layers.</Trans>
              </p>
            )}
            {groups.map((g, i) => {
              const items = matches.filter((l) => l.group === g);
              if (!items.length) return null;
              return (
                <section key={g}>
                  <h3>{g}</h3>
                  <div className="wx-cards">
                    {items.map((l) => {
                      const Symbol =
                        symbols[l.id] ?? (i === 4 ? Cloud : i === 5 ? Waves : i === 6 ? CloudFog : Compass);
                      const count = modelsFor(l.id, draft.lat, draft.lon).length;
                      const contents = (
                        <>
                          <Symbol aria-hidden size={26} />
                          <b>{l.name}</b>
                          <small>
                            {l.kind === 'special' ? (
                              <>
                                <Trans>Windy tool</Trans> <ExternalLink size={14} />
                              </>
                            ) : l.kind === 'observed' ? (
                              t`History + nowcast`
                            ) : l.kind === 'accumulation' ? (
                              t`Accumulation`
                            ) : count === 1 ? (
                              t`1 model`
                            ) : (
                              t`${count} models`
                            )}
                          </small>
                        </>
                      );
                      return l.kind === 'special' ? (
                        <a
                          key={l.id}
                          href={`https://www.windy.com/${toolPaths[l.id] ?? ''}`}
                          target="_blank"
                          rel="noreferrer"
                        >
                          {contents}
                        </a>
                      ) : (
                        <button
                          key={l.id}
                          aria-label={l.name}
                          type="button"
                          aria-pressed={l.id === id}
                          disabled={!count}
                          onClick={() => {
                            if (id !== l.id) onChange(defaultsFor(l.id, draft));
                            setOpen(false);
                          }}
                        >
                          {contents}
                        </button>
                      );
                    })}
                  </div>
                </section>
              );
            })}
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}
export function WeatherTime({ draft: d, onChange }: { draft: Draft; onChange: (d: Draft) => void }): JSX.Element {
  const { t } = useLingui();
  const kind = layerOf(d.overlay)?.kind;
  const observed = kind === 'observed',
    total = kind === 'accumulation';
  const models = modelsFor(d.overlay, d.lat, d.lon);
  const model = models.find((m) => m.id === d.model);
  const limit = observed ? 60 : Math.min(total ? 120 : 168, model?.hours ?? 0) * 60;
  const change = (history: number, forecast: number) => {
    onChange({ ...d, history, forecast, capture: total || history + forecast === 0 ? 'realtime' : 'steps' });
  };
  function options(a: number[], past: boolean) {
    return (
      <div className="wx-options">
        {a.map((n) => {
          const label = n === 0 ? (observed ? t`Off` : t`Now`) : n < 60 ? t`${n} min` : t`${n / 60} h`;
          return (
            <button
              type="button"
              key={n}
              aria-label={!observed && !n ? label : past ? t`History ${label}` : t`Forecast ${label}`}
              aria-pressed={(past ? d.history : d.forecast) === n}
              onClick={() => {
                change(past ? n : d.history, past ? d.forecast : n);
              }}
            >
              {label}
            </button>
          );
        })}
      </div>
    );
  }
  return (
    <div className="wx-time">
      {!observed && (
        <>
          <label>
            <Trans>Forecast model</Trans>
            <select
              aria-label={t`Forecast model`}
              value={d.model}
              onChange={(e) => {
                onChange({ ...d, model: e.target.value });
              }}
            >
              {!model && <option value={d.model}>{t`Outside coverage — select a model`}</option>}
              {models.map((m) => (
                <option key={m.id} value={m.id}>
                  {m.name}
                  {m.bounds.length ? t` · Regional` : ''}
                </option>
              ))}
            </select>
          </label>
          {!model && (
            <p role="alert" className="vt-warning">
              <Trans>The selected model does not cover this location.</Trans>
            </p>
          )}
        </>
      )}
      <strong>
        <Trans>Weather time</Trans>
      </strong>
      {observed && (
        <>
          <span>
            <Trans>History</Trans>
          </span>
          {options([0,  60, 120, 360, 720, 1440], true)}
          <span>{d.overlay === 'radar' ? t`Radar prediction` : t`Satellite prediction`}</span>
          {options([0, 15, 30, 60], false)}
          <small>
            <Trans>Windy nowcast ends at one hour. For longer forecasts choose a model layer.</Trans>
          </small>
        </>
      )}
      {!observed && kind !== 'snapshot' && (
        <>
          <span>{total ? t`Accumulation period` : t`Forecast horizon`}</span>
          {options(
            [...(total ? [] : [0]), 60, 180, 360, 720, 1440, 2880].filter((n) => n <= limit),
            false,
          )}
          <label className="wx-extra">
            {t`Forecast hours`}
            <input
              type="number"
              min={total ? 1 : 0}
              max={limit / 60}
              value={d.forecast / 60}
              onChange={(e) => {
                change(0, Number(e.target.value) * 60);
              }}
            />
          </label>
          <small>
            {total
              ? t`One accumulated total, not an evolving forecast.`
              : d.forecast === 0
                ? t`Current model frame`
                : t`Starts at the nearest model time. One hour needs hourly data; actual times appear in the preview.`}
          </small>
        </>
      )}
      {!weatherValid(d) && model && (
        <p
          className="vt-warning"
          role="alert"
        >{t`Choose a supported weather interval up to ${limit / 60} hours.`}</p>
      )}
    </div>
  );
}
export function LocationSearch({ choose }: { choose: (lat: number, lon: number) => void }): JSX.Element {
  const { t } = useLingui();
  const [places, setPlaces] = useState<[string, number[]][]>([]);
  const [q, setQ] = useState('');
  const [error, setError] = useState(false);
  return (
    <div>
      <label className="wx-search">
        <MapPin size={17} />
        <input
          type="search"
          aria-label={t`Search locations`}
          placeholder={t`Search towns and cities…`}
          value={q}
          onFocus={() => {
            if (!places.length)
              void import('./windy-places.json')
                .then((m) => {
                  setPlaces(Object.entries(m.default));
                })
                .catch(() => {
                  setError(true);
                });
          }}
          onChange={(e) => {
            setQ(e.target.value);
          }}
        />
      </label>
      {error ? (
        <small>
          <Trans>Location index unavailable. Use coordinates.</Trans>
        </small>
      ) : q.trim().length >= 2 ? (
        <div className="wx-places">
          {places
            .filter(([name]) => name.toLowerCase().includes(q.trim().toLowerCase()))
            .slice(0, 6)
            .map(([name, [lat, lon]]) => (
              <button
                type="button"
                key={name}
                onClick={() => {
                  if (lat !== undefined && lon !== undefined) {
                    choose(lat, lon);
                    setQ('');
                  }
                }}
              >
                {name}
                <ArrowUpRight size={15} />
              </button>
            ))}
        </div>
      ) : null}
    </div>
  );
}

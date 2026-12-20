// The browser cast running from this tab, as one session card: a big live
// still of what the TV shows, a LIVE badge with latency, the transport rung
// (with Auto/lock), audio and subtitle pickers (names, flags, level meters),
// TV volume/mute, Stop / Recast, and the Stats-for-nerds drawer.
//
// Keyboard (Cast page only, never while typing): A = next audio, S = next
// subtitle (cycles through Off), M = mute, I = stats. All use CAF
// `editTracksInfo` through the controller.
//
// `switchOutput`/`selectAudio`/`selectText` never throw — they report a
// failure on the snapshot (`errorText`/`trackError`) instead, so these
// handlers below are fire-and-forget.
import { useEffect, useId, useState } from 'react';
import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Activity, RefreshCw, Square, Volume2, VolumeX } from 'lucide-react';

import type { CastOutput } from '../api/castStreams';
import { castRefusalSentence } from '../api/castStreams';
import { feedFromKey, feedOf, takeOutputFeed } from '../api/outputRouting';
import type { OutputVideoFeed } from '../api/outputRouting';
import { Badge } from '../components/ui/badge';
import { Button } from '../components/ui/button';
import { Label } from '../components/ui/label';
import { useJpegStill } from '../preview/useJpegPreview';
import { CastFeedPicker } from './CastFeedPicker';
import type { FeedOption } from './CastFeedPicker';
import { useCastController, useCastSnapshot } from './CastProvider';
import { castOutputLabel, castQualityLine, castStatusLabel } from './castLabels';
import { previewPathFor, formatMs } from './castFormat';
import { liveView } from './castLive';
import { StatsForNerds } from './StatsForNerds';
import { AudioPicker, SubtitlePicker } from './TrackPickers';
import { TransportLadder } from './TransportLadder';

function outputFeed(output: CastOutput): OutputVideoFeed | undefined {
  return output.feed === null || output.feed === undefined ? undefined : feedOf(output.feed);
}

function isTyping(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(target.tagName);
}

/** The live still of what the TV shows (or a named placeholder when the engine serves none for this feed). */
function Thumbnail({ path, name }: { readonly path: string | null; readonly name: string }): JSX.Element {
  const { t } = useLingui();
  const still = useJpegStill(path ?? '', 1000, path !== null);
  return (
    <div className="relative aspect-video w-full overflow-hidden rounded-md border bg-black text-white" data-testid="cast-thumb">
      {path !== null && still.url !== undefined ? (
        <img src={still.url} alt={t`What the TV shows: ${name}`} className="h-full w-full object-contain" />
      ) : (
        <div className="grid h-full place-items-center p-4 text-center text-sm">
          <span>
            <span className="block text-base font-semibold" lang="" dir="auto">{name}</span>
            <span className="text-xs opacity-80">
              {path === null ? t`No still is available for this feed.` : still.state === 'unavailable' ? t`The engine serves no still for this feed.` : t`Waiting for a frame…`}
            </span>
          </span>
        </div>
      )}
      {still.state === 'stale' ? (
        <span className="absolute bottom-2 start-2 rounded bg-black/70 px-2 py-0.5 text-xs">{t`Still is out of date`}</span>
      ) : null}
    </div>
  );
}

export function ActiveCastCard({
  options,
  outputs = [],
  shortcuts = false,
}: {
  readonly options: readonly FeedOption[];
  /** Every cast output this principal may use (`GET /cast/config` `outputs`); the Video picker needs more than one. */
  readonly outputs?: readonly CastOutput[];
  /** Bind the A / S / M / I keys (the Cast page; not the desk popover). */
  readonly shortcuts?: boolean;
}): JSX.Element | null {
  const { t } = useLingui();
  const videoId = useId();
  const controller = useCastController();
  const cast = useCastSnapshot();
  const [showing, setShowing] = useState<{ key: string; label: string } | null>(null);
  const [takeState, setTakeState] = useState<{ pending: boolean; error: string | null }>({ pending: false, error: null });
  const [statsOpen, setStatsOpen] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const active = cast.status !== 'idle' && !(cast.status === 'error' && cast.streamId === null);

  useEffect(() => {
    if (!active) return undefined;
    const timer = setInterval(() => { setNow(Date.now()); }, 1000);
    return (): void => { clearInterval(timer); };
  }, [active]);

  const cycleAudio = (): void => {
    const tracks = cast.audioTracks;
    if (tracks.length < 2) return;
    const i = tracks.findIndex((x) => x.id === cast.activeAudioId);
    const next = tracks[(i + 1) % tracks.length];
    if (next !== undefined) void controller.selectAudio(next.id);
  };
  const cycleText = (): void => {
    const ids: (number | null)[] = [null, ...cast.textTracks.map((x) => x.id)];
    if (ids.length < 2) return;
    const i = ids.indexOf(cast.activeTextId);
    void controller.selectText(ids[(i + 1) % ids.length] ?? null);
  };
  useEffect(() => {
    if (!active || !shortcuts) return undefined;
    const onKey = (event: KeyboardEvent): void => {
      if (event.repeat || event.isComposing || event.ctrlKey || event.metaKey || event.altKey || isTyping(event.target)) return;
      const key = event.key.toLowerCase();
      if (key === 'a') cycleAudio();
      else if (key === 's') cycleText();
      else if (key === 'm') void controller.setMuted(cast.muted !== true);
      else if (key === 'i') setStatsOpen((v) => !v);
      else return;
      event.preventDefault();
    };
    window.addEventListener('keydown', onKey);
    return (): void => { window.removeEventListener('keydown', onKey); };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- cycle* close over `cast`, which is listed
  }, [active, shortcuts, cast, controller]);

  if (!active) return null;
  const quality = castQualityLine(cast);
  const volumePercent = Math.round((cast.volume ?? 0) * 100);
  const output = cast.output;
  const host = window.location.host;
  const shows = showing?.label ?? cast.targetName ?? t`Unknown feed`;
  const busy = cast.status === 'stopping' || cast.status === 'preparing' || cast.status === 'connecting' || cast.status === 'loading';
  const live = liveView(cast, now);
  const playing = cast.status === 'playing';
  const targetKey = showing?.key ?? cast.targetKey?.replace(/^feed:/, '') ?? 'bus:program';
  const thumbPath = previewPathFor(feedFromKey(targetKey), cast.targetKey);

  const change = (key: string, feed: OutputVideoFeed | undefined, label: string): void => {
    if (output === null || feed === undefined) return;
    setTakeState({ pending: true, error: null });
    // takeOutputFeed sends a fresh Idempotency-Key per call.
    takeOutputFeed(output, feed)
      .then(() => {
        setShowing({ key, label });
        setTakeState({ pending: false, error: null });
      })
      .catch((error: unknown) => {
        setTakeState({ pending: false, error: castRefusalSentence(error) });
      });
  };

  const changeVideo = (newOutput: string): void => {
    if (newOutput === output) return;
    const target = outputs.find((o) => o.id === newOutput);
    void controller.switchOutput(newOutput, castOutputLabel(newOutput, target === undefined ? undefined : outputFeed(target)));
  };

  const recast = (): void => {
    const feed = feedFromKey(targetKey);
    if (feed === undefined) return;
    void controller.start({ key: cast.targetKey ?? `feed:${targetKey}`, name: shows, feed });
  };

  return (
    <section aria-labelledby="cast-active" className="grid min-w-0 grid-cols-1 gap-4 rounded-xl border bg-card p-4 shadow-sm md:p-5">
      <header className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <h3 id="cast-active" className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">
          <Trans>Casting from this browser</Trans>
        </h3>
        {playing ? (
          <Badge variant="live" data-testid="live-badge"><span aria-hidden="true">●</span> <Trans>LIVE</Trans></Badge>
        ) : (
          <Badge variant="outline">{castStatusLabel(cast.status)}</Badge>
        )}
        {live.latencyMs !== null ? (
          <span className="font-mono text-xs tabular-nums text-muted-foreground" title={t`How far the TV is behind the engine`}>
            <bdi dir="ltr">{formatMs(live.latencyMs)}</bdi> <Trans>behind</Trans>
          </span>
        ) : null}
      </header>
      <div className="flex min-w-0 flex-wrap items-center gap-3 border-y py-3">
        <Button
          variant="outline"
          size="icon"
          aria-pressed={cast.muted === true}
          aria-label={cast.muted === true ? t`Unmute the TV` : t`Mute the TV`}
          title={cast.muted === true ? t`Unmute the TV` : t`Mute the TV`}
          onClick={(): void => { void controller.setMuted(cast.muted !== true); }}
        >
          {cast.muted === true ? <VolumeX aria-hidden="true" /> : <Volume2 aria-hidden="true" />}
        </Button>
        <label className="flex min-w-0 basis-[calc(100%-4rem)] grow items-center gap-2 text-sm sm:flex-none">
          <span><Trans>TV volume</Trans></span>
          <input
            type="range"
            min={0}
            max={100}
            step={1}
            value={volumePercent}
            aria-valuetext={`${String(volumePercent)}%`}
            className="h-11 min-w-0 w-24 flex-1 sm:w-40 accent-[var(--status-live)]"
            onChange={(e): void => { void controller.setVolume(Number(e.target.value) / 100); }}
          />
          <span aria-hidden="true" className="w-10 font-mono tabular-nums">{volumePercent}%</span>
        </label>
        <span className="hidden flex-1 sm:block" />
        <Button variant="outline" className="min-h-11" onClick={(): void => { setStatsOpen(true); }} aria-keyshortcuts="I">
          <Activity aria-hidden="true" />
          <Trans>Stats for nerds</Trans>
        </Button>
        <Button variant="outline" className="min-h-11" disabled={busy} onClick={recast}>
          <RefreshCw aria-hidden="true" />
          <Trans>Recast</Trans>
        </Button>
        <Button variant="destructive" className="order-first bg-red-800 text-white hover:bg-red-900 min-h-11 w-full sm:order-none sm:w-auto" disabled={cast.status === 'stopping'} onClick={(): void => { void controller.stop(); }}>
          <Square aria-hidden="true" />
          <Trans>Stop casting</Trans>
        </Button>
      </div>
      <div className="grid min-w-0 grid-cols-1 gap-4 lg:grid-cols-[minmax(0,3fr)_minmax(0,2fr)]">
        <div className="grid min-w-0 grid-cols-1 content-start gap-3">
          <Thumbnail path={thumbPath} name={shows} />
          <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-sm">
            <dt className="text-muted-foreground"><Trans>Device</Trans></dt>
            <dd lang="" dir="auto" className="font-medium">{cast.deviceName ?? t`Choosing a device…`}</dd>
            <dt className="text-muted-foreground"><Trans>Shows</Trans></dt>
            <dd lang="" dir="auto">{shows}</dd>
            <dt className="text-muted-foreground"><Trans>State</Trans></dt>
            <dd role="status" aria-live="polite">
              {castStatusLabel(cast.status)}
              {quality !== null ? ` · ${quality}` : null}
            </dd>
          </dl>
          {cast.errorText !== null ? (
            <div role="alert" className="rounded-md border border-destructive/40 bg-destructive/10 p-2 text-sm text-destructive">
              <p>{cast.errorText}</p>
              {cast.errorDetail !== null ? <p className="text-xs"><code>{cast.errorDetail}</code></p> : null}
            </div>
          ) : null}
          {cast.tvUnreachable ? (
            <p role="alert" className="text-sm text-destructive">
              <Trans>
                The TV has not reached this server. Check that the TV can open https://{host} (certificate, DNS,
                firewall).
              </Trans>
            </p>
          ) : null}
          <TransportLadder
            live={live}
            onSelect={(rung): void => {
              if (rung === null) controller.setRung('auto');
              else controller.setRung('lock', rung);
            }}
          />
        </div>
        <div className="grid min-w-0 grid-cols-1 content-start gap-4">
          {cast.audioTracks.length > 1 ? (
            <AudioPicker
              tracks={cast.audioTracks}
              active={cast.activeAudioId}
              disabled={busy}
              {...(live.nerd !== null && live.nerd.levels.length > 0 ? { levels: live.nerd.levels } : {})}
              onPick={(id): void => { void controller.selectAudio(id); }}
            />
          ) : null}
          {cast.textTracks.length >= 1 ? (
            <SubtitlePicker
              tracks={cast.textTracks}
              active={cast.activeTextId}
              disabled={busy}
              style={cast.textStyle}
              onPick={(id): void => { void controller.selectText(id); }}
              onStyle={(style): void => { void controller.setTextStyle(style); }}
            />
          ) : null}
          {cast.trackError !== null ? <p role="alert" className="text-sm text-destructive">{cast.trackError}</p> : null}
          {outputs.length > 1 && output !== null ? (
            <div className="grid gap-1.5">
              <Label htmlFor={videoId}><Trans>Video</Trans></Label>
              <select
                id={videoId}
                className="h-11 rounded-md border bg-background px-3 text-sm"
                value={output}
                disabled={busy}
                onChange={(e): void => { changeVideo(e.target.value); }}
              >
                {outputs.map((o) => (
                  <option key={o.id} value={o.id}>{castOutputLabel(o.id, outputFeed(o))}</option>
                ))}
              </select>
            </div>
          ) : null}
          {output !== null ? (
            <div className="grid min-w-0 grid-cols-1 gap-1">
              <CastFeedPicker
                options={options}
                value={targetKey}
                label={t`Show something else`}
                disabled={takeState.pending || cast.status === 'stopping'}
                onChange={change}
              />
              {takeState.error !== null ? <p role="alert" className="text-sm text-destructive">{takeState.error}</p> : null}
            </div>
          ) : null}
        </div>
      </div>
      {shortcuts ? (
        <p className="text-sm text-muted-foreground" data-testid="cast-shortcuts">
          <Trans>Keys: <kbd>A</kbd> next audio · <kbd>S</kbd> next subtitle (through Off) · <kbd>M</kbd> mute · <kbd>I</kbd> stats</Trans>
        </p>
      ) : null}
      <StatsForNerds open={statsOpen} onOpenChange={setStatsOpen} />
    </section>
  );
}

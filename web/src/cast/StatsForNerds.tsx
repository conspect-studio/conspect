// "Stats for nerds": everything the engine and the receiver know about one
// browser cast, in one drawer. Two sources, either may be missing:
//   * the engine's `GET /cast/streams/{id}` doc (rung, fallbacks, receiver
//     probe; the controller polls it every 2 s, bounded, and keeps the last
//     good answer while a poll fails);
//   * the receiver's `report.nerd` block, which only flows while this drawer
//     asked for it (`setStats(true)`; switched off again on close).
// The stream token is never shown, the stream id is redacted.
import { useEffect, useMemo, useState } from 'react';
import type { JSX, ReactNode } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { Copy } from 'lucide-react';

import { Button } from '../components/ui/button';
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from '../components/ui/dialog';
import { useCastController, useCastSnapshot } from './CastProvider';
import { chromeVersion, droppedPercent, redactId } from './castNerd';
import { rungName, formatAgo, formatBitrate, formatCount, formatMs, formatSeconds, formatSigned } from './castFormat';
import { liveView } from './castLive';
import type { CastSnapshot } from './castController';

function Section({ title, children }: { readonly title: string; readonly children: ReactNode }): JSX.Element {
  return (
    <section className="grid gap-1.5">
      <h3 className="text-xs font-semibold uppercase tracking-wide text-muted-foreground">{title}</h3>
      <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1 text-sm">{children}</dl>
    </section>
  );
}

function Row({ k, v }: { readonly k: string; readonly v: ReactNode }): JSX.Element {
  return (
    <>
      <dt className="text-muted-foreground">{k}</dt>
      <dd className="min-w-0 break-words font-mono text-xs tabular-nums sm:text-sm" dir="auto">{v ?? '—'}</dd>
    </>
  );
}

function yesNo(value: boolean | null | undefined, yes: string, no: string): string {
  return value === null || value === undefined ? '—' : value ? yes : no;
}

/** The data the drawer shows (and copies), tokens redacted. */
// eslint-disable-next-line react-refresh/only-export-components -- pure helper beside its drawer
export function statsSnapshot(cast: CastSnapshot, nowMs: number): Record<string, unknown> {
  const doc = cast.streamDoc;
  const live = liveView(cast, nowMs);
  return {
    stream: redactId(cast.streamId),
    output: cast.output,
    status: cast.status,
    rung: live.rung,
    rung_mode: live.rungMode,
    latency_ms: live.latencyMs,
    latency_p95_ms: live.latencyP95Ms,
    rtt_ms: live.rttMs,
    first_frame_ms: live.firstFrameMs,
    stalled: live.stalled,
    nerd: live.nerd,
    fetches: doc?.fetches ?? null,
    segments: doc?.segments ?? null,
    transport: doc?.transport ?? null,
    receiver: doc?.receiver === undefined || doc.receiver === null ? null : { ...doc.receiver, ua: undefined },
  };
}

export function StatsForNerds({ open, onOpenChange }: { readonly open: boolean; readonly onOpenChange: (open: boolean) => void }): JSX.Element {
  const { t, i18n } = useLingui();
  const controller = useCastController();
  const cast = useCastSnapshot();
  const [now, setNow] = useState(() => Date.now());
  const [copied, setCopied] = useState(false);
  // Ask the receiver for its stats only while the drawer is open.
  useEffect(() => {
    if (!open) return undefined;
    controller.setStats(true);
    const timer = setInterval(() => { setNow(Date.now()); }, 1000);
    return (): void => {
      clearInterval(timer);
      controller.setStats(false);
    };
  }, [open, controller]);
  const live = useMemo(() => liveView(cast, now), [cast, now]);
  const n = live.nerd;
  const doc = cast.streamDoc;
  const probe = doc?.receiver ?? null;
  const caps = probe?.caps;
  const locale = i18n.locale;
  const dropPct = n === null ? null : droppedPercent(n);
  const steps = n !== null && n.steps.length > 0
    ? n.steps.map((s) => ({ at: s.atMs, line: `${s.from ?? '?'} → ${s.to ?? '?'}`, reason: s.reason }))
    : (doc?.transport?.fallbacks ?? []).map((f) => ({ at: f.at_unix_ms, line: `${rungName(f.rung)} ✕`, reason: f.stage + (f.ms == null ? '' : ` (${String(f.ms)} ms)`) }));
  const stale = live.reportAgeMs !== null && live.reportAgeMs > 10_000;
  const ageS = Math.round((live.reportAgeMs ?? 0) / 1000);
  const yes = t`yes`;
  const no = t`no`;
  const support = (v: string | null | undefined): string => (v === 'supported' ? yes : v === 'unsupported' ? no : v === 'absent' ? t`absent` : '—');

  const copy = (): void => {
    void navigator.clipboard.writeText(JSON.stringify(statsSnapshot(cast, now), null, 2)).then(
      () => { setCopied(true); setTimeout(() => { setCopied(false); }, 2000); },
      () => undefined,
    );
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent touchScroll className="max-h-[90dvh] max-w-2xl overflow-y-auto" data-testid="stats-drawer">
        <DialogHeader>
          <DialogTitle><Trans>Stats for nerds</Trans></DialogTitle>
          <DialogDescription>
            <Trans>Live figures from the engine and from the TV. A dash means the TV did not report it; nothing here is guessed.</Trans>
          </DialogDescription>
        </DialogHeader>
        <div className="grid grid-cols-2 gap-2 rounded-md border bg-muted/40 p-2 text-center sm:grid-cols-4" aria-label={t`Key figures`} role="group">
          {([[t`Rung`, rungName(live.rung)], [t`Latency`, formatMs(live.latencyMs)], [t`RTT`, formatMs(live.rttMs)], [t`Dropped`, dropPct === null ? '—' : `${dropPct.toFixed(1)} %`]] as const).map(([k, v]) => (
            <div key={k}><div className="text-xs text-muted-foreground">{k}</div><div className="font-mono text-base font-semibold tabular-nums">{v}</div></div>
          ))}
        </div>
        {doc === null && n === null ? (
          <p role="status" className="text-sm text-muted-foreground"><Trans>Waiting for the engine to describe this stream…</Trans></p>
        ) : null}
        {n === null && doc !== null ? (
          <p role="status" className="rounded-md border border-dashed p-2 text-xs text-muted-foreground">
            {cast.receiver === 'default'
              ? t`This TV runs Google's default receiver, which reports nothing. Only engine-side figures are shown.`
              : t`The TV has not sent its detailed stats yet (it starts within a second of opening this view). Engine-side figures are shown meanwhile.`}
          </p>
        ) : null}
        {stale ? (
          <p role="alert" className="text-xs text-destructive"><Trans>The last TV report is {ageS} s old: the figures may be out of date.</Trans></p>
        ) : null}
        <Section title={t`Transport`}>
          <Row k={t`Rung`} v={`${rungName(live.rung)}${live.rungMode === 'locked' ? ` (${t`locked`})` : live.rungMode === 'auto' ? ` (${t`auto`})` : ''}`} />
          <Row k={t`Since`} v={doc?.transport?.since_unix_ms == null ? '—' : formatAgo(doc.transport.since_unix_ms, now, locale)} />
          <Row k={t`RTT`} v={formatMs(live.rttMs)} />
          <Row k={t`Latency (median / p95)`} v={`${formatMs(live.latencyMs)} / ${formatMs(live.latencyP95Ms)}`} />
          <Row k={t`First frame`} v={formatMs(live.firstFrameMs)} />
          <Row k={t`Stalled`} v={live.stalled ? t`yes — no frame for 2 s` : no} />
          <Row k={t`Player resets`} v={doc?.transport ? `${String(doc.transport.resets.soft)} ${t`soft`} · ${String(doc.transport.resets.hard)} ${t`hard`}${doc.transport.resets.last ? ` · ${doc.transport.resets.last}` : ''}` : '—'} />
        </Section>
        <Section title={t`Playback`}>
          <Row k={t`Resolution`} v={n?.width != null && n.height != null ? `${String(n.width)}×${String(n.height)}${n.fps != null ? ` @ ${String(Math.round(n.fps * 100) / 100)} fps` : ''}` : cast.report?.width != null ? `${String(cast.report.width)}×${String(cast.report.height)}` : '—'} />
          <Row k={t`Buffer (video / audio)`} v={`${formatSeconds(n?.bufferVideoS)} / ${formatSeconds(n?.bufferAudioS)}`} />
          <Row k={t`Bitrate (video / audio / network)`} v={`${formatBitrate(n?.bitrateVideoBps)} / ${formatBitrate(n?.bitrateAudioBps)} / ${formatBitrate(n?.bitrateNetBps)}`} />
          <Row k={t`Frames (decoded / dropped / stalls)`} v={`${formatCount(n?.decoded)} / ${formatCount(n?.dropped)}${dropPct === null ? '' : ` (${dropPct.toFixed(2)} %)`} / ${formatCount(n?.stalls)}`} />
          <Row k={t`A/V sync`} v={n?.avsyncMs == null ? '—' : `${formatSigned(n.avsyncMs)} ${n.avsyncMs > 0 ? t`(audio late)` : n.avsyncMs < 0 ? t`(audio early)` : ''}`} />
        </Section>
        <Section title={t`Codecs`}>
          <Row k={t`Video`} v={n?.videoCodec ?? '—'} />
          <Row k={t`Audio`} v={`${n?.audioCodec ?? '—'}${n?.audioChannels != null ? ` · ${String(n.audioChannels)} ch` : ''}${n?.audioHz != null ? ` · ${String(n.audioHz)} Hz` : ''}`} />
          <Row k={t`Subtitles`} v={n?.subFormat == null ? '—' : `${n.subFormat}${n.subCues != null ? ` · ${String(n.subCues)} ${t`cues`}` : ''}`} />
          <Row k={t`Segments / playlist fetches`} v={doc === null ? '—' : `${String(doc.segments)} / ${String(doc.fetches.playlists)}`} />
        </Section>
        <section className="grid gap-1.5" aria-labelledby="stats-steps">
          <h3 id="stats-steps" className="text-xs font-semibold uppercase tracking-wide text-muted-foreground"><Trans>Step-down history</Trans></h3>
          {steps.length === 0 ? (
            <p className="text-sm text-muted-foreground"><Trans>No step-downs: the TV has stayed on its first rung.</Trans></p>
          ) : (
            <ol className="grid gap-1 text-sm">
              {steps.map((s, i) => (
                <li key={`${String(s.at)}-${String(i)}`} className="flex flex-wrap gap-x-3 font-mono text-xs">
                  <span className="text-muted-foreground">{s.at === null ? '—' : formatAgo(s.at, now, locale)}</span>
                  <span>{s.line}</span>
                  <span className="text-muted-foreground">{s.reason ?? ''}</span>
                </li>
              ))}
            </ol>
          )}
          {probe !== null && probe.skip.length > 0 ? (
            <p className="text-xs text-muted-foreground">
              <Trans>Avoiding for now:</Trans> {probe.skip.map((s) => `${rungName(s.rung)} (${String(s.seconds)} s)`).join(', ')}
            </p>
          ) : null}
        </section>
        <Section title={t`Receiver and capabilities`}>
          <Row k={t`Receiver build`} v={live.build ?? '—'} />
          <Row k={t`Kind`} v={live.kind ?? '—'} />
          <Row k={t`Chrome`} v={live.chrome ?? chromeVersion(probe?.ua) ?? '—'} />
          <Row k="WebTransport" v={yesNo(caps?.wt ?? n?.wt, yes, no)} />
          <Row k="MSE" v={yesNo(caps?.mse ?? n?.mse, yes, no)} />
          <Row k="WebRTC" v={yesNo(caps?.rtc ?? n?.rtc, yes, no)} />
          <Row k={t`Opus (WebRTC)`} v={yesNo(caps?.rtc_opus, yes, no)} />
          <Row k={t`Video decode (any / hardware)`} v={`${support(caps?.vdec)} / ${yesNo(caps?.vdec_hw, yes, no)}`} />
          <Row k={t`Audio decode`} v={support(caps?.adec)} />
          <Row k="SRT" v={caps?.srt ?? '—'} />
        </Section>
        <Section title={t`Engine stream`}>
          <Row k={t`Stream id`} v={redactId(cast.streamId)} />
          <Row k={t`Cast output`} v={cast.output ?? '—'} />
          <Row k={t`Last TV report`} v={live.reportAgeMs === null ? '—' : `${(live.reportAgeMs / 1000).toFixed(0)} s`} />
        </Section>
        <div className="flex justify-end">
          <Button variant="outline" onClick={copy}>
            <Copy aria-hidden="true" />
            {copied ? <Trans>Copied</Trans> : <Trans>Copy as JSON</Trans>}
          </Button>
        </div>
      </DialogContent>
    </Dialog>
  );
}

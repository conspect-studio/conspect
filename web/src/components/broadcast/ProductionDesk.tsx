import { busKeyReason, deskControlReason, tallyForSource } from './deskSafety';
import { keyTallyForSource } from '../../api/keyers';
import { Info, SlidersHorizontal, TriangleAlert } from 'lucide-react';
import { useEffect, useMemo, useRef, useState } from 'react';
import type { CSSProperties, JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from 'react-router-dom';
import { commandSwitcher, getSwitcher, planSwitcher } from '../../api/switcher';
import { WIPE_PATTERNS } from '../../api/switcher';
import type { SwitcherAction, SwitcherRequest, TransitionDescriptor, WipePattern } from '../../api/switcher';
import { newIdempotencyKey, OperationApiError } from '../../api/operations';
import { createApiClient } from '../../api/client';
import { useLayouts } from '../../api/queries';
import { useAlarms } from '../../api/alarmsQueries';
import { useMediaPlayers } from '../../api/media-playersQueries';
import { useSources } from '../../resources/queries';
import { useSourceStatus } from '../../api/sourceStatus';
import type { SourceDemand } from '../../api/sourceStatus';
import { subscribeRealtime } from '../../realtime/shared';
import { useEngineEvents } from '../../realtime/useEngineEvents';
import type { LiveTile } from '../../realtime/useEngineEvents';
import { switcherOperationEvidence } from '../../realtime/operationEvidence';
import { tileForSource, useLiveTiles } from '../../resources/useLiveTiles';
import { meterFillPercent, useAudioMeter } from '../../realtime/useAudioMeter';
import { usePreviewCapabilities, whepAvailable } from '../../preview/capabilities';
import { PreviewSurface } from '../../preview/PreviewSurface';
import { useJpegStill } from '../../preview/useJpegPreview';
import { WallCrop, WallStreamProvider, useWallStatus, useWallSurface } from '../../preview/WallStream';
import { Dialog, DialogContent, DialogTitle } from '../ui/dialog';
import { useOperationFeedback, useSubmitTrackedOperation } from './useOperationFeedback';
import { OperationFeedback } from './OperationFeedback';
import { useTakeLock } from './BroadcastShell';
import { DeskCastButton } from '../../cast/DeskCastButton';
import { tickConfirmed, useTickAdvancedAt } from './tickObservation';

const STATE_KEY = ['switcher', 'me1'] as const;
const SENDING = '\u0000sending';
function PreviewMonitor({ program, source, fresh, switcherAvailable }: { readonly program: boolean; readonly source: string | undefined; readonly fresh: boolean; readonly switcherAvailable: boolean }): JSX.Element {
  const { t } = useLingui();
  const caps = usePreviewCapabilities();
  // Shared wall: the preview cell is whatever source the wall currently shows on preview.
  const wallPreview = useWallSurface(useWallSurface(undefined).previewSource);
  const pvwLive = !program && wallPreview.live && wallPreview.cell !== undefined;
  const pvwStill = useJpegStill('/api/v1/preview/switcher/me1/preview.jpg', 1000, !program && !pvwLive);
  const pvw = pvwStill.url;
  const pvwUnavailable = !program && !pvwLive && pvwStill.state === 'unavailable';
  const [diagHost, setDiagHost] = useState<HTMLDivElement | null>(null);
  const [transportUnavailable, setTransportUnavailable] = useState(false);
  const still = program ? (!whepAvailable(caps.data, 'program') && (!caps.data?.moq || transportUnavailable)) : !pvwLive && pvw !== undefined;
  // The program pane has no switcher-driven frame source of its own: when the
  // switcher itself is unavailable (no backend deployed, per deskControlReason),
  // no frame can ever arrive. PreviewSurface (with its own WHEP→JPEG fallback
  // ladder and badge) still mounts unconditionally — it is the only thing that
  // owns the program-monitor fallback and must never be removed from the DOM —
  // and this honest no-switcher phrase is shown ALONGSIDE it, in the caption,
  // never in its place.
  const programUnavailable = program && !switcherAvailable;
  return <figure className={`bd-monitor ${program ? 'bd-pgm' : 'bd-pvw'}`} data-tally={fresh && source ? (program ? 'program' : 'preview') : 'unknown'}>
    <div className="bd-picture">{program ? <><PreviewSurface scope="program" whepEndpoint="/api/v1/preview/program/whep" jpegPath="/api/v1/preview/program.jpg" label={t`Program monitor`} capabilities={caps.data} className="bd-video" diagnosticsHost={diagHost} onTransportUnavailable={() => { setTransportUnavailable(true); }} />{programUnavailable ? <p role="status" className="bd-no-switcher bd-no-switcher-picture" data-testid="program-unavailable-picture"><Trans>Preview unavailable — switcher backend not deployed</Trans></p> : null}</> : pvwLive && wallPreview.previewSource ? <WallCrop source={wallPreview.previewSource} label={t`Preview monitor`} className="bd-video" testId="preview-wall" /> : pvwUnavailable ? <span role="status" data-testid="preview-unavailable"><Trans>Preview unavailable — switcher backend not deployed</Trans></span> : pvw ? <div className="bd-jpeg"><img src={pvw} alt={t`Preview monitor`} />{pvwStill.state === 'stale' ? <em className="bd-stale" data-testid="preview-stale"><Trans>Stale</Trans></em> : null}</div> : pvwStill.requestFailed ? <span role="status"><Trans>Preview request failed — retrying</Trans></span> : <span><Trans>Waiting for a frame…</Trans></span>}</div>
    {program ? <div className="bd-diag-slot" ref={setDiagHost} data-testid="desk-fallback-slot" /> : null}
    <figcaption><div className="bd-monitor-actions" data-monitor-actions={program ? 'program' : 'preview'}><DeskCastButton bus={program ? 'program' : 'preview'} /></div><div className="bd-capline"><b>{program ? (fresh && source ? t`● ON AIR — PROGRAM` : t`○ PROGRAM — unconfirmed`) : (fresh && source ? t`▲ PREVIEW` : t`△ PREVIEW — unconfirmed`)}</b><span>{source ?? t`Unknown source`}</span></div><small>{fresh ? t`Engine-confirmed bus` : t`Unconfirmed / stale`}{pvwUnavailable || programUnavailable ? null : still ? <> · {t`Still preview (~1 fps) — live video is unavailable for this preview`}</> : null}</small></figcaption>
    <MonitorMeters program={program} />
  </figure>;
}

/**
 * Program/Preview meter footer slot (ADR fix #647 item 6): both panes get the
 * same fixed-height slot, so labels and Cast buttons align. The program bus
 * is the only one with measured telemetry (`audio.meter`); the preview bus
 * has none, so its slot states that honestly rather than guessing a level.
 */
function MonitorMeters({ program }: { readonly program: boolean }): JSX.Element {
  // Pane-scoped testid: the program pane keeps its existing
  // `desk-meters-unavailable` id (asserted by prior tests); the preview pane,
  // which never has telemetry, gets its own id so both can render at once
  // without colliding on a single-match query.
  if (!program) return <div className="bd-meter-note" data-testid="desk-meters-unavailable-preview"><Trans>Audio meters unavailable — no measured level telemetry</Trans></div>;
  return <ProgramLevels />;
}

/** Program L/R levels strictly from the audio.meter telemetry; otherwise explicitly unavailable. */
function ProgramLevels(): JSX.Element {
  const { current, status } = useAudioMeter();
  // A dropped meter socket must not leave a frozen level on screen.
  if (status !== 'open' || current === undefined || current.peak_db.length === 0) return <div className="bd-meter-note" data-testid="desk-meters-unavailable"><Trans>Audio meters unavailable — no measured level telemetry</Trans></div>;
  return <ul className="bd-meters" aria-label="Program meters" data-testid="desk-meters">{current.peak_db.map((db, i) => <li key={i}><span>{current.peak_db.length === 2 ? (i === 0 ? 'L' : 'R') : String(i + 1)}</span><i aria-hidden="true"><em style={{ width: `${String(meterFillPercent(db))}%` }} /></i><b>{db.toFixed(1)} dBFS</b></li>)}</ul>;
}

/** Truthful wall label from the live tile lifecycle; no tile means unconfirmed. */
function TileLabel({ tile }: { readonly tile: LiveTile | undefined }): JSX.Element {
  if (!tile) return <Trans>Signal unconfirmed</Trans>;
  return tile.state === 'LIVE' ? <Trans>Input receiving</Trans> : tile.state === 'RECONNECTING' ? <Trans>Starting</Trans> : tile.state === 'STALE' ? <Trans>Stale</Trans> : <Trans>No signal</Trans>;
}

/** Tally text + glyph (never colour alone); unknown stays unknown. */
function tallyGlyph(tally: string): string {
  return tally === 'program' ? '● PGM' : tally === 'preview' ? '▲ PVW' : tally === 'dark' ? '○ OFF' : '? UNKNOWN';
}

/** Longest engine `detail` shown on a tile, in characters. */
const TILE_DETAIL_MAX_CHARS = 160;

/**
 * The engine's reason as one bounded, plain-text line. React renders it as a
 * text node, so a detail containing markup shows literally — never as HTML.
 */
function tileDetail(detail: string | null | undefined): string | undefined {
  if (!detail) return undefined;
  // Drop Unicode format characters (bidi overrides, zero-width marks), turn any
  // other control character into a space, then collapse: one bounded, plain line.
  const flat = detail.replace(/\p{Cf}/gu, '').replace(/\p{Cc}/gu, ' ').replace(/\s+/gu, ' ').trim();
  if (!flat) return undefined;
  // Count code points, not UTF-16 units, so a truncation never splits a pair.
  const chars = Array.from(flat);
  return chars.length > TILE_DETAIL_MAX_CHARS ? `${chars.slice(0, TILE_DETAIL_MAX_CHARS).join('')}…` : flat;
}

/**
 * The banner text of a refused switcher command: the problem title, then the
 * engine's reason (RFC 9457 `detail`) when it gave one, so a refusal says why
 * (e.g. a media player with no channel) instead of only "Conflict".
 */
function commandErrorText(err: Error): string {
  const detail = err instanceof OperationApiError ? tileDetail(err.detail) : undefined;
  return detail !== undefined && detail !== err.message ? `${err.message}: ${detail}` : err.message;
}

/**
 * A wall tile's picture, or the reason it has none. Every state resolves to a
 * picture or stated text: a failed source shows a no-signal slate with the
 * engine's reason, a starting source says "Starting" over its last good frame,
 * and a stale still keeps its "Stale frame" mark.
 */
function SourcePicture({ id, demand }: { readonly id: string; readonly demand: SourceDemand | undefined }): JSX.Element {
  const { t } = useLingui();
  // Keeps the last good frame across failed polls; stale only after a bounded age (max(5 polls,10 s)).
  const wall = useWallSurface(id);
  const phase = demand?.phase;
  // Keep polling while the cell is not live — including a failed source: the poll
  // holds its 5 s preview demand, and dropping it would lapse the lease and flip
  // the tile to "Idle" (a scoped viewer, or a wall without that cell, has no other
  // demand keeper). The route answers the typed problem instead of a frame.
  const { url, state, requestFailed } = useJpegStill(`/api/v1/preview/inputs/${encodeURIComponent(id)}.jpg`, 2000, !wall.live);
  if (wall.live) return <WallCrop source={id} label={t`Source live preview`} className="bd-source-picture" />;
  const reason = tileDetail(demand?.detail);
  if (phase === 'failed') return <span role="status" className="bd-slate" data-testid="tile-failed"><span className="bd-slate-title"><Trans>No signal</Trans></span>{reason !== undefined ? <span className="bd-slate-detail" data-testid="tile-failed-detail">{reason}</span> : null}</span>;
  if (requestFailed && url === undefined) return <span role="status" className="bd-slate" data-testid="tile-preview-failed"><Trans>Preview request failed — retrying</Trans></span>;
  if (phase === 'starting' || (phase === 'idle' && demand?.video_wanted === true)) return url !== undefined
    ? <><img className="bd-source-picture" src={url} alt={t`Source still preview`} data-still-state={state} /><em className="bd-tile-overlay" data-testid="tile-starting"><Trans>Starting</Trans></em></>
    : <span role="status" className="bd-slate" data-testid="tile-starting"><span className="bd-slate-title"><Trans>Starting</Trans></span></span>;
  if (url !== undefined) return <><img className="bd-source-picture" src={url} alt={t`Source still preview`} data-still-state={state} />{state === 'stale' ? <em className="bd-stale" data-testid="tile-stale"><Trans>Stale frame</Trans></em> : null}</>;
  if (phase === 'idle') return <span role="status" className="bd-slate" data-testid="tile-idle"><span className="bd-slate-title"><Trans>Idle — not in use</Trans></span></span>;
  return <span data-testid="tile-no-frame"><Trans>No confirmed frame</Trans></span>;
}

type TransitionKind = 'mix' | 'wipe' | 'dip' | 'stinger';
/** Longest frame count a stinger carries in any field (ADR-0112 §5). */
const MAX_STINGER_FRAMES = 1000;
/** Desk-side draft of the transition parameters; the engine's selection is the truth. */
/**
 * `borderColor` is absent while neither the selection nor the operator set one: a
 * positive-width band without a colour draws nothing, and the desk must not invent one.
 */
interface TransitionDraft {
  readonly pattern: WipePattern; readonly reverse: boolean; readonly softness: number; readonly borderWidth: number; readonly borderColor?: string; readonly dipColor: string;
  /** Stinger (ADR-0112 §5): the media player (`''` = the first configured one) and its frame counts. */
  readonly player: string; readonly preRoll: number; readonly clipDuration: number; readonly triggerPoint: number; readonly mixRate: number;
}
const DEFAULT_DRAFT: TransitionDraft = { pattern: 'linear_edge', reverse: false, softness: 0, borderWidth: 0, dipColor: '#000000', player: '', preRoll: 5, clipDuration: 50, triggerPoint: 20, mixRate: 10 };
/** What the colour picker shows (and what a border-control edit adopts) when no colour is set. */
const DEFAULT_BORDER_COLOR = '#ffffff';

function isWipePattern(pattern: string): pattern is WipePattern {
  return (WIPE_PATTERNS as readonly string[]).includes(pattern);
}

/** The draft the engine's confirmed selection implies (defaults for what it does not carry). */
function draftFromSelection(transition: TransitionDescriptor | undefined): TransitionDraft {
  if (transition?.kind === 'wipe') {
    return {
      ...DEFAULT_DRAFT,
      ...(isWipePattern(transition.pattern) ? { pattern: transition.pattern } : {}),
      reverse: transition.reverse ?? false,
      softness: transition.softness ?? 0,
      borderWidth: transition.border_width ?? 0,
      ...(transition.border_color ? { borderColor: transition.border_color } : {}),
    };
  }
  if (transition?.kind === 'dip' && transition.color) return { ...DEFAULT_DRAFT, dipColor: transition.color };
  if (transition?.kind === 'stinger') return { ...DEFAULT_DRAFT, player: transition.player, preRoll: transition.pre_roll, clipDuration: transition.clip_duration, triggerPoint: transition.trigger_point, mixRate: transition.mix_rate };
  return DEFAULT_DRAFT;
}

const DRAFT_KEYS = ['pattern', 'reverse', 'softness', 'borderWidth', 'borderColor', 'dipColor', 'player', 'preRoll', 'clipDuration', 'triggerPoint', 'mixRate'] as const satisfies readonly (keyof TransitionDraft)[];

/** Why the draft is not a stinger the engine renders, or `undefined` when it is (ADR-0112 §5). */
function stingerProblem(draft: TransitionDraft, player: string | undefined): 'no-player' | 'range' | 'window' | undefined {
  if (player === undefined || player === '') return 'no-player';
  const counts = [draft.preRoll, draft.clipDuration, draft.triggerPoint, draft.mixRate];
  if (!counts.every((n) => Number.isInteger(n) && n >= 1 && n <= MAX_STINGER_FRAMES)) return 'range';
  if (draft.triggerPoint + draft.mixRate > draft.clipDuration) return 'window';
  return undefined;
}

/**
 * The unsaved local edits of `next` against the confirmed draft: only fields
 * that differ. Reconciling with a new engine selection keeps every edit the
 * engine does not now match (never overwritten) and drops the ones it does.
 */
function unsavedEdits(next: Partial<TransitionDraft>, confirmed: TransitionDraft): Partial<TransitionDraft> {
  let edits: Partial<TransitionDraft> = {};
  for (const key of DRAFT_KEYS) {
    const value = next[key];
    if (value !== undefined && value !== confirmed[key]) edits = { ...edits, [key]: value };
  }
  return edits;
}

/**
 * The descriptor `set_transition` sends; AUTO replaces `rate` with its own frames.
 * Fields of the confirmed selection the desk does not expose (`position_xy`,
 * `switch_point`, …) are kept when the kind is unchanged.
 */
function transitionDescriptor(kind: TransitionKind, draft: TransitionDraft, rate: number, confirmed?: TransitionDescriptor, player = draft.player): TransitionDescriptor {
  if (kind === 'mix') return { kind: 'mix', rate };
  // A stinger keeps its own timing; AUTO's frames do not replace it (ADR-0112 §5).
  if (kind === 'stinger') return { kind: 'stinger', player, pre_roll: draft.preRoll, clip_duration: draft.clipDuration, trigger_point: draft.triggerPoint, mix_rate: draft.mixRate };
  if (kind === 'dip') return { ...(confirmed?.kind === 'dip' ? confirmed : {}), kind: 'dip', rate: Math.max(2, rate), color: draft.dipColor };
  const wipe: TransitionDescriptor = { ...(confirmed?.kind === 'wipe' ? confirmed : {}), kind: 'wipe', pattern: draft.pattern, rate, reverse: draft.reverse, softness: draft.softness, border_width: draft.borderWidth };
  // No band: drop a confirmed border colour rather than send a stale one. A band
  // keeps the colour only when the selection or the operator set one (P3R2-A).
  if (draft.borderWidth > 0 && draft.borderColor !== undefined) return { ...wipe, border_color: draft.borderColor };
  delete wipe.border_color;
  return wipe;
}

/** The engine's selected kind for the desk keys; a selected CUT makes AUTO a MIX. */
function selectedKind(transition: TransitionDescriptor | undefined): TransitionKind {
  return transition?.kind === 'wipe' || transition?.kind === 'dip' || transition?.kind === 'stinger' ? transition.kind : 'mix';
}

/** The engine's selected wipe pattern, if the selection is a wipe. */
function selectedPattern(transition: TransitionDescriptor | undefined): string | undefined {
  return transition?.kind === 'wipe' ? transition.pattern : undefined;
}

/** A ~50% progress thumbnail of a wipe pattern: incoming (light) revealed over outgoing (dark). */
export function WipeThumbnail({ pattern, reverse, label }: { readonly pattern: WipePattern; readonly reverse: boolean; readonly label?: string }): JSX.Element {
  const shape = pattern === 'linear_edge' ? <rect x="0" y="0" width="16" height="18" />
    : pattern === 'vertical' ? <rect x="0" y="0" width="32" height="9" />
      : pattern === 'diagonal' ? <polygon points="0,0 32,0 0,18" />
        : pattern === 'box' ? <rect x="8" y="4.5" width="16" height="9" />
          : <circle cx="16" cy="9" r="7" />;
  // Reverse mirrors the field: the other side, or closing in from the outside.
  const flip = reverse && (pattern === 'linear_edge' || pattern === 'vertical' || pattern === 'diagonal');
  const inverted = reverse && !flip;
  return <svg className="bd-wipe-thumb" viewBox="0 0 32 18" width="32" height="18" role={label ? 'img' : undefined} aria-label={label} aria-hidden={label ? undefined : true} data-pattern={pattern} data-reverse={reverse}>
    <rect width="32" height="18" fill={inverted ? '#d8dee8' : '#2a2f3a'} />
    <g fill={inverted ? '#2a2f3a' : '#d8dee8'} transform={flip ? (pattern === 'vertical' ? 'matrix(1 0 0 -1 0 18)' : 'matrix(-1 0 0 -1 32 18)') : undefined}>{shape}</g>
  </svg>;
}

/** Real bus state and correlated commands inside the approved desk composition. */
export function ProductionDesk(): JSX.Element {
  return <WallStreamProvider><ProductionDeskBody /></WallStreamProvider>;
}

function WallNote() {
  const wall = useWallStatus();
  if (wall.live) return <p className="bd-still-note" data-testid="wall-live-note" data-transport={wall.transport} data-ice-pair={wall.icePair ?? 'none'}>{wall.transport === 'moq' ? <Trans>Wall tiles are live video from one shared MoQ stream; a tile without a live cell shows its still.</Trans> : <Trans>Wall tiles are live video from one shared WebRTC session; a tile without a live cell shows its still.</Trans>}</p>;
  return <p className="bd-still-note" data-testid="wall-still-note"><Trans>Wall tiles are still previews refreshed every ~2 s — not live video.</Trans>{wall.reason ? <> <span data-testid="wall-still-reason" data-reason={wall.reason} aria-hidden="true" /></> : null}</p>;
}

/** One desk command: a select carries a source, `set_transition` a descriptor. */
interface DeskCommand { readonly action: SwitcherAction; readonly source?: string; readonly transition?: TransitionDescriptor }

function ProductionDeskBody(): JSX.Element {
  const { t } = useLingui();
  const qc = useQueryClient();
  const { status } = useEngineEvents();
  const { locked } = useTakeLock();
  const state = useQuery({ queryKey: STATE_KEY, queryFn: () => getSwitcher(), retry: false, refetchInterval: 2000 });
  const sources = useSources();
  const demand = useSourceStatus();
  // Existing alarm contract: active system alarms only, not a whole-engine health verdict.
  const alarms = useAlarms({ active: true, scope: 'system' });
  const client = useMemo(() => createApiClient(), []);
  const layouts = useLayouts(client);
  const players = useMediaPlayers();
  const tiles = useLiveTiles();
  // The tile cache is seeded {} before any snapshot; an empty map means no snapshot yet, not zero tiles.
  const tilesKnown = tiles.size > 0;
  const [operationId, setOperationId] = useState<string>();
  const operation = useOperationFeedback(operationId);
  const submit = useSubmitTrackedOperation();
  const [error, setError] = useState<string>();
  const [failure, setFailure] = useState<string>();
  const [confirm, setConfirm] = useState<{ action: SwitcherAction; source?: string }>();
  const [frames, setFrames] = useState('30');
  // The draft is the engine's confirmed selection overlaid with unsaved local edits.
  const confirmedTransition = state.data?.transition;
  const confirmedKey = JSON.stringify(confirmedTransition ?? null);
  const confirmedDraft = draftFromSelection(confirmedTransition);
  const [edits, setEdits] = useState<Partial<TransitionDraft>>({});
  // Reconcile once per changed engine selection (by value: each poll is a fresh object),
  // adjusting state during render rather than in an effect.
  const [reconciledKey, setReconciledKey] = useState(confirmedKey);
  if (reconciledKey !== confirmedKey) {
    setReconciledKey(confirmedKey);
    setEdits(unsavedEdits(edits, confirmedDraft));
  }
  const draft: TransitionDraft = { ...confirmedDraft, ...edits };
  const setDraft = (next: TransitionDraft): void => { setEdits(unsavedEdits(next, confirmedDraft)); };
  const [help, setHelp] = useState(false);
  const [now, setNow] = useState(Date.now);
  // 'sending' from click until the tracker record is terminal; then the operation id.
  const [guard, setGuard] = useState<string>();
  const advancedAt = useTickAdvancedAt(qc, STATE_KEY.join('/'), state.data?.tick, state.dataUpdatedAt);
  useEffect(() => { const timer = setInterval(() => { setNow(Date.now()); }, 1000); return () => { clearInterval(timer); }; }, []);
  useEffect(() => subscribeRealtime('switcher', (envelope) => {
    if (envelope.t !== 'switcher.operation') return;
    const evidence = switcherOperationEvidence(envelope);
    if (evidence !== undefined && evidence.corr === operationId && evidence.resource === 'me1' && evidence.verdict === 'failed') setFailure(evidence.reason);
    void qc.invalidateQueries({ queryKey: STATE_KEY });
  }, undefined, () => { void qc.invalidateQueries({ queryKey: STATE_KEY }); }), [qc, operationId]);
  const settled = operation?.phase === 'applied' || operation?.phase === 'failed';
  // Derived: in flight from click until the record for THIS command is terminal.
  const inFlight = guard !== undefined && !(guard !== SENDING && guard === operationId && settled);
  // Fresh = the engine tick was observed ADVANCING and the poll is recent. Socket-open and
  // poll/refetch time alone never prove the program is on air.
  const fresh = tickConfirmed(advancedAt, state.dataUpdatedAt, now, state.isError);
  const baseReason = deskControlReason(!!state.data, status === 'open', fresh, state.data?.in_flight ?? false, operationId !== undefined && !settled);
  const reason = baseReason ?? (inFlight ? 'Command in flight' : undefined);
  const mutate = useMutation({ mutationFn: async ({ action, source, transition }: DeskCommand) => {
    if (!lock.current) throw new Error('Command guard not held');
    if (baseReason) throw new Error(baseReason);
    const req: SwitcherRequest = { me: 'me1', program: 'main', action, ...(source ? { source } : {}), ...(action === 'auto' ? { duration_frames: Number(frames) } : {}), ...(transition ? { transition } : {}) };
    const plan = await planSwitcher(req);
    if (!plan.can_take) throw new Error(t`The engine refused this plan`);
    return submit(() => commandSwitcher(action, req, { idempotencyKey: newIdempotencyKey() }), { topic: 'switcher', resource: 'me1', event: 'switcher.operation', terminal: { kind: 'switcher-operation', me: 'me1' } });
  }, onSuccess: (result) => { setOperationId(result.operationId); setGuard(result.operationId); setError(undefined); setFailure(undefined); }, onError: (err: Error) => { setError(commandErrorText(err)); setGuard(undefined); lock.current = false; } });
  const disabled = !!reason || mutate.isPending || inFlight;
  const sameBuses = state.data !== undefined && state.data.preview_source === state.data.program_source;
  const framesValid = /^[0-9]+$/.test(frames) && Number(frames) >= 1 && Number(frames) <= 1000;
  const autoReason = sameBuses ? t`Preview and Program carry the same source` : !framesValid ? t`Enter 1–1000 frames` : undefined;
  // Synchronous guard: state is not committed between two same-turn clicks, so a ref gates the second.
  // Held from before mutate until the command is terminal; released by the effect below or on error.
  const lock = useRef(false);
  const send = (command: DeskCommand): void => {
    if (lock.current || disabled || (locked && command.action !== 'select_preview' && command.action !== 'set_transition')) return;
    lock.current = true;
    setGuard(SENDING);
    mutate.mutate(command);
  };
  const request = (action: SwitcherAction, source?: string): void => {
    if (lock.current || disabled || (locked && action !== 'select_preview')) return;
    const command = { action, ...(source ? { source } : {}) };
    if (action === 'select_program' || action === 'cut' || action === 'auto') setConfirm(command);
    else send(command);
  };
  useEffect(() => { if (!inFlight && !mutate.isPending) lock.current = false; }, [inFlight, mutate.isPending]);
  const kind = selectedKind(state.data?.transition);
  const kindLabel = kind === 'wipe' ? 'WIPE' : kind === 'dip' ? 'DIP' : kind === 'stinger' ? 'STINGER' : 'MIX';
  const rate = framesValid ? Number(frames) : 30;
  // The stinger's player: the draft's, else the first configured media player.
  const stingerPlayer = draft.player !== '' ? draft.player : players.data?.[0]?.id;
  const stingProblem = stingerProblem(draft, stingerPlayer);
  const stingReason = stingProblem === 'no-player' ? t`Configure a media player to use a stinger` : stingProblem === 'range' ? t`Stinger frame counts are 1–1000` : stingProblem === 'window' ? t`The mix must end inside the clip (trigger point + mix frames ≤ clip frames)` : undefined;
  // Selecting is not a take: no confirmation, but the same guard and plan → command path.
  const select = (next: TransitionKind, nextDraft: TransitionDraft = draft): void => { send({ action: 'set_transition', transition: transitionDescriptor(next, nextDraft, rate, confirmedTransition, stingerPlayer ?? '') }); };
  const transitionReason = framesValid ? undefined : t`Enter 1–1000 frames`;
  const keyReason = (k: TransitionKind): string | undefined => k === 'stinger' ? stingReason : transitionReason;
  // A stinger runs for its own pre-roll plus clip, whatever AUTO's frames say.
  const confirmedStinger = confirmedTransition?.kind === 'stinger' ? confirmedTransition : undefined;
  const autoFrames = confirmedStinger ? String(confirmedStinger.pre_roll + confirmedStinger.clip_duration) : frames;
  const keyTitle = (k: TransitionKind): string => k === 'mix' ? t`Select a MIX for the next AUTO` : k === 'wipe' ? t`Select a WIPE for the next AUTO` : k === 'dip' ? t`Select a DIP for the next AUTO` : t`Select a STINGER for the next AUTO`;
  const stepFrames = (field: 'preRoll' | 'clipDuration' | 'triggerPoint' | 'mixRate') => (e: { target: { value: string } }): void => { setDraft({ ...draft, [field]: Number(e.target.value) }); };
  const patternName = (pattern: WipePattern): string => pattern === 'linear_edge' ? t`Horizontal wipe` : pattern === 'vertical' ? t`Vertical wipe` : pattern === 'diagonal' ? t`Diagonal wipe` : pattern === 'box' ? t`Box wipe` : t`Circle wipe`;
  const name = (id: string | undefined): string | undefined => sources.data?.find((s) => s.id === id)?.name ?? id;
  const deskStyle: CSSProperties & Record<`--desk-${string}`, number> = { '--desk-inputs': Math.max(1, sources.data?.length ?? 1), '--desk-columns': (sources.data?.length ?? 0) > 12 ? 8 : 6, '--desk-rows': Math.max(1, Math.ceil((sources.data?.length ?? 0) / ((sources.data?.length ?? 0) > 12 ? 8 : 6))) };
  // #647-r7 item 4: PGM TC and SHOW ELAPSED have no engine API source at all
  // (always unavailable); ENGINE TICK is the only one of the three that can
  // ever carry a real value. All three unavailable together — i.e. no tick —
  // collapses the strip to one honest chip instead of three empty cells.
  const engineTick = state.data?.tick;
  const statusStripCollapsed = engineTick === undefined;
  return <section className="production-desk" aria-label={t`Production desk`} data-dense={(sources.data?.length ?? 0) > 12} data-ultra-dense={(sources.data?.length ?? 0) > 16} style={deskStyle}>
    <div className="bd-heading"><div><h1 data-route-heading="/"><Trans>Production desk</Trans></h1><div className="bd-help-panel" id="bd-help-desk" hidden={!help}><p><Trans>Tally vs signal: the wall border and lamp are tally (red = on program, amber = cue); the chip is signal state. A source can be live and red, or live and dark — never one merged state.</Trans></p><p><Trans>Takes are disabled while locked. Unlock in the header, then confirm the named source before changing Program.</Trans></p></div></div><button type="button" className="bd-help-btn" aria-label={t`Help`} title={t`Help`} aria-expanded={help} aria-controls="bd-help-desk" onClick={() => { setHelp((v) => !v); }}><Info aria-hidden="true" size={14} className="mv-help-ico" /> <Trans>Help</Trans></button><div className="bd-heading-side"><Link className="bd-alarm-btn" to="/alarms" data-alarm-count={alarms.isSuccess ? (alarms.data.length > 0 ? 'active' : 'none') : undefined} aria-label={alarms.isSuccess ? t`Alarms — ${alarms.data.length} active system` : t`Alarms`}>{alarms.isSuccess && alarms.data.length === 0 ? <span className="bd-alarm-zero">{t`0 alerts`}</span> : <><TriangleAlert aria-hidden="true" size={16} />{alarms.isSuccess ? <b>{alarms.data.length}</b> : null}</>}</Link>{statusStripCollapsed ? <div className="bd-desk-clock bd-desk-clock-collapsed" role="group" aria-label={t`Program timecode`}><span className="bd-cell bd-cell-na" data-testid="desk-status-unavailable"><Trans>Engine not connected</Trans>{reason === 'Switcher unavailable' ? <Link className="bd-controls-disabled-action" to="/switcher"><Trans>Open the Switcher page</Trans></Link> : null}</span></div> : <div className="bd-desk-clock" role="group" aria-label={t`Program timecode`}><span className="bd-cell bd-cell-na" title={t`No timecode source in the engine API`} data-testid="desk-tc-unavailable"><span className="bd-lbl">PGM TC</span><span className="bd-clock-na">— <Trans>unavailable</Trans></span></span><span className="bd-cell bd-cell-na" title={t`No show clock in the engine API`} data-testid="desk-elapsed-unavailable"><span className="bd-lbl">SHOW ELAPSED</span><span className="bd-clock-na">— <Trans>unavailable</Trans></span></span><span className="bd-cell bd-tick"><span className="bd-lbl"><Trans>ENGINE TICK</Trans></span><b>{engineTick}</b></span></div>}</div></div>
    <div className="bd-operation" role="status" hidden={!error && !operationId}>{error && <p role="alert">{error}</p>}{operationId && <OperationFeedback phase={operation?.phase === 'accepted' ? 'pending' : operation?.phase ?? 'unknown'} operationLabel={t`Switcher`} correlationId={operationId} failureReason={failure ?? t`Switcher operation rejected`} unknownReason={t`Outcome unknown; controls remain blocked until a correlated terminal event`} />}</div>
    <div className="bd-desk-grid">
      <PreviewMonitor program source={name(state.data?.program_source)} fresh={fresh && status === 'open'} switcherAvailable={!!state.data} />
      <PreviewMonitor program={false} source={name(state.data?.preview_source)} fresh={fresh && status === 'open'} switcherAvailable={!!state.data} />
      <section className="bd-wall" data-wall-empty={sources.data?.length === 0}><div className="bd-wall-heading"><h2><Trans>Multiview wall</Trans></h2>{sources.data?.length !== 0 ? <span><Trans>Select a source to Preview</Trans></span> : null}{sources.data?.length !== 0 ? <Link className="bd-route-link bd-add-source-link" to="/sources?new=1" aria-label={t`Add a source — opens the New source dialog`}><Trans>Add source</Trans></Link> : null}<Link className="bd-route-link" to="/routing"><Trans>Route / patch</Trans></Link></div><div className="bd-wall-grid">{sources.data?.map((source) => { const keyReason = reason ?? busKeyReason('preview', source.id, state.data, demand.data?.get(source.id)?.phase); const keyTally = fresh && status === 'open' ? keyTallyForSource(source.id, state.data?.keyers, state.data?.tally) : undefined; const keyBadge = keyTally === 'program' ? t`● PGM KEY` : keyTally === 'preview' ? t`▲ PVW KEY` : undefined; return <button type="button" className="bd-wall-tile" key={source.id} aria-disabled={disabled || keyReason !== undefined} aria-describedby={`desk-tally-${source.id} desk-signal-${source.id} desk-reason-${source.id}`} aria-label={t`Preview ${source.name}`} aria-pressed={tallyForSource(source.id, state.data, fresh && status === 'open') === 'preview'} title={keyReason} onClick={() => { if (!disabled && keyReason === undefined) request('select_preview', source.id); }} data-tile-state={tileForSource(tiles, source.id)?.state ?? 'unknown'} data-tally={tallyForSource(source.id, state.data, fresh && status === 'open')} data-key-tally={keyTally ?? 'none'}><SourcePicture id={source.id} demand={demand.data?.get(source.id)} /><small id={`desk-tally-${source.id}`}>{tallyGlyph(tallyForSource(source.id, state.data, fresh && status === 'open'))}{keyBadge !== undefined && <span data-testid={`tile-key-badge-${source.id}`}> · {keyBadge}</span>}</small><b>{source.name}</b><span className="sr-only" id={`desk-reason-${source.id}`}>{keyReason}</span><span id={`desk-signal-${source.id}`}><TileLabel tile={tileForSource(tiles, source.id)} /></span></button>; })}{sources.data?.length === 0 && <p className="bd-wall-empty" role="status">{sources.isError ? t`Source catalog unavailable` : t`No sources yet. Add a source to start the wall.`} <Link to="/sources?new=1" className="bd-wall-empty-link"><Trans>Add source</Trans></Link></p>}</div>{sources.data?.length !== 0 ? <WallNote /> : null}</section>
      <section className="bd-switcher"><h2><Trans>M/E 1 — Switcher</Trans></h2>
        <p className="bd-take-reason" role="status" hidden={!reason && !locked}>{reason ? <span className="bd-take-reason-switcher"><TriangleAlert aria-hidden="true" size={14} />{t`Controls disabled`}: {reason}{reason === 'Switcher unavailable' ? <Link className="bd-controls-disabled-action" to="/switcher"><Trans>Open the Switcher page</Trans></Link> : null}</span> : null}{locked ? <span className="bd-take-reason-lock"><Trans>Takes locked — unlock in the header before sending video to air.</Trans></span> : null}</p>
        <div className="bd-take-strip">
          <div className="bd-buses">{(['preview', 'program'] as const).map((bus) => <div className={`bd-bus bd-bus-${bus}`} key={bus} role="group" aria-label={bus === 'program' ? t`PGM bus — direct taps always confirm` : t`PVW bus`}><b>{bus === 'program' ? 'PGM' : 'PVW'}</b><div>{sources.data?.map((source, index) => { const keyReason = reason ?? busKeyReason(bus, source.id, state.data, demand.data?.get(source.id)?.phase); return <button key={source.id} aria-label={source.name} disabled={disabled || (locked && bus === 'program') || keyReason !== undefined} data-key-reason={keyReason} title={keyReason ? `${source.name} — ${keyReason}` : source.name} aria-pressed={tallyForSource(source.id, state.data, fresh && status === 'open') === bus} onClick={() => { request(bus === 'program' ? 'select_program' : 'select_preview', source.id); }}><span className="bd-key-name">{sources.data.length > 12 ? Array.from(source.name).slice(0, 10).join('') : source.name}</span><i className="bd-idx" aria-hidden="true">{index + 1}</i></button>; })}{!sources.data?.length && <span><Trans>No sources available</Trans></span>}</div></div>)}</div>
          <div className="bd-take-col">
            <div className="bd-takes"><div className="bd-transitions" role="group" aria-label={t`Transition type`}>{(['mix', 'wipe', 'dip', 'stinger'] as const).map((k) => <button key={k} disabled={disabled || keyReason(k) !== undefined} aria-pressed={kind === k} aria-label={k === 'stinger' ? 'STING' : undefined} title={keyReason(k) ?? keyTitle(k)} onClick={() => { select(k); }}>{k === 'stinger' ? 'STING' : k.toUpperCase()}</button>)}</div><div className="bd-execute"><button className="bd-auto" data-desk-blocked={reason !== undefined} disabled={disabled || locked || autoReason !== undefined} title={reason ? `AUTO — ${reason}` : autoReason ? `AUTO — ${autoReason}` : t`AUTO ${kindLabel} over ${autoFrames} frames`} onClick={() => { request('auto'); }}>AUTO</button><div className="bd-cutrow"><button className="bd-cut" data-desk-blocked={reason !== undefined} disabled={disabled || locked || sameBuses} title={reason ? `CUT — ${reason}` : sameBuses ? t`CUT — Preview and Program carry the same source` : undefined} aria-describedby="bd-cut-src" onClick={() => { request('cut'); }}>CUT</button><span id="bd-cut-src" className="sr-only">{t`Cuts to`} {name(state.data?.preview_source) ?? t`unknown source`}</span></div></div></div>
            <div className="bd-more"><label><Trans>AUTO frames</Trans><input aria-label={t`Auto frames`} value={frames} type="number" min="1" max="1000" disabled={disabled || locked || autoReason !== undefined} onChange={(e) => { setFrames(e.target.value); }} /></label>
              <details className="bd-transition-menu"><summary aria-label={t`Transition parameters`} title={t`Transition parameters`}><SlidersHorizontal aria-hidden="true" size={16} className="bd-transition-menu-icon" /><span className="bd-transition-menu-label"><Trans>Transition parameters</Trans></span></summary><fieldset className="bd-transition-params" disabled={disabled || transitionReason !== undefined} data-testid="transition-params"><legend className="sr-only"><Trans>Transition parameters</Trans></legend>
                <div className="bd-patterns" role="group" aria-label={t`Wipe pattern`}>{WIPE_PATTERNS.map((pattern) => <button type="button" key={pattern} aria-label={patternName(pattern)} title={patternName(pattern)} aria-pressed={selectedPattern(state.data?.transition) === pattern} onClick={() => { const next = { ...draft, pattern }; setDraft(next); select('wipe', next); }}><WipeThumbnail pattern={pattern} reverse={draft.reverse} /></button>)}</div>
                <div className="bd-wipe-preview" data-testid="transition-preview"><WipeThumbnail pattern={draft.pattern} reverse={draft.reverse} label={t`Preview of ${patternName(draft.pattern)} at 50%`} /></div>
                <label><input type="checkbox" checked={draft.reverse} onChange={(e) => { setDraft({ ...draft, reverse: e.target.checked }); }} /><Trans>Reverse</Trans></label>
                <label><Trans>Softness</Trans><input type="range" aria-label={t`Wipe softness`} min="0" max="0.5" step="0.01" value={draft.softness} onChange={(e) => { setDraft({ ...draft, softness: Number(e.target.value) }); }} /></label>
                <label><Trans>Border width</Trans><input type="range" aria-label={t`Wipe border width`} min="0" max="0.2" step="0.005" value={draft.borderWidth} onChange={(e) => { setDraft({ ...draft, borderWidth: Number(e.target.value), borderColor: draft.borderColor ?? DEFAULT_BORDER_COLOR }); }} /></label>
                <label><Trans>Border colour</Trans><input type="color" aria-label={t`Wipe border colour`} value={draft.borderColor ?? DEFAULT_BORDER_COLOR} onChange={(e) => { setDraft({ ...draft, borderColor: e.target.value }); }} /></label>
                <label><Trans>Dip colour</Trans><input type="color" aria-label={t`Dip colour`} value={draft.dipColor} onChange={(e) => { setDraft({ ...draft, dipColor: e.target.value }); }} /></label>
                <fieldset className="bd-stinger-params" data-testid="stinger-params"><legend><Trans>Stinger</Trans></legend>
                  <label><Trans>Media player</Trans><select aria-label={t`Stinger media player`} value={stingerPlayer ?? ''} onChange={(e) => { setDraft({ ...draft, player: e.target.value }); }}>{players.data?.length ? players.data.map((player) => <option key={player.id} value={player.id}>{player.name}</option>) : <option value="">{players.isError ? t`Media players unavailable` : t`No media players configured`}</option>}</select></label>
                  <label><Trans>Pre-roll</Trans><input type="number" aria-label={t`Stinger pre-roll frames`} min="1" max={MAX_STINGER_FRAMES} value={draft.preRoll} onChange={stepFrames('preRoll')} /></label>
                  <label><Trans>Clip</Trans><input type="number" aria-label={t`Stinger clip frames`} min="1" max={MAX_STINGER_FRAMES} value={draft.clipDuration} onChange={stepFrames('clipDuration')} /></label>
                  <label><Trans>Trigger</Trans><input type="number" aria-label={t`Stinger trigger point frame`} min="1" max={MAX_STINGER_FRAMES} value={draft.triggerPoint} onChange={stepFrames('triggerPoint')} /></label>
                  <label><Trans>Mix</Trans><input type="number" aria-label={t`Stinger mix frames`} min="1" max={MAX_STINGER_FRAMES} value={draft.mixRate} onChange={stepFrames('mixRate')} /></label>
                  {stingReason !== undefined ? <small role="note" data-testid="stinger-reason">{stingReason}</small> : null}
                </fieldset>
                <button type="button" className="bd-apply-transition" disabled={keyReason(kind) !== undefined} title={keyReason(kind)} onClick={() => { select(kind); }}><Trans>Apply to {kindLabel}</Trans></button>
              </fieldset></details>
            </div>
          </div>
        </div>
      </section>
      <details className="bd-desk-status"><summary><Trans>Tally & engine status</Trans></summary><aside className="bd-rail"><section><h2><Trans>Tally legend</Trans></h2><p className="bd-red"><Trans>● Red — PROGRAM</Trans></p><p className="bd-amber"><Trans>● Amber — PREVIEW</Trans></p><p><Trans>○ Dark — neither bus</Trans></p><small><Trans>Tally is separate from signal and output transmission.</Trans></small></section><section><h2><Trans>Alarms & engine health</Trans></h2><div className="bd-alarm-summary" role="region" aria-label={t`Active system alarm summary`}><p><Trans>Active system alarms only</Trans></p>{alarms.isError ? <p><Trans>Alarm summary unavailable</Trans></p> : alarms.isPending ? <p><Trans>Loading alarm summary</Trans></p> : alarms.data.length === 0 ? <p><Trans>No active system alarms reported</Trans></p> : <ul>{alarms.data.slice(0, 3).map((alarm) => <li key={alarm.id} title={`${alarm.severity} · ${alarm.kind}`}><span>{alarm.severity}</span> · {alarm.kind}</li>)}</ul>}</div><Link className="bd-btn" to="/alarms"><Trans>Open alarms</Trans></Link></section><section><p><Trans>Layouts</Trans>: {layouts.isError ? t`Unavailable` : layouts.data?.length ?? '—'} · <Trans>Observed tiles</Trans>: {tilesKnown ? tiles.size : '—'}</p><p><Trans>Tally follows the engine bus IDs; source presence does not prove signal.</Trans></p><p><Trans>USK, DSK and AUX have no supported control contract.</Trans></p><Link className="bd-link48" to="/monitoring"><Trans>Open live monitoring</Trans></Link></section></aside></details>
    </div>
    <Dialog open={confirm !== undefined} onOpenChange={(open) => { if (!open) setConfirm(undefined); }}><DialogContent touchScroll><DialogTitle><Trans>Confirm program change</Trans></DialogTitle><p>{confirm?.action.toUpperCase()} · {name(state.data?.program_source) ?? t`Unknown`} → {name(confirm?.source ?? state.data?.preview_source) ?? t`Unknown`}</p><p><Trans>The program bus changes what viewers see. Acceptance is not completion.</Trans></p><button disabled={disabled} onClick={() => { if (confirm) send(confirm); setConfirm(undefined); }}><Trans>Confirm take</Trans></button><button onClick={() => { setConfirm(undefined); }}><Trans>Cancel</Trans></button></DialogContent></Dialog>
  </section>;
}

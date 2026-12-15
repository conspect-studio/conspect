import { Dialog, DialogContent, DialogTitle, DialogDescription } from '../components/ui/dialog';
import { useCallback, useEffect, useRef, useState } from 'react';
import type { JSX } from 'react';
import { useLingui, Trans } from '@lingui/react/macro';
import { useQuery } from '@tanstack/react-query';
import type { ArtifactRef, LoadThen, MediaPlayer } from '../api/media-playersQueries';
import { useLoadMediaPlayerArtifact, useMediaPlayerLoadOperation } from '../api/media-playersQueries';
import { createApiClient } from '../api/client';
import { newIdempotencyKey, OperationApiError } from '../api/operations';
import {
  MAX_REFRESH_MINUTES,
  MIN_REFRESH_MINUTES,
  useCancelCapture,
  useCaptureCapabilities,
  useCaptureJob,
  useCreateCapture,
  useDeleteFillRefresh,
  useFillRefresh,
  usePutFillRefresh,
} from '../api/web-captureQueries';
import type { CaptureBody } from '../api/web-captureQueries';
import { WINDY_TERMS_VERSION, windyFillId } from '../api/web-capture';
import { WeatherTime, WeatherPicker, LocationSearch } from './WindyWeather';
import { layerOf, productOf, weatherValid } from './windyCatalog';
import './windy-studio.css';
import { WindyStudioMap } from './WindyStudioMap';

const CAP = 600;
const CITIES = [
  { label: 'Sydney, Australia', lat: -33.87, lon: 151.21, zoom: 6 },
  { label: 'London, UK', lat: 51.51, lon: -0.13, zoom: 6 },
  { label: 'New York, USA', lat: 40.71, lon: -74.01, zoom: 6 },
  { label: 'Tokyo, Japan', lat: 35.68, lon: 139.69, zoom: 6 },
] as const;
export interface Draft {
  overlay: string;
  model: string;
  history: number;
  forecast: number;
  lat: number;
  lon: number;
  zoom: number;
  fps: number;
  frames: number;
  capture: 'steps' | 'realtime';
  timing: 'equal' | 'proportional';
  frameMs: number;
  endHoldMs: number;
  maxSteps: number;
  premium: boolean;
}
const INITIAL: Draft = {
  overlay: 'radar',
  model: '',
  history: 60,
  forecast: 0,
  lat: -33.87,
  lon: 151.21,
  zoom: 6,
  fps: 10,
  frames: 60,
  capture: 'steps',
  timing: 'equal',
  frameMs: 200,
  endHoldMs: 1000,
  maxSteps: 12,
  premium: true,
};
interface SavedView {
  draft: Draft;
  width: 1280 | 1920;
}
function savedView(player: string, raw?: string): SavedView {
  const fallback: SavedView = { draft: INITIAL, width: 1920 };
  try {
    const saved: unknown = JSON.parse(raw ?? localStorage.getItem(`conspect.windy.view.${player}`) ?? 'null');
    if (
      !saved ||
      typeof saved !== 'object' ||
      !('width' in saved) ||
      (saved.width !== 1280 && saved.width !== 1920) ||
      !('draft' in saved) ||
      !saved.draft ||
      typeof saved.draft !== 'object'
    )
      return fallback;
    const d = saved.draft;
    if (
      !(
        'lat' in d &&
        typeof d.lat === 'number' &&
        'lon' in d &&
        typeof d.lon === 'number' &&
        'zoom' in d &&
        typeof d.zoom === 'number' &&
        'fps' in d &&
        typeof d.fps === 'number' &&
        'frames' in d &&
        typeof d.frames === 'number' &&
        'maxSteps' in d &&
        typeof d.maxSteps === 'number' &&
        'frameMs' in d &&
        typeof d.frameMs === 'number' &&
        'endHoldMs' in d &&
        typeof d.endHoldMs === 'number' &&
        'premium' in d &&
        typeof d.premium === 'boolean' &&
        'overlay' in d &&
        typeof d.overlay === 'string' &&
        !!layerOf(d.overlay) &&
        layerOf(d.overlay)?.kind !== 'special' &&
        'capture' in d &&
        (d.capture === 'steps' || d.capture === 'realtime') &&
        'timing' in d &&
        (d.timing === 'equal' || d.timing === 'proportional')
      )
    )
      return fallback;
    return {
      width: saved.width,
      draft: {
        lat: d.lat,
        lon: d.lon,
        zoom: d.zoom,
        fps: d.fps,
        frames: d.frames,
        maxSteps: d.maxSteps,
        frameMs: d.frameMs,
        endHoldMs: d.endHoldMs,
        premium: d.premium,
        overlay: d.overlay,
        model: 'model' in d && typeof d.model === 'string' ? d.model : d.overlay === 'wind' ? 'ecmwf' : '',
        history:
          'history' in d && typeof d.history === 'number'
            ? d.history
            : d.overlay === 'radar' && d.capture === 'steps'
              ? 60
              : 0,
        forecast: 'forecast' in d && typeof d.forecast === 'number' ? d.forecast : 0,
        capture: d.capture,
        timing: d.timing,
      },
    };
  } catch {
    return fallback;
  }
}
interface Session {
  name: string;
  value: string;
}
function sessionsFor(id: string): Session[] {
  try {
    const rows: unknown = JSON.parse(localStorage.getItem(`conspect.windy.sessions.${id}`) ?? '[]');
    if (Array.isArray(rows))
      return rows
        .filter(
          (r: unknown): r is Session =>
            !!r &&
            typeof r === 'object' &&
            'name' in r &&
            typeof r.name === 'string' &&
            r.name.length <= 70 &&
            'value' in r &&
            typeof r.value === 'string' &&
            r.value.length < 2000,
        )
        .slice(0, 32);
  } catch {
    /* Storage may be disabled. */
  }
  return [];
}
interface Attempt {
  readonly key: string;
  readonly body: CaptureBody;
}
interface LoadAttempt {
  readonly key: string;
  readonly artifactRef: ArtifactRef;
  readonly then: LoadThen;
  readonly schedule: {
    choice: 'keep' | 'replace' | 'stop';
    minutes: number;
    then: LoadThen;
    capture: CaptureBody;
  };
}
interface PreviewFrame {
  readonly image_base64: string;
  readonly duration_ms: number;
  readonly weather_timestamp_ms?: number;
  readonly radar_timestamp_ms?: number | null;
}
interface Preview {
  readonly model?: string | undefined;
  readonly start?: number | undefined;
  readonly end?: number | undefined;
  readonly future?: number | undefined;
  readonly frames: readonly PreviewFrame[];
  readonly fill_id: string;
  readonly job_id: number;
}
function errorText(error: unknown): string {
  if (error instanceof Error) {
    const detail: unknown = 'detail' in error ? error.detail : undefined;
    return typeof detail === 'string' && detail ? detail : error.message;
  }
  return String(error);
}
function rejected(error: unknown): boolean {
  return (
    error instanceof OperationApiError && error.status !== undefined && error.status >= 400 && error.status < 500
  );
}
const framesAt = (ms: number, fps: number): number => Math.floor((ms * fps + 500) / 1000);
function validatePreview(value: unknown, jobId: number, fillId: string): Preview {
  if (
    !value ||
    typeof value !== 'object' ||
    !('frames' in value) ||
    !Array.isArray(value.frames) ||
    value.frames.length < 1 ||
    value.frames.length > 24 ||
    !value.frames.every(
      (f: unknown) =>
        f &&
        typeof f === 'object' &&
        'image_base64' in f &&
        typeof f.image_base64 === 'string' &&
        /^\/?[A-Za-z0-9+/]*={0,2}$/.test(f.image_base64) &&
        f.image_base64.length > 0 &&
        'duration_ms' in f &&
        typeof f.duration_ms === 'number' &&
        Number.isFinite(f.duration_ms) &&
        f.duration_ms > 0 &&
        f.duration_ms <= 600000,
    )
  )
    throw new Error('The capture preview is unavailable or invalid. Nothing was loaded.');
  if (!('job_id' in value) || value.job_id !== jobId || !('fill_id' in value) || value.fill_id !== fillId)
    throw new Error('The preview identity does not match the staged capture. Nothing was loaded.');
  const frames: PreviewFrame[] = value.frames.map((f: Record<string, unknown>) => ({
    image_base64: String(f.image_base64),
    duration_ms: Number(f.duration_ms),
    ...(typeof f.weather_timestamp_ms === 'number' &&
    Number.isSafeInteger(f.weather_timestamp_ms) &&
    f.weather_timestamp_ms > 0 &&
    f.weather_timestamp_ms <= 8640000000000000
      ? { weather_timestamp_ms: f.weather_timestamp_ms }
      : {}),
    ...(typeof f.radar_timestamp_ms === 'number' ? { radar_timestamp_ms: f.radar_timestamp_ms } : {}),
  }));
  return {
    frames,
    job_id: jobId,
    fill_id: fillId,
    model: 'model' in value && typeof value.model === 'string' ? value.model : undefined,
    start:
      'weather_start_ms' in value && typeof value.weather_start_ms === 'number'
        ? value.weather_start_ms
        : undefined,
    end: 'weather_end_ms' in value && typeof value.weather_end_ms === 'number' ? value.weather_end_ms : undefined,
    future:
      'forecast_steps' in value && typeof value.forecast_steps === 'number' ? value.forecast_steps : undefined,
  };
}
export interface WindyFillDialogProps {
  readonly player: MediaPlayer | null;
  readonly onOpenChange: (open: boolean) => void;
  readonly currentAsset?: string | undefined;
  readonly identityEpoch?: number;
  readonly active?: boolean;
}
/** Inline capture studio. Recording is never loaded or scheduled until a separate confirmation. */
export function WindyFillDialog({
  player,
  currentAsset,
  identityEpoch,
  active = true,
}: WindyFillDialogProps): JSX.Element {
  const { t } = useLingui();
  const [initial] = useState(() => savedView(player?.id ?? ''));
  const [draft, setDraft] = useState<Draft>(initial.draft);
  const [saved, setSaved] = useState<string>();
  const [sessions, setSessions] = useState(() => sessionsFor(player?.id ?? ''));
  const [sessionName, setSessionName] = useState('');
  const [sessionDialog, setSessionDialog] = useState(false);
  const [editing, setEditing] = useState<string>();
  const [deleteName, setDeleteName] = useState<string>();
  const [sessionMessage, setSessionMessage] = useState<string>();
  const schedulePanel = useRef<HTMLElement>(null);
  const monitor = useRef<HTMLElement>(null);
  const [saveError, setSaveError] = useState(false);
  const [confirmSchedule, setConfirmSchedule] = useState(false);
  const [savedSchedule, setSavedSchedule] = useState<string>();
  const [directError, setDirectError] = useState<string>();
  const [terms, setTerms] = useState(false);
  const [custom, setCustom] = useState(false);
  // The identity epoch is deliberately not a persistent key. Never restore a
  // job without its immutable capture request and authenticated session.
  const [jobId, setJobId] = useState<number>();
  const [showMap, setShowMap] = useState(false);
  const [width, setWidth] = useState<1280 | 1920>(initial.width);
  const [attempt, setAttempt] = useState<Attempt>();
  const [loadAttempt, setLoadAttempt] = useState<LoadAttempt>();
  const [operation, setOperation] = useState<number>();
  const [loadError, setLoadError] = useState<string>();
  const [confirmation, setConfirmation] = useState<'cue' | 'resume'>();
  const [scheduleChoice, setScheduleChoice] = useState<'keep' | 'replace' | 'stop'>('keep');
  const [minutes, setMinutes] = useState(5);
  const [scheduleError, setScheduleError] = useState<string>();
  const [scheduleThen, setScheduleThen] = useState<LoadThen>();
  const [frame, setFrame] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [scheduleDone, setScheduleDone] = useState(false);
  const [cancelError, setCancelError] = useState<string>();
  const [stagedDraft, setStagedDraft] = useState<string>();
  const [reviewedJob, setReviewedJob] = useState<number>();
  const caps = useCaptureCapabilities();
  const create = useCreateCapture();
  const cancel = useCancelCapture();
  const load = useLoadMediaPlayerArtifact();
  const put = usePutFillRefresh({ identityEpoch });
  const remove = useDeleteFillRefresh({ identityEpoch });
  const job = useCaptureJob(jobId, { identityEpoch });
  const loadOp = useMediaPlayerLoadOperation(player?.id, operation);
  const refresh = useFillRefresh(player && active ? windyFillId(player.id) : undefined, { identityEpoch });
  const status = job.data?.state;
  const staged = status === 'succeeded' && !!job.data?.artifact_id && jobId !== undefined;
  const preview = useQuery({
    queryKey: ['windy-capture-preview', identityEpoch, player?.id, jobId],
    enabled: staged && active,
    gcTime: 0,
    queryFn: async (): Promise<Preview> => {
      if (jobId === undefined) throw new Error('Missing capture job');
      const result = await createApiClient().GET('/api/v1/media/captures/{id}/preview', {
        params: { path: { id: jobId } },
      });
      if (result.error) throw new Error(errorText(result.error));
      return validatePreview(result.data, jobId, windyFillId(player?.id ?? ''));
    },
    retry: false,
  });
  const frames = preview.data?.frames;
  const focusedJob = useRef<number | undefined>(undefined);
  useEffect(() => {
    if (active && jobId !== undefined && frames?.length && focusedJob.current !== jobId) {
      focusedJob.current = jobId;
      if (typeof monitor.current?.scrollIntoView === 'function')
        monitor.current.scrollIntoView({ block: 'nearest' });
    }
  }, [active, jobId, frames]);
  const intervalRef = useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  useEffect(() => {
    if (!active || !playing || !frames?.length) return;
    intervalRef.current = setTimeout(() => {
      setFrame((index) => (index + 1) % frames.length);
    }, frames[frame]?.duration_ms ?? 200);
    return () => {
      clearTimeout(intervalRef.current);
    };
  }, [active, playing, frames, frame]);
  const scheduleStarted = useRef<string | undefined>(undefined);
  const applySchedule = useCallback(
    (intent: LoadAttempt['schedule']): void => {
      if (intent.choice === 'keep') return;
      const callbacks = {
        onSuccess: () => {
          setScheduleDone(true);
          setScheduleError(undefined);
        },
        onError: (error: unknown) => {
          setScheduleError(errorText(error));
        },
      };
      if (intent.choice === 'stop') remove.mutate({ fillId: intent.capture.fill_id }, callbacks);
      else
        put.mutate(
          {
            fillId: intent.capture.fill_id,
            body: { minutes: intent.minutes, then: intent.then, capture: intent.capture, start_now: false },
          },
          callbacks,
        );
    },
    [put, remove],
  );
  useEffect(() => {
    if (
      !loadAttempt ||
      loadOp.data?.state !== 'completed' ||
      loadOp.data.operation !== operation ||
      scheduleStarted.current === loadAttempt.key
    )
      return;
    scheduleStarted.current = loadAttempt.key;
    applySchedule(loadAttempt.schedule);
  }, [loadAttempt, loadOp.data, operation, applySchedule]);
  if (!player) return <></>;
  const playerId = player.id;
  const steps = draft.capture === 'steps';
  const kind = layerOf(draft.overlay)?.kind;
  const total = layerOf(attempt?.body.view.overlay ?? '')?.kind === 'accumulation';
  const weatherStamp = frames?.[frame]?.weather_timestamp_ms ?? frames?.[frame]?.radar_timestamp_ms;
  const utc = (n: number) =>
    Number.isSafeInteger(n) && n > 0 && n <= 8640000000000000
      ? new Date(n).toISOString().slice(0, 16).replace('T', ' ') + ' UTC'
      : '—';
  const nominal = steps
    ? draft.maxSteps * Math.max(1, framesAt(draft.frameMs, draft.fps)) + framesAt(draft.endHoldMs, draft.fps)
    : draft.frames;
  const capExceeded = nominal > CAP;
  const needsPremium =
    kind === 'observed' &&
    draft.history > (draft.overlay === 'satellite' ? 0 : 60) &&
    !(draft.premium && caps.data?.premium_available);
  const invalid =
    !weatherValid(draft) ||
    !Number.isInteger(draft.fps) ||
    draft.fps < 1 ||
    draft.fps > 30 ||
    !Number.isFinite(draft.lat) ||
    draft.lat < -85 ||
    draft.lat > 85 ||
    !Number.isFinite(draft.lon) ||
    draft.lon < -180 ||
    draft.lon > 180 ||
    !Number.isInteger(draft.zoom) ||
    draft.zoom < 1 ||
    draft.zoom > 18 ||
    (!steps && (!Number.isInteger(draft.frames) || draft.frames < 2 || draft.frames > 600)) ||
    (steps &&
      (!Number.isInteger(draft.frameMs) ||
        draft.frameMs < 100 ||
        draft.frameMs > 5000 ||
        !Number.isInteger(draft.endHoldMs) ||
        draft.endHoldMs < 0 ||
        draft.endHoldMs > 10000 ||
        !Number.isInteger(draft.maxSteps) ||
        draft.maxSteps < 2 ||
        draft.maxSteps > 48)) ||
    capExceeded;
  const available = caps.data?.capture_available === true;
  const running =
    jobId !== undefined &&
    !job.isError &&
    status !== 'succeeded' &&
    status !== 'failed' &&
    status !== 'cancelled' &&
    status !== 'uncertain';
  const canCapture =
    active &&
    available &&
    terms &&
    !invalid &&
    !needsPremium &&
    !running &&
    !scheduleError &&
    !(operation !== undefined && (!loadOp.data || loadOp.data.state === 'pending')) &&
    !create.isPending &&
    !load.isPending &&
    !put.isPending &&
    !remove.isPending;
  const activeSchedule = refresh.data ?? null;
  const frozen = attempt?.body;
  const captureBody = (): CaptureBody => ({
    fill_id: windyFillId(playerId),
    target_player: playerId,
    terms: { accepted: true, version: WINDY_TERMS_VERSION },
    view: {
      lat: draft.lat,
      lon: draft.lon,
      zoom: draft.zoom,
      overlay: draft.overlay,
      ...(kind === 'observed' ? {} : { model: draft.model }),
      history_minutes: draft.history,
      forecast_minutes: draft.forecast,
      width,
      height: width === 1920 ? 1080 : 720,
      fps: draft.fps,
      frames: draft.frames,
      public: !(draft.premium && caps.data?.premium_available),
      capture: steps ? 'steps' : 'realtime',
      ...(steps
        ? {
            timing: draft.timing,
            frame_ms: draft.frameMs,
            end_hold_ms: draft.endHoldMs,
            max_steps: draft.maxSteps,
          }
        : {}),
    },
  });
  const sendCapture = (next: Attempt): void => {
    create.mutate(
      { body: next.body, idempotencyKey: next.key },
      {
        onSuccess: (result) => {
          setJobId(result.job_id);
        },
      },
    );
  };
  const newCapture = (): void => {
    if (!canCapture) return;
    const next = { key: newIdempotencyKey(), body: captureBody() };
    setAttempt(next);
    setStagedDraft(JSON.stringify({ draft, width }));
    setJobId(undefined);
    setReviewedJob(undefined);
    setPlaying(false);
    setFrame(0);
    setShowMap(false);
    setLoadAttempt(undefined);
    setOperation(undefined);
    setLoadError(undefined);
    setLoaded(false);
    setScheduleDone(false);
    setScheduleError(undefined);
    setConfirmation(undefined);
    sendCapture(next);
  };
  const sendLoad = (next: LoadAttempt): void => {
    load.mutate(
      { id: playerId, artifactRef: next.artifactRef, then: next.then, idempotencyKey: next.key },
      {
        onSuccess: (result) => {
          setLoaded(true);
          setLoadError(undefined);
          if ('operation' in result) setOperation(result.operation);
        },
        onError: (error) => {
          setLoadError(errorText(error));
        },
      },
    );
  };
  const confirmLoad = (): void => {
    if (
      !frozen ||
      !confirmation ||
      !reviewReady ||
      !terms ||
      load.isPending ||
      loaded ||
      !job.data?.artifact_id ||
      !scheduleValid
    )
      return;
    const next: LoadAttempt = {
      key: newIdempotencyKey(),
      artifactRef: { captureJobId: jobId, artifactId: job.data.artifact_id },
      then: confirmation,
      schedule: {
        choice: scheduleChoice,
        minutes,
        then: scheduleThen ?? activeSchedule?.then ?? 'cue',
        capture: frozen,
      },
    };
    setLoadAttempt(next);
    setConfirmation(undefined);
    sendLoad(next);
  };
  const field = (
    id: string,
    label: string,
    value: number,
    min: number,
    max: number,
    step: number,
    change: (v: number) => void,
    capField = false,
  ) => (
    <label className="grid min-w-0 gap-1 text-xs text-[#b7c8dc]" htmlFor={id}>
      {label}
      <input
        id={id}
        type="number"
        min={min}
        max={max}
        step={step}
        value={value}
        aria-invalid={capField && capExceeded ? true : undefined}
        aria-describedby={capField && capExceeded ? 'windy-frame-cap-error' : undefined}
        onChange={(e) => {
          change(Number(e.target.value));
        }}
        className="w-full min-w-0 rounded border border-[#344255] bg-[#0c141f] px-2 py-2 font-mono text-sm text-[#e7f0ff]"
      />
    </label>
  );
  const button =
    'min-h-11 rounded-md border border-[#344255] bg-[#192230] px-3 py-2 text-sm font-semibold text-[#f4f7fb] disabled:opacity-50';
  const chosen = `${button} border-[#68bef5] bg-[#133852] text-[#a4dbff]`;
  const scheduleValid =
    (activeSchedule?.source !== 'config' || scheduleChoice === 'keep') &&
    (scheduleChoice !== 'stop' || activeSchedule?.source === 'api') &&
    (scheduleChoice !== 'replace' ||
      (Number.isInteger(minutes) && minutes >= MIN_REFRESH_MINUTES && minutes <= MAX_REFRESH_MINUTES));
  const draftChanged = stagedDraft !== undefined && stagedDraft !== JSON.stringify({ draft, width });
  const reviewReady =
    active &&
    staged &&
    reviewedJob === jobId &&
    !!frames?.length &&
    !showMap &&
    !draftChanged &&
    !refresh.isError &&
    !refresh.isPending &&
    !activeSchedule?.in_flight &&
    !preview.isError &&
    !put.isPending &&
    !remove.isPending &&
    !confirmSchedule &&
    !loadAttempt;
  const signature = JSON.stringify({ draft, width });
  const persist = (rows: Session[]): boolean => {
    try {
      localStorage.setItem(`conspect.windy.sessions.${playerId}`, JSON.stringify(rows));
      setSessions(rows);
      setSaveError(false);
      return true;
    } catch {
      setSaveError(true);
      return false;
    }
  };
  const saveSession = () => {
    const name = sessionName.trim();
    if (!name || invalid) return;
    if (sessions.some((r) => r.name === name && r.name !== editing)) {
      setSessionMessage(t`Name already in use. Choose another name or open that session.`);
      return;
    }
    const rows = [{ name, value: signature }, ...sessions.filter((r) => r.name !== editing)];
    if (rows.length > 32) {
      setSessionMessage(t`32 sessions saved. Delete a session to create another.`);
      return;
    }
    if (persist(rows)) {
      setEditing(name);
      setSessionName(name);
      setSessionMessage(t`Saved ${name} in this browser. Schedule unchanged.`);
    }
  };
  const scheduleShortcut = () => {
    setScheduleChoice('replace');
    if (activeSchedule) setMinutes(activeSchedule.minutes);
    if (typeof schedulePanel.current?.scrollIntoView === 'function')
      schedulePanel.current.scrollIntoView({ block: 'center' });
  };
  const weatherSummary =
    kind === 'observed'
      ? t`${draft.history} min history · ${draft.forecast} min prediction`
      : kind === 'accumulation'
        ? t`${draft.forecast / 60} h total`
        : draft.forecast
          ? t`${draft.forecast / 60} h forecast`
          : t`Current conditions`;
  const scheduleSignature = JSON.stringify({ signature, minutes, scheduleThen });
  const canSaveSchedule =
    active &&
    terms &&
    available &&
    !invalid &&
    !needsPremium &&
    !refresh.isPending &&
    !refresh.isError &&
    !activeSchedule?.in_flight &&
    activeSchedule?.source !== 'config' &&
    scheduleValid &&
    scheduleChoice === 'replace' &&
    !loadAttempt &&
    !put.isPending &&
    !remove.isPending &&
    !confirmation;
  const saveScheduledView = (): void => {
    if (!canSaveSchedule || !confirmSchedule) return;
    setConfirmSchedule(false);
    setDirectError(undefined);
    setSavedSchedule(undefined);
    put.mutate(
      {
        fillId: windyFillId(playerId),
        body: {
          capture: captureBody(),
          minutes,
          then: scheduleThen ?? activeSchedule?.then ?? 'cue',
          start_now: false,
        },
      },
      {
        onSuccess: () => {
          setSavedSchedule(scheduleSignature);
          setScheduleChoice('keep');
        },
        onError: (error) => {
          setDirectError(errorText(error));
        },
      },
    );
  };
  const blockedId = `windy-delivery-${playerId}`;
  const failureReason = (code: string | undefined): string => {
    switch (code) {
      case 'windy_map_unavailable':
        return t`The Windy map did not finish loading. Check the selected layer and map coverage, then retry.`;
      case 'windy_tiles_pending':
      case 'windy_frame_changed':
      case 'windy_frame_timeout':
      case 'timeout':
        return t`The weather frame did not settle in time. Try a smaller capture or fewer steps.`;
      case 'windy_timeline_unavailable':
      case 'windy_range_unavailable':
        return t`Windy has no usable frames for that time range. Check the layer, model and interval.`;
      case 'windy_login_incomplete':
      case 'windy_login_rejected':
      case 'windy_premium_required':
      case 'windy_premium_lost':
        return t`Windy Premium could not be verified. Check the Windy account in Settings.`;
      case 'windy_static':
        return t`Windy returned fewer than two distinct frames. Choose a longer time range.`;
      case 'windy_gl_unavailable':
        return t`The capture browser could not render the weather layer. Check WebGL on the server.`;
      case 'windy_controls_visible':
        return t`Windy controls were visible in the frame. The clip was rejected.`;
      default:
        return code ?? t`Capture failed. Check the Windy account and map settings, then capture a new preview.`;
    }
  };
  const reason = needsPremium
    ? t`Enable Premium or select a shorter history before capturing.`
    : job.data?.failure === 'storage_full'
      ? t`Capture storage is full. No clip was loaded. Free capture space or ask an administrator, then capture a new preview.`
      : status === 'failed'
        ? failureReason(job.data?.failure ?? undefined)
        : status === 'uncertain'
          ? t`The capture result is unknown. Check job status before trying again.`
          : job.isError
            ? t`Recheck the capture job before sending to VT.`
            : running || create.isPending
              ? t`Wait for the preview to finish.`
              : load.isPending
                ? t`Submitting the load…`
                : loaded
                  ? t`This preview has already been submitted. Check the load result below.`
                  : loadError
                    ? t`Check the load error below. Retry the same load if needed.`
                    : !terms
                      ? t`Accept the Windy terms, then capture and review a preview.`
                      : !staged
                        ? t`Select Capture new preview before sending to VT.`
                        : draftChanged
                          ? t`Settings changed. Capture a new preview before sending to VT.`
                          : showMap
                            ? t`Show captured footage to review this clip.`
                            : preview.isError
                              ? t`Retry preview or capture again. No clip was loaded.`
                              : !frames?.length
                                ? t`Waiting for captured frames…`
                                : reviewedJob !== jobId
                                  ? t`Check the loop and select “Review these captured frames” under the preview to enable loading.`
                                  : put.isPending
                                    ? t`Wait for the schedule update.`
                                    : undefined;
  return (
    <div
      className="grid items-start gap-4 text-[#f4f7fb] lg:grid-cols-[minmax(0,2.17fr)_minmax(310px,1fr)]"
      data-testid="windy-capture-studio"
    >
      <nav className="wx-session-bar">
        {activeSchedule?.last_error && (
          <p role="alert" className="vt-warning w-full">
            <Trans>Last refresh failed. The previous clip may be stale.</Trans> {player.name} · {t`Last success`}:{' '}
            {activeSchedule.last_success_at?.replace('T', ' ').replace('Z', ' UTC') ?? '—'} ·{' '}
            {failureReason(activeSchedule.last_error.replace(/^capture failed: /, ''))} ×
            {activeSchedule.consecutive_failures}
          </p>
        )}
        <input
          maxLength={70}
          value={sessionName}
          placeholder={t`Name this session`}
          aria-label={t`Session name`}
          onChange={(e) => {
            setSessionName(e.target.value);
            setSessionMessage(undefined);
          }}
        />
        <button
          type="button"
          className={button}
          onClick={() => {
            setSessionDialog(true);
          }}
        >
          <Trans>Saved sessions</Trans> ({sessions.length})
        </button>
        <button
          type="button"
          className={button}
          onClick={() => {
            setEditing(undefined);
            setSessionName((sessionName || player.name).slice(0, 60) + t` copy`);
            setSessionMessage(t`Choose a name and save your copy.`);
          }}
        >
          <Trans>Duplicate</Trans>
        </button>
        <button className={chosen} type="button" disabled={invalid || !sessionName.trim()} onClick={saveSession}>
          <Trans>Save session</Trans>
        </button>
        <button
          type="button"
          className={button}
          onClick={scheduleShortcut}
          disabled={!!loadAttempt || refresh.isPending || refresh.isError || activeSchedule?.source === 'config'}
        >
          {activeSchedule ? t`Update schedule…` : t`Set up schedule…`}
        </button>
        <small role="status">
          {saveError
            ? t`Browser storage unavailable.`
            : (sessionMessage ?? t`Sessions are saved in this browser only. Update the schedule separately.`)}
        </small>
      </nav>
      <Dialog open={sessionDialog} onOpenChange={setSessionDialog}>
        <DialogContent className="windy-confirm wx-sessions">
          <DialogTitle>
            <Trans>Saved sessions</Trans> · {player.name}
          </DialogTitle>
          <DialogDescription>
            <Trans>
              This browser only. Open a session to edit or rename it. Opening does not affect VT playback or its
              schedule.
            </Trans>
          </DialogDescription>
          {!sessions.length && (
            <p>
              <Trans>No saved sessions yet. Name your view and choose Save session.</Trans>
            </p>
          )}
          {sessions.map((r) => {
            const v = savedView(playerId, r.value);
            return (
              <div key={r.name}>
                <button
                  type="button"
                  className={button}
                  onClick={() => {
                    setDraft(v.draft);
                    setWidth(v.width);
                    setSessionName(r.name);
                    setEditing(r.name);
                    setSessionDialog(false);
                    setSessionMessage(undefined);
                    setShowMap(true);
                    setPlaying(false);
                    setReviewedJob(undefined);
                  }}
                >
                  {r.name} · {layerOf(v.draft.overlay)?.name} · {v.draft.lat}, {v.draft.lon}
                </button>
                <button
                  className={button}
                  type="button"
                  onClick={() => {
                    if (deleteName !== r.name) setDeleteName(r.name);
                    else if (persist(sessions.filter((x) => x.name !== r.name))) {
                      if (editing === r.name) setEditing(undefined);
                      setDeleteName(undefined);
                      setSessionMessage(undefined);
                    }
                  }}
                >
                  {deleteName === r.name ? t`Confirm delete` : t`Delete…`}
                </button>
              </div>
            );
          })}
        </DialogContent>
      </Dialog>
      <section
        ref={monitor}
        className="wx-monitor min-w-0 overflow-hidden rounded-lg border border-[#2b3747] bg-[#101722] "
      >
        <div className="flex flex-wrap items-center justify-between gap-2 bg-[#141e2d] px-4 py-2">
          <h2 className="text-lg font-bold">
            {frames?.length && !showMap ? t`Captured preview` : t`Map framing`} · {player.name}
          </h2>
          <span className="text-xs text-[#abb8cb]">
            {width} × {width === 1920 ? 1080 : 720}
          </span>
        </div>
        <div className="p-4">
          <div className="mx-auto w-full max-w-[min(100%,78vh)]">
            {frames?.length && !showMap ? (
              <img
                className="aspect-video w-full object-contain"
                src={`data:image/jpeg;base64,${frames[frame]?.image_base64 ?? ''}`}
                alt={t`Captured Windy frame`}
              />
            ) : (
              active && (
                <WindyStudioMap
                  width={width}
                  lat={draft.lat}
                  lon={draft.lon}
                  zoom={draft.zoom}
                  onChange={(lat, lon, zoom) => {
                    setDraft((d) => ({ ...d, lat, lon, zoom }));
                  }}
                />
              )
            )}
          </div>
          {frames?.length && !showMap && (
            <div className="wx-summary">
              <strong>
                {layerOf(frozen?.view.overlay ?? '')?.name} ·{' '}
                {productOf(preview.data?.model ?? '')?.name ?? preview.data?.model ?? t`Windy`}
              </strong>
              <p>
                {total ? t`Accumulated total` : t`Weather range`} ·{' '}
                {preview.data?.start ? utc(preview.data.start) : '—'} →{' '}
                {preview.data?.end ? utc(preview.data.end) : '—'}
              </p>
              {!total && weatherStamp ? (
                <p>
                  {t`Frame valid`} · {utc(weatherStamp)} ·{' '}
                  {frozen?.view.overlay === 'radar' || frozen?.view.overlay === 'satellite'
                    ? t`Prediction frames: ${preview.data?.future ?? 0}`
                    : t`Model forecast`}
                </p>
              ) : null}
            </div>
          )}
          {frames?.length && !showMap && reviewedJob !== jobId && (
            <button
              type="button"
              className="mt-2 rounded border border-[#8cd4ff] bg-[#133852] px-3 py-2 text-sm"
              onClick={() => {
                setReviewedJob(jobId);
                if (typeof schedulePanel.current?.scrollIntoView === 'function')
                  schedulePanel.current.scrollIntoView({ block: 'nearest' });
              }}
            >
              <Trans>Review these captured frames</Trans>
            </button>
          )}
          {frames?.length && (
            <button
              type="button"
              className="mt-2 ms-2 rounded border border-[#344255] px-3 py-2 text-sm"
              onClick={() => {
                setShowMap((v) => !v);
                setPlaying(false);
              }}
            >
              {showMap ? t`Show captured footage` : t`Reframe on geographic map`}
            </button>
          )}
          {frames?.length && !showMap && total ? (
            <p>
              <Trans>One accumulated total. This recording holds the same weather interval.</Trans>
            </p>
          ) : frames?.length && !showMap ? (
            <div className="mt-3 grid gap-2">
              <div className="flex items-center justify-between">
                <strong>
                  <Trans>Review loop</Trans>
                </strong>
                <span className="font-mono text-xs text-[#abb8cb]">{weatherStamp ? utc(weatherStamp) : ''}</span>
              </div>
              <div className="flex overflow-x-auto">
                {frames.map((f, index) => (
                  <button
                    key={index}
                    type="button"
                    aria-label={t`View frame ${index + 1}`}
                    aria-current={frame === index ? 'true' : undefined}
                    onClick={() => {
                      setPlaying(false);
                      setFrame(index);
                    }}
                    className="min-w-12 flex-1 border-2 border-transparent aria-[current=true]:border-[#8cd4ff]"
                  >
                    <img
                      src={`data:image/jpeg;base64,${f.image_base64}`}
                      alt=""
                      className="aspect-video w-full object-cover"
                    />
                  </button>
                ))}
              </div>
              <input
                type="range"
                aria-label={t`Preview frame`}
                min={0}
                max={frames.length - 1}
                value={frame}
                onChange={(e) => {
                  setPlaying(false);
                  setFrame(Number(e.target.value));
                }}
                className="w-full accent-sky-300"
              />
              <div className="flex items-center gap-3">
                <button
                  className={button}
                  type="button"
                  onClick={() => {
                    setPlaying((p) => !p);
                  }}
                >
                  {playing ? t`Pause preview` : t`Play preview`}
                </button>
                <span className="font-mono text-sm">
                  {frame + 1} / {frames.length}
                </span>
                <span className="ml-auto font-mono text-sm">
                  {(frames.reduce((sum, f) => sum + f.duration_ms, 0) / 1000).toFixed(3)} s
                </span>
              </div>
              <p className="text-xs text-[#abb8cb]">
                <Trans>Preview plays here only. {player.name} continues to play its current clip.</Trans>
              </p>
            </div>
          ) : (
            <p className="mt-3 text-sm text-[#abb8cb]">
              <Trans>
                Geographic framing map only — not Windy footage. Capture a preview to review actual frames before
                loading.
              </Trans>
            </p>
          )}
          {draftChanged && (
            <p role="alert" className="mt-2 text-amber-300">
              <Trans>Framing or capture settings changed since this preview. Capture again before loading.</Trans>
            </p>
          )}
          {preview.isError && (
            <p role="alert" className="mt-2 text-amber-300">
              {errorText(preview.error)}{' '}
              <button type="button" className="underline" onClick={() => void preview.refetch()}>
                <Trans>Retry preview</Trans>
              </button>
            </p>
          )}
          <div className="wx-draft">
            {' '}
            <button
              type="button"
              className={chosen}
              disabled={invalid}
              onClick={() => {
                try {
                  localStorage.setItem(`conspect.windy.view.${playerId}`, signature);
                  setSaved(signature);
                  setSaveError(false);
                } catch {
                  setSaveError(true);
                }
              }}
            >
              <Trans>Save local draft</Trans>
            </button>
            <p className="text-sm">
              {saveError
                ? t`Browser storage unavailable. Draft not saved.`
                : saved === signature
                  ? t`Draft saved for ${player.name} in this browser.`
                  : t`This browser only. Does not change playback or the schedule.`}
            </p>
          </div>
        </div>
      </section>
      <aside className="min-w-0 overflow-hidden rounded-lg border border-[#2b3747] bg-[#121b28]">
        <section className="grid gap-3 p-4">
          <div className="flex justify-between">
            <h2 className="text-lg font-bold">
              <Trans>Weather layer</Trans>
            </h2>
            <span className="rounded bg-[#153e58] px-2 py-1 text-xs font-bold text-[#8addff]">
              {caps.data?.premium_available && draft.premium ? t`PREMIUM` : t`PUBLIC`}
            </span>
          </div>
          <WeatherPicker
            draft={draft}
            onChange={(next) => {
              setDraft(
                next.overlay === 'satellite' && !(next.premium && caps.data?.premium_available)
                  ? { ...next, history: 0, forecast: 0, capture: 'realtime' }
                  : next,
              );
            }}
          />
          <LocationSearch
            choose={(lat, lon) => {
              setDraft((d) => ({ ...d, lat, lon }));
            }}
          />
          <details className="wx-framing">
            <summary>
              {CITIES.find((c) => c.lat === draft.lat && c.lon === draft.lon)?.label ??
                `${String(draft.lat)}, ${String(draft.lon)}`}{' '}
              · {t`Zoom ${draft.zoom}`} · {width} × {width === 1920 ? 1080 : 720}
            </summary>
            <label className="sr-only" htmlFor="windy-city">
              <Trans>City preset</Trans>
            </label>
            <select
              id="windy-city"
              className={`${button} w-full text-left`}
              value={CITIES.find((c) => c.lat === draft.lat && c.lon === draft.lon)?.label ?? ''}
              onChange={(e) => {
                const city = CITIES.find((c) => c.label === e.target.value);
                if (city) setDraft((d) => ({ ...d, lat: city.lat, lon: city.lon, zoom: city.zoom }));
              }}
            >
              <option value="">{t`Custom location`}</option>
              {CITIES.map((c) => (
                <option key={c.label} value={c.label}>
                  {c.label}
                </option>
              ))}
            </select>
            <div className="grid grid-cols-[1fr_1fr_.65fr] gap-2">
              {field('windy-lat', t`Latitude`, draft.lat, -85, 85, 0.01, (lat) => {
                setDraft((d) => ({ ...d, lat }));
              })}
              {field('windy-lon', t`Longitude`, draft.lon, -180, 180, 0.01, (lon) => {
                setDraft((d) => ({ ...d, lon }));
              })}
              {field('windy-zoom', t`Zoom`, draft.zoom, 1, 18, 1, (zoom) => {
                setDraft((d) => ({ ...d, zoom }));
              })}
            </div>
            <label className="text-sm">
              <Trans>Capture size</Trans>
              <select
                className={`${button} mt-1 w-full`}
                value={width}
                onChange={(e) => {
                  setWidth(e.target.value === '1280' ? 1280 : 1920);
                }}
              >
                <option value={1920}>1920 × 1080</option>
                <option value={1280}>1280 × 720</option>
              </select>
            </label>
            <p className="text-xs text-[#abb8cb]">
              <Trans>
                Drag the map or use keyboard arrows and zoom controls to reframe. Capture again to check the new
                area. The dashed inset marks safe label framing; the entire 16:9 map is captured.
              </Trans>
            </p>
          </details>
          {caps.data?.premium_available ? (
            <label className="text-sm">
              <input
                type="checkbox"
                checked={draft.premium}
                onChange={(e) => {
                  setDraft((d) => ({ ...d, premium: e.target.checked }));
                }}
              />{' '}
              <Trans>Use Premium authenticated capture</Trans>
            </label>
          ) : (
            <p className="text-xs text-[#abb8cb]">
              <Trans>Premium is not configured; public capture will be used.</Trans>
            </p>
          )}
        </section>
        <section className="grid gap-3 border-t border-[#303b4d] p-4">
          <WeatherTime draft={draft} onChange={setDraft} />
          {needsPremium ? (
            <p className="vt-warning" role="alert">
              {draft.overlay === 'satellite' ? (
                t`Satellite history requires Premium. Turn History off to capture the current image or a nowcast.`
              ) : (
                <Trans>History beyond 1 hour needs Windy Premium. Enable Premium or choose 1 hour or less.</Trans>
              )}
            </p>
          ) : kind === 'observed' && !(draft.premium && caps.data?.premium_available) ? (
            <p className="text-xs">
              <Trans>Public history excludes Premium-only frames. The actual range is shown after capture.</Trans>
            </p>
          ) : null}
          <h3 className="font-bold">{steps ? t`Loop playback` : t`Recording length`}</h3>
          {steps ? (
            <>
              <div className="grid grid-cols-3 gap-2">
                {[100, 200, 600].map((ms) => (
                  <button
                    type="button"
                    key={ms}
                    aria-pressed={draft.frameMs === ms}
                    className={draft.frameMs === ms ? chosen : button}
                    onClick={() => {
                      setDraft((d) => ({ ...d, frameMs: ms, fps: Math.max(10, d.fps) }));
                    }}
                  >
                    {ms} ms
                  </button>
                ))}
              </div>
              <div className="flex justify-between text-sm">
                <span>
                  {frames?.length && !draftChanged ? (
                    <Trans>
                      Captured loop · {(frames.reduce((sum, f) => sum + f.duration_ms, 0) / 1000).toFixed(3)} s
                    </Trans>
                  ) : (
                    <>
                      {t`Estimate at`} {draft.maxSteps} {t`steps`} · {draft.endHoldMs / 1000} s {t`hold`} ·{' '}
                      {(nominal / draft.fps).toFixed(2)} s {t`per loop`}
                    </>
                  )}
                </span>
                <button
                  type="button"
                  aria-expanded={custom}
                  className="text-[#8cd4ff]"
                  onClick={() => {
                    setCustom((v) => !v);
                  }}
                >
                  <Trans>Custom timing</Trans> ▾
                </button>
              </div>
            </>
          ) : (
            <p className="text-sm text-[#abb8cb]">{t`Hold on VT: ${(draft.frames / draft.fps).toFixed(1)} s`}</p>
          )}
          {(custom || !steps || invalid) && (
            <div className="grid gap-2 rounded border border-[#344255] p-2">
              <div className="grid grid-cols-2 gap-2">
                {field(
                  'windy-fps',
                  t`FPS`,
                  draft.fps,
                  1,
                  30,
                  1,
                  (fps) => {
                    setDraft((d) => ({ ...d, fps }));
                  },
                  true,
                )}
                {!steps &&
                  field('windy-frames', t`Frames`, draft.frames, 2, 600, 1, (framesValue) => {
                    setDraft((d) => ({ ...d, frames: framesValue }));
                  })}
              </div>
              {steps && (
                <>
                  <label className="text-sm">
                    <Trans>Capture mode</Trans>
                    <select
                      className={`${button} mt-1 w-full`}
                      value={draft.capture}
                      onChange={(e) => {
                        if (e.target.value === 'realtime')
                          setDraft((d) => ({ ...d, capture: 'realtime', history: 0, forecast: 0 }));
                      }}
                    >
                      <option value="steps">{t`Weather frames`}</option>
                      <option value="realtime">{t`Realtime`}</option>
                    </select>
                  </label>
                  <label className="text-sm">
                    <Trans>Step timing</Trans>
                    <select
                      className={`${button} mt-1 w-full`}
                      value={draft.timing}
                      onChange={(e) => {
                        setDraft((d) => ({
                          ...d,
                          timing: e.target.value === 'proportional' ? 'proportional' : 'equal',
                        }));
                      }}
                    >
                      <option value="equal">{t`Equal`}</option>
                      <option value="proportional">{t`Proportional to weather time`}</option>
                    </select>
                  </label>
                  <div className="grid grid-cols-3 gap-2">
                    {field(
                      'windy-frame-ms',
                      t`Frame duration (ms)`,
                      draft.frameMs,
                      100,
                      5000,
                      1,
                      (frameMs) => {
                        setDraft((d) => ({ ...d, frameMs }));
                      },
                      true,
                    )}
                    {field(
                      'windy-end-hold-ms',
                      t`End hold (ms)`,
                      draft.endHoldMs,
                      0,
                      10000,
                      1,
                      (endHoldMs) => {
                        setDraft((d) => ({ ...d, endHoldMs }));
                      },
                      true,
                    )}
                    {field(
                      'windy-max-steps',
                      t`Max steps`,
                      draft.maxSteps,
                      2,
                      48,
                      1,
                      (maxSteps) => {
                        setDraft((d) => ({ ...d, maxSteps }));
                      },
                      true,
                    )}
                  </div>
                </>
              )}
              {!steps && kind === 'observed' && (
                <button
                  type="button"
                  className={button}
                  onClick={() => {
                    setDraft((d) => ({ ...d, capture: 'steps', history: 60, forecast: 0 }));
                  }}
                >
                  <Trans>Use weather frames instead</Trans>
                </button>
              )}
            </div>
          )}
          {capExceeded && (
            <p role="alert" id="windy-frame-cap-error" className="text-amber-300">
              <Trans>Nominal total frames: {nominal} — above the server's cap of 600.</Trans>
            </p>
          )}
          {invalid && !capExceeded && (
            <p role="alert" className="text-amber-300">
              <Trans>Enter valid coordinates, zoom and bounded timing before capturing.</Trans>
            </p>
          )}
          <label className="text-sm">
            <input
              type="checkbox"
              checked={terms}
              disabled={!available}
              onChange={(e) => {
                setTerms(e.target.checked);
              }}
            />{' '}
            <Trans>I accept the</Trans>{' '}
            <a
              className="underline"
              href="https://account.windy.com/agreements/windy-terms-of-use"
              target="_blank"
              rel="noreferrer"
            >
              <Trans>Windy terms</Trans>
            </a>
          </label>
          {!available && (
            <p role="alert" className="text-amber-300">
              <Trans>Web capture is not provisioned on this server.</Trans>
            </p>
          )}
          {create.isError && !jobId && (
            <p role="alert" className="text-amber-300">
              {errorText(create.error)}
            </p>
          )}
          {create.isError && !jobId && attempt && (
            <div className="flex gap-2">
              <button
                type="button"
                className={button}
                disabled={!terms || create.isPending || rejected(create.error)}
                onClick={() => {
                  sendCapture(attempt);
                }}
              >
                <Trans>Retry same request</Trans>
              </button>
              <button type="button" className={button} disabled={!canCapture} onClick={newCapture}>
                <Trans>Start new capture</Trans>
              </button>
            </div>
          )}
          <button
            type="button"
            className={`${chosen} windy-primary w-full`}
            disabled={!canCapture}
            onClick={newCapture}
          >
            <Trans>Capture new preview</Trans>
          </button>
          {!terms && available ? (
            <p className="text-sm text-[#ffda91]">
              <Trans>Accept the Windy terms to enable capture.</Trans>
            </p>
          ) : null}
          {jobId !== undefined && (
            <div role="status" className="text-sm">
              <Trans>Capture job</Trans> <code>{jobId}</code>: {status ?? t`Checking…`}
              {job.isError && (
                <p role="alert">
                  {errorText(job.error)}{' '}
                  <button type="button" onClick={() => void job.refetch()}>
                    <Trans>Recheck job</Trans>
                  </button>
                </p>
              )}
              {running && (
                <button
                  type="button"
                  className={`${button} ml-2`}
                  disabled={cancel.isPending}
                  onClick={() => {
                    cancel.mutate(
                      { jobId, idempotencyKey: newIdempotencyKey() },
                      {
                        onError: (e) => {
                          setCancelError(errorText(e));
                        },
                      },
                    );
                  }}
                >
                  <Trans>Cancel job</Trans>
                </button>
              )}
              {cancelError && <p role="alert">{cancelError}</p>}
            </div>
          )}
        </section>
      </aside>
      <section ref={schedulePanel} className="wx-delivery grid gap-3 border-t border-[#303b4d] p-4">
        <div className="flex items-center justify-between">
          <h3 className="text-lg font-bold">
            <Trans>Send to</Trans> {player.name}
          </h3>
          <span className="rounded bg-[#243040] px-2 py-1 text-xs font-bold">
            {staged ? t`STAGED` : t`NOT STAGED`}
          </span>
        </div>
        <p className="rounded border border-amber-800 bg-[#302619] p-3 text-sm text-amber-200">
          {currentAsset ? t`Replaces ${currentAsset}.` : t`Loading replaces this player's current clip.`}{' '}
          {refresh.isError
            ? t`Existing schedule could not be checked. Do not load until this is resolved.`
            : refresh.isPending
              ? t`Checking existing refresh schedule…`
              : activeSchedule
                ? t`Existing ${activeSchedule.minutes} min schedule remains active until you explicitly change it; its next refresh may replace this preview.`
                : t`No existing refresh schedule.`}
        </p>
        {activeSchedule?.next_due ? (
          <p className="text-sm text-amber-200">
            <Trans>Next refresh</Trans> · {activeSchedule.next_due.replace('T', ' ').replace('Z', ' UTC')}
          </p>
        ) : null}
        {activeSchedule?.source === 'config' ? (
          <p>
            <Trans>Managed by configuration</Trans>
          </p>
        ) : null}
        {activeSchedule && !activeSchedule.persistent ? (
          <p className="text-amber-200">
            <Trans>Not kept across a server restart</Trans>
          </p>
        ) : null}
        <fieldset disabled={!!loadAttempt || activeSchedule?.source === 'config'} className="grid min-w-0 gap-2">
          <label className="text-sm">
            <Trans>Refresh schedule</Trans>
            <select
              className={`${button} mt-1 w-full`}
              value={scheduleChoice}
              onChange={(e) => {
                setScheduleChoice(
                  e.target.value === 'replace' ? 'replace' : e.target.value === 'stop' ? 'stop' : 'keep',
                );
              }}
            >
              <option value="keep">{activeSchedule ? t`Keep existing schedule` : t`Keep without schedule`}</option>
              {activeSchedule?.source !== 'config' ? (
                <option value="replace">{t`Replace with new schedule`}</option>
              ) : null}
              {activeSchedule?.source === 'api' && <option value="stop">{t`Stop existing schedule`}</option>}
            </select>
          </label>
          {scheduleChoice === 'replace' && (
            <>
              <label className="text-sm">
                <Trans>On scheduled refresh</Trans>
                <select
                  className={`${button} mt-1 w-full`}
                  value={scheduleThen ?? ''}
                  onChange={(e) => {
                    setScheduleThen(
                      e.target.value === 'cue' ? 'cue' : e.target.value === 'resume' ? 'resume' : undefined,
                    );
                  }}
                >
                  <option value="">
                    {activeSchedule?.then === 'resume'
                      ? t`Play refreshed clip (current)`
                      : t`Cue refreshed clip (default)`}
                  </option>
                  <option value="cue">{t`Cue refreshed clip`}</option>
                  <option value="resume">{t`Play refreshed clip`}</option>
                </select>
              </label>
              {field(
                'windy-minutes',
                t`Refresh every (minutes)`,
                minutes,
                MIN_REFRESH_MINUTES,
                MAX_REFRESH_MINUTES,
                1,
                setMinutes,
              )}
            </>
          )}
        </fieldset>
        {scheduleChoice === 'replace' && activeSchedule?.source !== 'config' && !loadAttempt ? (
          <>
            <button
              type="button"
              className={chosen}
              disabled={!canSaveSchedule}
              onClick={() => {
                setConfirmSchedule(true);
              }}
            >
              <Trans>Save schedule…</Trans>
            </button>
            <p className="text-sm">
              <Trans>Save for the next refresh without loading now, or apply after a confirmed load.</Trans>
            </p>
            {!terms ? (
              <p className="text-sm">
                <Trans>Accept the terms to save a schedule.</Trans>
              </p>
            ) : null}
          </>
        ) : null}
        {savedSchedule === scheduleSignature ? (
          <p role="status">
            <Trans>Schedule saved. No immediate load.</Trans>
          </p>
        ) : null}
        {directError ? <p role="alert">{directError}</p> : null}
        {confirmSchedule && active ? (
          <Dialog open onOpenChange={setConfirmSchedule}>
            <DialogContent className="windy-confirm w-[calc(100vw-2rem)]">
              <DialogTitle>
                <Trans>Save schedule</Trans> · {player.name}
              </DialogTitle>
              <DialogDescription>
                {activeSchedule ? t`Every ${activeSchedule.minutes} min` : t`No schedule`} →{' '}
                {t`Every ${minutes} min`}
              </DialogDescription>
              <p>
                {layerOf(draft.overlay)?.name} ·{' '}
                {draft.model ? (productOf(draft.model)?.name ?? draft.model) + ' · ' : ''}
                {draft.lat}, {draft.lon} · {t`Zoom ${draft.zoom}`} · {width} × {width === 1920 ? 1080 : 720}
              </p>
              <p>{weatherSummary}</p>
              <p className="rounded bg-[#302619] p-3 text-amber-200">
                {(scheduleThen ?? activeSchedule?.then) === 'resume'
                  ? t`The next refresh replaces the clip and starts playback. No immediate load.`
                  : t`The next refresh replaces the clip and cues it. No immediate load.`}
              </p>
              <div className="flex gap-2">
                <button
                  className={button}
                  type="button"
                  onClick={() => {
                    setConfirmSchedule(false);
                  }}
                >
                  <Trans>Cancel</Trans>
                </button>
                <button
                  className="min-h-12 rounded bg-[#8cd4ff] px-3 font-semibold text-[#092037]"
                  type="button"
                  disabled={!canSaveSchedule}
                  onClick={saveScheduledView}
                >
                  <Trans>Confirm schedule</Trans>
                </button>
              </div>
            </DialogContent>
          </Dialog>
        ) : null}
        {activeSchedule?.in_flight ? (
          <p role="status">
            <Trans>Wait for the current refresh to finish before loading.</Trans>
          </p>
        ) : null}
        {reason ? (
          <p className="vt-warning" id={blockedId} role="status">
            {reason}
          </p>
        ) : null}
        {scheduleChoice === 'replace' && !scheduleValid && (
          <p role="alert" className="text-amber-300">
            <Trans>Refresh interval must be between 1 and 1440 minutes.</Trans>
          </p>
        )}
        <div className="grid grid-cols-2 gap-2">
          <button
            type="button"
            className="windy-primary min-h-11 rounded bg-[#8cd4ff] px-2 font-bold text-[#092037] disabled:opacity-50"
            aria-describedby={reason ? blockedId : undefined}
            disabled={!reviewReady || !terms || loaded || load.isPending || !scheduleValid}
            onClick={() => {
              setConfirmation('cue');
            }}
          >
            <Trans>Load & cue…</Trans>
          </button>
          <button
            type="button"
            className={button}
            aria-describedby={reason ? blockedId : undefined}
            disabled={!reviewReady || !terms || loaded || load.isPending || !scheduleValid}
            onClick={() => {
              setConfirmation('resume');
            }}
          >
            <Trans>Load & play…</Trans>
          </button>
        </div>
        {confirmation && active && (
          <Dialog
            open
            onOpenChange={(open) => {
              if (!open) setConfirmation(undefined);
            }}
          >
            <DialogContent className="windy-confirm max-h-[90dvh] w-[calc(100vw-2rem)] overflow-y-auto break-words">
              <DialogTitle>
                <Trans>Confirm replacement</Trans> · {player.name}
              </DialogTitle>
              <DialogDescription>
                {currentAsset ?? t`Current clip unknown`} → {job.data?.artifact_id}
              </DialogDescription>
              <p>
                {layerOf(frozen?.view.overlay ?? '')?.name} ·{' '}
                {productOf(frozen?.view.model ?? '')?.name ?? t`Windy`} · {weatherSummary}
              </p>
              {scheduleChoice === 'replace' && (
                <p>
                  {t`Every ${minutes} min`} ·{' '}
                  {(scheduleThen ?? activeSchedule?.then) === 'resume'
                    ? t`Play refreshed clip`
                    : t`Cue refreshed clip`}
                </p>
              )}
              {frames?.[frame] ? (
                <div className="flex items-center gap-3">
                  <img
                    className="w-28 rounded"
                    src={`data:image/jpeg;base64,${frames[frame].image_base64}`}
                    alt=""
                  />
                  <strong>{(frames.reduce((sum, f) => sum + f.duration_ms, 0) / 1000).toFixed(3)} s</strong>
                </div>
              ) : null}
              <p>
                <Trans>
                  Confirm replacing the current clip on {player.name} with staged capture job {jobId}. This is the
                  first action that loads the capture.
                </Trans>
              </p>
              <p className="my-2 rounded bg-[#302619] p-3 text-amber-200">
                {scheduleChoice === 'keep'
                  ? activeSchedule
                    ? t`The ${activeSchedule.minutes} min schedule stays active and can replace this clip.`
                    : t`No refresh will be scheduled.`
                  : scheduleChoice === 'stop'
                    ? t`The existing schedule will stop after load.`
                    : t`The schedule will be replaced after load.`}
              </p>
              <div className="flex gap-2">
                <button
                  className={button}
                  type="button"
                  onClick={() => {
                    setConfirmation(undefined);
                  }}
                >
                  <Trans>Back to review</Trans>
                </button>
                <button
                  className="min-h-12 rounded bg-[#8cd4ff] px-3 font-semibold text-[#092037]"
                  type="button"
                  disabled={!reviewReady || !terms || !scheduleValid}
                  onClick={confirmLoad}
                >
                  {confirmation === 'cue' ? t`Confirm load & cue` : t`Confirm load & play`}
                </button>
              </div>
            </DialogContent>
          </Dialog>
        )}
        {loadError && (
          <p role="alert" className="text-amber-300">
            {loadError}{' '}
            {loadAttempt && (
              <button
                className={button}
                type="button"
                onClick={() => {
                  sendLoad(loadAttempt);
                }}
                disabled={load.isPending}
              >
                <Trans>Retry load</Trans>
              </button>
            )}
          </p>
        )}
        {loaded && (
          <div role="status" className="text-sm">
            <Trans>Load accepted</Trans>
            {operation !== undefined && <> · {loadOp.data?.state ?? t`Committing`}</>}
            {loadOp.data?.state === 'failed' && (
              <p role="alert" data-testid="load-failure-reason">
                {loadOp.data.reason === 'wrong_cadence'
                  ? t`Clip frame rate does not match the canvas`
                  : (loadOp.data.reason ?? t`Load failed`)}
                {loadOp.data.detail ? ` — ${loadOp.data.detail}` : ''}
              </p>
            )}
            {loadOp.data?.state === 'completed' && (
              <p>
                {loadOp.data.native?.duration_frames ?? '—'} {t`frames`} · {loadOp.data.native?.width ?? '—'} ×{' '}
                {loadOp.data.native?.height ?? '—'}
              </p>
            )}
            {loadAttempt?.schedule.choice !== 'keep' &&
              !scheduleDone &&
              !scheduleError &&
              operation !== undefined && (
                <p>
                  <Trans>Schedule pending until the player confirms the load. Keep this studio open.</Trans>
                </p>
              )}
            {scheduleDone && (
              <p>
                <Trans>Schedule choice applied.</Trans>
              </p>
            )}
          </div>
        )}
        {scheduleError && (
          <p role="alert" className="text-amber-300">
            {scheduleError}{' '}
            <button
              className={button}
              type="button"
              disabled={!loadAttempt || put.isPending || remove.isPending}
              onClick={() => {
                if (loadAttempt) applySchedule(loadAttempt.schedule);
              }}
            >
              <Trans>Retry schedule</Trans>
            </button>
          </p>
        )}
        <p className="text-xs text-[#abb8cb]">
          <Trans>Review the replacement before you confirm. Capture alone never loads or schedules a clip.</Trans>
        </p>
      </section>
    </div>
  );
}

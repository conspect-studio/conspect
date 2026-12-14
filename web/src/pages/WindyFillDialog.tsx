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
import { WindyStudioMap } from './WindyStudioMap';

const CAP = 600;
const CITIES = [
  { label: 'Sydney, Australia', lat: -33.87, lon: 151.21, zoom: 6 },
  { label: 'London, UK', lat: 51.51, lon: -0.13, zoom: 6 },
  { label: 'New York, USA', lat: 40.71, lon: -74.01, zoom: 6 },
  { label: 'Tokyo, Japan', lat: 35.68, lon: 139.69, zoom: 6 },
] as const;
interface Draft {
  overlay: 'radar' | 'wind';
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
function savedView(player: string): SavedView {
  const fallback: SavedView = { draft: INITIAL, width: 1920 };
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(`conspect.windy.view.${player}`) ?? 'null');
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
        (d.overlay === 'wind' || d.overlay === 'radar') &&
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
        capture: d.capture,
        timing: d.timing,
      },
    };
  } catch {
    return fallback;
  }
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
  readonly radar_timestamp_ms?: number | null;
}
interface Preview {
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
        f.duration_ms <= 10000,
    )
  )
    throw new Error('The capture preview is unavailable or invalid. Nothing was loaded.');
  if (!('job_id' in value) || value.job_id !== jobId || !('fill_id' in value) || value.fill_id !== fillId)
    throw new Error('The preview identity does not match the staged capture. Nothing was loaded.');
  const frames: PreviewFrame[] = value.frames.map((f: Record<string, unknown>) => ({
    image_base64: String(f.image_base64),
    duration_ms: Number(f.duration_ms),
    ...(typeof f.radar_timestamp_ms === 'number' ? { radar_timestamp_ms: f.radar_timestamp_ms } : {}),
  }));
  return { frames, job_id: jobId, fill_id: fillId };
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
  const steps = draft.overlay === 'radar' && draft.capture === 'steps';
  const nominal = steps
    ? draft.maxSteps * Math.max(1, framesAt(draft.frameMs, draft.fps)) + framesAt(draft.endHoldMs, draft.fps)
    : draft.frames;
  const capExceeded = nominal > CAP;
  const invalid =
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
  const scheduleSignature = JSON.stringify({ signature, minutes, scheduleThen });
  const canSaveSchedule =
    active &&
    terms &&
    available &&
    !invalid &&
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
  const reason =
    job.data?.failure === 'storage_full'
      ? t`Capture storage is full. No clip was loaded. Free capture space or ask an administrator, then capture a new preview.`
      : status === 'failed'
        ? t`Capture failed. Check the Windy account and map settings, then capture a new preview.`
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
      <section className="min-w-0 overflow-hidden rounded-lg border border-[#2b3747] bg-[#101722] lg:sticky lg:top-2">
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
          {frames?.length && !showMap && reviewedJob !== jobId && (
            <button
              type="button"
              className="mt-2 rounded border border-[#8cd4ff] bg-[#133852] px-3 py-2 text-sm"
              onClick={() => {
                setReviewedJob(jobId);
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
          {frames?.length && !showMap ? (
            <div className="mt-3 grid gap-2">
              <div className="flex items-center justify-between">
                <strong>
                  <Trans>Review loop</Trans>
                </strong>
                <span className="font-mono text-xs text-[#abb8cb]">
                  {frames[frame]?.radar_timestamp_ms
                    ? new Date(frames[frame].radar_timestamp_ms).toISOString().slice(11, 16)
                    : ''}{' '}
                  UTC
                </span>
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
        </div>
      </section>
      <aside className="min-w-0 overflow-hidden rounded-lg border border-[#2b3747] bg-[#121b28]">
        <section className="grid gap-3 p-4">
          <div className="flex justify-between">
            <h2 className="text-lg font-bold">
              <Trans>Frame the map</Trans>
            </h2>
            <span className="rounded bg-[#153e58] px-2 py-1 text-xs font-bold text-[#8addff]">
              {caps.data?.premium_available ? t`PREMIUM` : t`PUBLIC`}
            </span>
          </div>
          <div className="grid grid-cols-2 gap-2">
            <button
              type="button"
              className={draft.overlay === 'radar' ? chosen : button}
              aria-pressed={draft.overlay === 'radar'}
              onClick={() => {
                setDraft((d) => ({ ...d, overlay: 'radar' }));
              }}
            >
              <Trans>Radar</Trans>
            </button>
            <button
              type="button"
              className={draft.overlay === 'wind' ? chosen : button}
              aria-pressed={draft.overlay === 'wind'}
              onClick={() => {
                setDraft((d) => ({ ...d, overlay: 'wind' }));
              }}
            >
              <Trans>Wind</Trans>
            </button>
          </div>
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
          <h3 className="font-bold">
            <Trans>Loop timing</Trans>
          </h3>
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
                  {draft.maxSteps} {t`steps`} · {draft.endHoldMs / 1000} s {t`hold`} ·{' '}
                  {(nominal / draft.fps).toFixed(2)} s {t`per loop`}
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
            <p className="text-sm text-[#abb8cb]">
              <Trans>Wind only supports realtime capture.</Trans>
            </p>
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
                        setDraft((d) => ({ ...d, capture: e.target.value === 'realtime' ? 'realtime' : 'steps' }));
                      }}
                    >
                      <option value="steps">{t`Radar steps`}</option>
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
                      <option value="proportional">{t`Proportional to radar time`}</option>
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
              {!steps && draft.overlay === 'radar' && (
                <button
                  type="button"
                  className={button}
                  onClick={() => {
                    setDraft((d) => ({ ...d, capture: 'steps' }));
                  }}
                >
                  <Trans>Use radar steps instead</Trans>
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
          <button type="button" className={`${button} w-full`} disabled={!canCapture} onClick={newCapture}>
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
        <section className="grid gap-3 border-t border-[#303b4d] p-4">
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
          {activeSchedule?.last_error ? (
            <p role="alert">
              <Trans>Last refresh failed</Trans> · {activeSchedule.last_error}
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
                <option value="keep">
                  {activeSchedule ? t`Keep existing schedule` : t`Keep without schedule`}
                </option>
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
                  {draft.overlay} · {draft.lat}, {draft.lon} · {t`Zoom ${draft.zoom}`} · {width} ×{' '}
                  {width === 1920 ? 1080 : 720}
                </p>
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
                    Confirm replacing the current clip on {player.name} with staged capture job {jobId}. This is
                    the first action that loads the capture.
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
            <Trans>
              Review the replacement before you confirm. Capture alone never loads or schedules a clip.
            </Trans>
          </p>
        </section>
      </aside>
    </div>
  );
}

// The receiver's "stats for nerds" block (`report.nerd`, schema agreed with the
// receiver team, v:1). It rides inside the receiver report and is emitted only
// while a sender asked for it (`{v:1,cmd:"stats",on:true}`) or the TV stats view
// is open, so ABSENCE IS NORMAL, never an error. Every field is optional and
// untrusted: parse leniently, clamp lengths, drop what is not a finite number.

export type RungId = 'srt' | 'moq' | 'webrtc' | 'hls';

/** The ladder, best (lowest latency) first. */
export const RUNGS: readonly RungId[] = ['srt', 'moq', 'webrtc', 'hls'];

export interface NerdStep {
  readonly atMs: number | null;
  readonly from: string | null;
  readonly to: string | null;
  readonly reason: string | null;
}

export interface NerdLevel {
  readonly id: number;
  readonly peakDb: number | null;
  readonly rmsDb: number | null;
}

export interface ReceiverNerd {
  readonly atMs: number | null;
  readonly rung: string | null;
  readonly rungMode: 'auto' | 'locked' | null;
  readonly rttMs: number | null;
  readonly latencyMedianMs: number | null;
  readonly latencyP95Ms: number | null;
  readonly bufferVideoS: number | null;
  readonly bufferAudioS: number | null;
  readonly bitrateVideoBps: number | null;
  readonly bitrateAudioBps: number | null;
  readonly bitrateNetBps: number | null;
  readonly width: number | null;
  readonly height: number | null;
  readonly fps: number | null;
  readonly decoded: number | null;
  readonly dropped: number | null;
  readonly stalls: number | null;
  readonly avsyncMs: number | null;
  readonly videoCodec: string | null;
  readonly audioCodec: string | null;
  readonly levels: readonly NerdLevel[];
  readonly steps: readonly NerdStep[];
  readonly chrome: string | null;
  readonly wt: boolean | null;
  readonly mse: boolean | null;
  readonly rtc: boolean | null;
  readonly build: string | null;
  readonly conn: string | null;
  readonly audioChannels: number | null;
  readonly audioHz: number | null;
  readonly subFormat: string | null;
  readonly subCues: number | null;
}

const MAX_STEPS = 8;
const MAX_LEVELS = 8;

function rec(value: unknown): Record<string, unknown> | null {
  return typeof value === 'object' && value !== null && !Array.isArray(value) ? Object.fromEntries(Object.entries(value)) : null;
}
function num(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}
function str(value: unknown): string | null {
  return typeof value === 'string' && value !== '' ? value.slice(0, 120) : null;
}
function bool(value: unknown): boolean | null {
  return typeof value === 'boolean' ? value : null;
}

/** Parse `report.nerd`; `null` when absent or not an object. */
export function parseNerd(raw: unknown): ReceiverNerd | null {
  const n = rec(raw);
  if (n === null) return null;
  const lat = rec(n.latency_ms);
  const buf = rec(n.buffer_s);
  const br = rec(n.bitrate_bps);
  const res = rec(n.res);
  const frames = rec(n.frames);
  const codec = rec(n.codec);
  const env = rec(n.env);
  const audio = rec(n.audio);
  const sub = rec(n.sub);
  const mode = n.rung_mode === 'auto' ? 'auto' : n.rung_mode === 'lock' || n.rung_mode === 'locked' ? 'locked' : null;
  const levels = (Array.isArray(n.levels_db) ? n.levels_db : [])
    .slice(0, MAX_LEVELS)
    .flatMap((item): NerdLevel[] => {
      const l = rec(item);
      const id = l === null ? null : num(l.id);
      return l === null || id === null ? [] : [{ id, peakDb: num(l.peak), rmsDb: num(l.rms) }];
    });
  const steps = (Array.isArray(n.steps) ? n.steps : [])
    .slice(-MAX_STEPS)
    .flatMap((item): NerdStep[] => {
      const s = rec(item);
      return s === null ? [] : [{ atMs: num(s.at_ms), from: str(s.from), to: str(s.to), reason: str(s.reason) }];
    });
  return {
    atMs: num(n.at_ms),
    rung: str(n.rung),
    rungMode: mode,
    rttMs: num(n.rtt_ms),
    latencyMedianMs: lat === null ? null : num(lat.median),
    latencyP95Ms: lat === null ? null : num(lat.p95),
    bufferVideoS: buf === null ? null : num(buf.video),
    bufferAudioS: buf === null ? null : num(buf.audio),
    bitrateVideoBps: br === null ? null : num(br.video),
    bitrateAudioBps: br === null ? null : num(br.audio),
    bitrateNetBps: br === null ? null : num(br.net),
    width: res === null ? null : num(res.w),
    height: res === null ? null : num(res.h),
    fps: res === null ? null : num(res.fps),
    decoded: frames === null ? null : num(frames.decoded),
    dropped: frames === null ? null : num(frames.dropped),
    stalls: frames === null ? null : num(frames.stalls),
    avsyncMs: num(n.avsync_ms),
    videoCodec: codec === null ? null : str(codec.video),
    audioCodec: codec === null ? null : str(codec.audio),
    levels,
    steps,
    chrome: env === null ? null : str(env.chrome),
    wt: env === null ? null : bool(env.wt),
    mse: env === null ? null : bool(env.mse),
    rtc: env === null ? null : bool(env.rtc),
    build: env === null ? null : str(env.build),
    conn: str(n.conn),
    audioChannels: audio === null ? null : num(audio.ch),
    audioHz: audio === null ? null : num(audio.hz),
    subFormat: sub === null ? null : str(sub.fmt),
    subCues: sub === null ? null : num(sub.cues),
  };
}

/** The rung id if it is one of the four known rungs. */
export function asRung(value: string | null | undefined): RungId | null {
  const v = value?.toLowerCase();
  return RUNGS.find((r) => r === v) ?? null;
}

/** Map a dBFS value to a 0..1 meter fill over a -60..0 range. */
export function dbToFill(db: number | null): number {
  if (db === null) return 0;
  return Math.min(1, Math.max(0, (db + 60) / 60));
}

/** Dropped frames as a percentage of decoded+dropped, or `null`. */
export function droppedPercent(n: ReceiverNerd): number | null {
  if (n.dropped === null) return null;
  const total = (n.decoded ?? 0) + n.dropped;
  return total <= 0 ? 0 : (n.dropped / total) * 100;
}

/** The Chrome major.minor from a user-agent or env string, or `null`. */
export function chromeVersion(ua: string | null | undefined): string | null {
  if (ua === null || ua === undefined) return null;
  const m = /Chrome\/(\d+(?:\.\d+)*)/.exec(ua) ?? /CrKey\/(\d+(?:\.\d+)*)/.exec(ua) ?? /^(\d+\.\d+(?:\.\d+)*)$/.exec(ua);
  return m?.[1] ?? null;
}

/** Redact a stream id for display: first 4 and last 2 characters. */
export function redactId(id: string | null | undefined): string {
  if (id === null || id === undefined || id === '') return '—';
  return id.length <= 8 ? `${id.slice(0, 2)}…` : `${id.slice(0, 4)}…${id.slice(-2)}`;
}

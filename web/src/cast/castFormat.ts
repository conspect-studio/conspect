// Pure display helpers for the Cast UI (numbers, flags, preview paths, recents).
import type { OutputVideoFeed } from '../api/outputRouting';

/** `1.2 Mb/s`, `640 kb/s`, `—`. */
export function formatBitrate(bps: number | null | undefined): string {
  if (bps === null || bps === undefined) return '—';
  if (bps >= 1_000_000) return `${(bps / 1_000_000).toFixed(bps >= 10_000_000 ? 0 : 1)} Mb/s`;
  if (bps >= 1_000) return `${String(Math.round(bps / 1_000))} kb/s`;
  return `${String(Math.round(bps))} b/s`;
}

/** `240 ms`, `1.20 s`, `—`. */
export function formatMs(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return '—';
  return ms >= 10_000 ? `${(ms / 1000).toFixed(1)} s` : `${String(Math.round(ms))} ms`;
}

export function formatSeconds(s: number | null | undefined): string {
  return s === null || s === undefined ? '—' : `${s.toFixed(1)} s`;
}

export function formatCount(n: number | null | undefined): string {
  return n === null || n === undefined ? '—' : new Intl.NumberFormat().format(Math.round(n));
}

/** Signed A/V sync (`+40 ms` = audio late). */
export function formatSigned(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return '—';
  const r = Math.round(ms);
  return `${r > 0 ? '+' : ''}${String(r)} ms`;
}

/** A coarse relative time (`just now`, `5 min ago`) through Intl, so it localises. */
export function formatAgo(thenMs: number, nowMs: number, locale?: string): string {
  if (!Number.isFinite(thenMs) || !Number.isFinite(nowMs)) return '—';
  const diff = Math.round((thenMs - nowMs) / 1000);
  const rtf = new Intl.RelativeTimeFormat(locale, { numeric: 'auto' });
  const abs = Math.abs(diff);
  if (abs < 45) return rtf.format(0, 'second');
  if (abs < 3600) return rtf.format(Math.round(diff / 60), 'minute');
  if (abs < 86_400) return rtf.format(Math.round(diff / 3600), 'hour');
  return rtf.format(Math.round(diff / 86_400), 'day');
}

const REGION_OF: Readonly<Record<string, string>> = {
  en: 'GB', fr: 'FR', de: 'DE', es: 'ES', it: 'IT', pt: 'PT', nl: 'NL', sv: 'SE', da: 'DK', nb: 'NO', no: 'NO', fi: 'FI',
  pl: 'PL', cs: 'CZ', el: 'GR', tr: 'TR', ru: 'RU', uk: 'UA', ar: 'SA', he: 'IL', hi: 'IN', ja: 'JP', ko: 'KR', zh: 'CN',
  th: 'TH', vi: 'VN', id: 'ID', hu: 'HU', ro: 'RO',
};
const ISO3: Readonly<Record<string, string>> = {
  eng: 'en', fra: 'fr', fre: 'fr', deu: 'de', ger: 'de', spa: 'es', ita: 'it', por: 'pt', nld: 'nl', dut: 'nl', swe: 'sv',
  rus: 'ru', ara: 'ar', jpn: 'ja', kor: 'ko', zho: 'zh', chi: 'zh', hin: 'hi', tur: 'tr', pol: 'pl',
};

/** The two-letter language of a BCP-47 / ISO-639 tag, or `null`. */
export function languageOf(tag: string | null | undefined): string | null {
  if (tag === null || tag === undefined) return null;
  const head = tag.toLowerCase().split(/[-_]/)[0] ?? '';
  if (/^[a-z]{2}$/.test(head)) return head;
  return ISO3[head] ?? null;
}

/** A regional-indicator flag emoji for a language tag (`en-AU` → AU flag), or `null`. Decorative only. */
export function flagFor(tag: string | null | undefined): string | null {
  if (tag === null || tag === undefined) return null;
  const parts = tag.split(/[-_]/);
  const region = parts.slice(1).find((p) => /^[A-Za-z]{2}$/.test(p))?.toUpperCase() ?? REGION_OF[languageOf(tag) ?? ''];
  if (region === undefined) return null;
  return String.fromCodePoint(0x1f1e6 + region.charCodeAt(0) - 65, 0x1f1e6 + region.charCodeAt(1) - 65);
}

/** The language's own name in the UI locale (`fr` → `French`), or the tag. */
export function languageLabel(tag: string | null | undefined, locale?: string): string | null {
  const lang = languageOf(tag);
  if (lang === null) return null;
  try {
    return new Intl.DisplayNames(locale === undefined ? undefined : [locale], { type: 'language' }).of(lang) ?? lang;
  } catch {
    return lang;
  }
}

/** The JPEG still that shows what a feed looks like now, or `null` when the engine serves none for it. */
export function previewPathFor(feed: OutputVideoFeed | undefined, key?: string | null): string | null {
  if (feed !== undefined && 'bus' in feed) {
    return feed.bus === 'program' ? '/api/v1/preview/program.jpg' : feed.bus === 'preview' ? '/api/v1/preview/switcher/me1/preview.jpg' : '/api/v1/preview/program.jpg';
  }
  if (feed !== undefined && 'source' in feed) return `/api/v1/preview/inputs/${encodeURIComponent(feed.source)}.jpg`;
  if (key === 'feed:bus:program') return '/api/v1/preview/program.jpg';
  return null;
}

const RECENTS_KEY = 'conspect.cast.recents';
const RECENTS_MAX = 12;

export interface CastRecent {
  readonly device: string;
  readonly target: string;
  readonly atMs: number;
}

export function readRecents(): readonly CastRecent[] {
  try {
    const raw: unknown = JSON.parse(localStorage.getItem(RECENTS_KEY) ?? '[]');
    if (!Array.isArray(raw)) return [];
    return raw
      .flatMap((r: unknown): CastRecent[] => {
        if (typeof r !== 'object' || r === null) return [];
        const o: Record<string, unknown> = Object.fromEntries(Object.entries(r));
        return typeof o.device === 'string' && typeof o.target === 'string' && typeof o.atMs === 'number' && Number.isFinite(o.atMs)
          ? [{ device: o.device, target: o.target, atMs: o.atMs }]
          : [];
      })
      .slice(0, RECENTS_MAX);
  } catch {
    return [];
  }
}

/** Remember that this browser cast `target` to `device` (bounded, most recent first). */
export function rememberRecent(device: string, target: string, atMs: number): void {
  try {
    const next = [{ device: device.slice(0, 64), target: target.slice(0, 64), atMs }, ...readRecents().filter((r) => r.device !== device)].slice(0, RECENTS_MAX);
    localStorage.setItem(RECENTS_KEY, JSON.stringify(next));
  } catch {
    // Storage may be unavailable (private mode): recents are a convenience.
  }
}

export const NAMES: Readonly<Record<string, string>> = { srt: 'SRT', moq: 'MoQ', webrtc: 'WebRTC', hls: 'HLS' };

/** A rung's display name (unknown rungs are upper-cased as reported). */
export function rungName(rung: string | null): string {
  if (rung === null) return '—';
  return NAMES[rung] ?? rung.toUpperCase();
}

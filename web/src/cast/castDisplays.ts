// Plain-language view-model for engine cast sessions ("displays"): untrusted
// mDNS names are unescaped, and the many wire states collapse to a handful of
// operator-facing statuses. Pure — everything user-visible is Lingui-tagged.
import { t } from '@lingui/core/macro';

import type { CastRetry, CastSession } from '../api/cast-sessions';
import { feedKey } from '../api/outputRouting';
import type { OutputVideoFeed } from '../api/outputRouting';
import { parseReceiverReport, receiverErrorCodes } from './castReport';

/**
 * Decode DNS-SD label escapes in a display name: `\032` (decimal) → the
 * character, `\X` → `X` (mDNS TXT `fn` and instance names arrive escaped).
 */
export function unescapeDnsName(raw: string): string {
  return raw
    .replace(/&quot;/g, '"')
    .replace(/&amp;/g, '&')
    .replace(/\\(\d{3}|.)/g, (whole, code: string) => {
      if (code.length !== 3) return code;
      const n = Number.parseInt(code, 10);
      return n < 256 ? String.fromCharCode(n) : whole;
    });
}

export type DisplayStatus = 'playing' | 'starting' | 'retrying' | 'busy' | 'paused' | 'problem' | 'stopped';

/** The operator-facing name of a session (never an internal id). */
export function sessionName(session: CastSession): string {
  const name = session.name;
  return typeof name === 'string' && name.trim() !== '' ? unescapeDnsName(name) : session.address;
}

/** Collapse the wire state, receiver report and retry block into one status. */
export function displayStatus(session: CastSession): DisplayStatus {
  const player = session.player_state ?? '';
  const report = parseReceiverReport(session.last_report?.report);
  if (session.ended === true) return 'problem';
  if (session.retry !== null && session.retry !== undefined) return session.retry.reason === 'busy' ? 'busy' : 'retrying';
  if (report?.state === 'error' || player === 'load-failed' || player === 'unreachable') return 'problem';
  if (player === 'preempted') return 'busy';
  if (player === 'paused') return 'paused';
  if (player === 'playing' || (player === '' && report?.state === 'playing')) return 'playing';
  if (['connecting', 'loading', 'buffering', 'relaunching'].includes(player) || session.state === 'ADOPTING') return 'starting';
  if (['idle', 'no-media'].includes(player) || session.state === 'OFFLINE') return 'stopped';
  return session.state === 'ONLINE' ? 'playing' : 'starting';
}

export function statusLabel(status: DisplayStatus): string {
  switch (status) {
    case 'playing': return t`Playing`;
    case 'starting': return t`Starting…`;
    case 'retrying': return t`Reconnecting`;
    case 'busy': return t`Display in use`;
    case 'paused': return t`Paused`;
    case 'problem': return t`Problem`;
    case 'stopped': return t`Stopped`;
  }
}

export function statusGlyph(status: DisplayStatus): string {
  switch (status) {
    case 'playing': return '●';
    case 'retrying': return '↻';
    case 'busy':
    case 'paused': return '||';
    case 'problem': return '✕';
    case 'starting': return '…';
    case 'stopped': return '○';
  }
}

/** A plain sentence for why the engine is waiting to reconnect. */
export function retryReason(retry: CastRetry): string {
  switch (retry.reason) {
    case 'network': return t`Network unavailable`;
    case 'receiver': return t`The display stopped responding`;
    case 'busy': return t`Another app is playing on the display`;
    case 'connecting': return t`Could not connect to the display`;
    case 'playing': return t`Playback stopped`;
    case 'unavailable': return t`Check the feed and operator access`;
    default: return t`Waiting to reconnect`;
  }
}

/** Whole seconds until the next retry, never negative. */
export function retrySeconds(retry: CastRetry, nowMs: number): number {
  return Math.max(0, Math.ceil((retry.next_retry_unix_ms - nowMs) / 1000));
}

/** A problem sentence for a failed display, with no codes (those live under Details). */
export function problemSentence(session: CastSession): string {
  if (session.ended === true && session.player_state === 'preempted') return t`Another sender took the display.`;
  if (session.ended === true && session.player_state === 'unreachable') return t`The engine could not reach the display.`;
  if (session.ended === true && session.player_state === 'no-media') return t`The cast ended because its stream expired.`;
  const report = parseReceiverReport(session.last_report?.report);
  const message = report?.error?.message;
  if (message !== null && message !== undefined) return message;
  return t`The display could not play the stream.`;
}

/** The feed a session shows, as a label from the feed options (or `null` when unknown). */
export function feedLabelOf(
  feed: OutputVideoFeed | null | undefined,
  options: readonly { readonly key: string; readonly label: string }[],
): string | null {
  if (feed === null || feed === undefined) return null;
  const key = feedKey(feed);
  return options.find((o) => o.key === key)?.label ?? null;
}

/** The technical state line: player state, idle reason, size, delay, receiver error. */
export function sessionDetailLines(session: CastSession): string[] {
  const parts: string[] = [];
  if (typeof session.player_state === 'string' && session.player_state !== '') parts.push(session.player_state);
  if (typeof session.idle_reason === 'string' && session.idle_reason !== '') parts.push(session.idle_reason);
  const report = parseReceiverReport(session.last_report?.report);
  if (report !== null) {
    if (report.width !== null && report.height !== null) parts.push(`${String(report.width)}×${String(report.height)}`);
    if (report.latencyS !== null) parts.push(`${report.latencyS.toFixed(1)} s`);
    if (report.error?.message !== null && report.error?.message !== undefined) parts.push(report.error.message);
    const codes = report.state === 'error' ? receiverErrorCodes(report.error) : null;
    if (codes !== null) parts.push(codes);
  }
  return parts;
}

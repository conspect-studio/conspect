import { isRecord } from './cellProps';

/** Only the stable, vacant cells of this exact read can receive clean video.
 * Keep the raw text until Save so partial or malformed edits never mean Off. */
export interface FeedbackDraft {
  readonly fields: ReadonlyMap<string, string>;
  readonly frameBytes: number;
  readonly unresolved: boolean;
}

export function readFeedback(body: unknown): FeedbackDraft {
  const fields = new Map<string, string>();
  const root = isRecord(body) ? body : {};
  const canvas = isRecord(root.canvas) ? root.canvas : {};
  const even = (n: unknown): number => typeof n === 'number' && Number.isSafeInteger(n) && n > 0 && n % 2 === 0 ? n : 0;
  const frameBytes = even(canvas.width) * even(canvas.height) * 1.5;
  const seen = new Set<string>();
  if (Array.isArray(root.cells)) {
    for (const cell of root.cells) {
      if (!isRecord(cell) || typeof cell.id !== 'string' || !cell.id) continue;
      if (seen.has(cell.id)) { fields.delete(cell.id); continue; }
      seen.add(cell.id);
      if (isRecord(cell.source) && !Object.keys(cell.source).length && frameBytes) fields.set(cell.id, '');
    }
  }
  const taps: unknown = root.routed_feedback === undefined ? [] : root.routed_feedback;
  const invalid = { fields, frameBytes, unresolved: true };
  if (!Array.isArray(taps)) return invalid;
  for (const tap of taps) {
    if (!isRecord(tap) || typeof tap.cell !== 'string' || fields.get(tap.cell) !== '' ||
      typeof tap.ticks !== 'number' || !Number.isSafeInteger(tap.ticks) || Object.keys(tap).length !== 2) return invalid;
    fields.set(tap.cell, String(tap.ticks));
  }
  return { fields, frameBytes, unresolved: false };
}

/** Mirrors FeedbackPlan::compile: one ring and one spare, not one ring per tap.
 * Other writers and overlapping primes are checked on the engine at admission. */
export function planFeedback(draft: FeedbackDraft): {
  taps: { cell: string; ticks: number }[];
  bytes: number;
  valid: boolean;
} {
  const taps = [];
  let longest = 0;
  for (const [cell, value] of draft.fields) {
    if (!value) continue;
    const ticks = Number(value);
    if (!/^[1-9]\d{0,4}$/.test(value) || ticks > 65535) return { taps: [], bytes: 0, valid: false };
    taps.push({ cell, ticks });
    longest = Math.max(longest, ticks);
  }
  const bytes = longest ? (longest + 1) * draft.frameBytes : 0;
  return { taps, bytes, valid: !draft.unresolved && bytes <= 256 * 1024 * 1024 };
}

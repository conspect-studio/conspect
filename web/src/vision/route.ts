import type { MultiviewApiClient } from '../api/client';
import { fetchLayoutWithEtag, updateLayout } from '../api/layouts';
import type { LayoutInput } from '../api/layouts';
import { commandSwitcher } from '../api/switcher';
import { newIdempotencyKey } from '../api/operations';


export type Destination = { kind: 'layout'; id: string; cell: number } | { kind: 'preview' | 'program'; id: string };

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
function abortIfNeeded(signal: AbortSignal): void {
  if (signal.aborted) throw new DOMException('Routing aborted', 'AbortError');
}

/** Route a source into a stored layout cell, or select it on an M/E bus. */
export async function routeMatch(
  client: MultiviewApiClient,
  destination: Destination,
  source: string,
  signal: AbortSignal,
): Promise<void> {
  abortIfNeeded(signal);
  if (!source || /^(?:layout|bus):/u.test(source)) throw new Error('A source id is required');
  if (destination.kind !== 'layout') {
    if (destination.id !== 'me1') throw new Error('This runtime supports mixer me1 only');
    abortIfNeeded(signal);
    await commandSwitcher(destination.kind === 'preview' ? 'select_preview' : 'select_program', {
      action: destination.kind === 'preview' ? 'select_preview' : 'select_program',
      me: destination.id,
      program: 'main',
      source,
    }, { idempotencyKey: newIdempotencyKey(), signal });
    return;
  }

  if (!destination.id || !Number.isSafeInteger(destination.cell) || destination.cell < 1) {
    throw new Error('Layout id and a positive 1-based cell position are required');
  }
  const { layout, etag } = await fetchLayoutWithEtag(client, destination.id, signal);
  abortIfNeeded(signal);
  if (!etag) throw new Error('A fresh layout ETag is required for an optimistic update');
  if (!record(layout.body) || !Array.isArray(layout.body.cells) || layout.body.cells.length === 0) {
    throw new Error('Unsafe layout shape: expected a non-empty cells array');
  }
  const cells: unknown[] = layout.body.cells;
  const target = destination.cell - 1;
  if (target >= cells.length) throw new Error('Destination cell is outside layout capacity');
  const bindings: Record<string, unknown>[] = [];
  let current = -1;
  for (const cell of cells) {
    if (!record(cell) || typeof cell.id !== 'string' || !cell.id || !record(cell.source)) throw new Error('Missing source');
    const binding = cell.source;
    if (typeof binding.input_id === 'string' && /^(?:layout|bus):/u.test(binding.input_id)) throw new Error('Nested routing is not supported');
    const managed = typeof binding.input_id === 'string' && binding.input_id.length > 0;
    const inline = typeof binding.kind === 'string' && binding.kind.length > 0;
    if (!managed && !inline) throw new Error('Unknown binding');
    const rect = cell.rect;
    const area = typeof cell.area === 'string' && cell.area.length > 0;
    if (area === record(rect) || (record(rect) && !['x', 'y', 'w', 'h'].every(key => Number.isFinite(rect[key])))) {
      throw new Error('Invalid cell placement');
    }
    if (binding.input_id === source) {
      if (current >= 0) throw new Error('Ambiguous duplicate source');
      current = bindings.length;
    }
    bindings.push(binding);
  }
  if (current === target) return;
  const promoted = current < 0 ? { input_id: source } : bindings.splice(current, 1)[0];
  if (!promoted) throw new Error('Missing binding');
  bindings.splice(target, 0, promoted);
  // This is a private GET result, never the editor cache. Reuse the document
  // and update only the affected bindings, never changing capacity or geometry.
  const end = current < 0 ? cells.length - 1 : Math.max(current, target);
  for (let i = current < 0 ? target : Math.min(current, target); i <= end; i++) {
    const cell = cells[i];
    if (!record(cell)) throw new Error('Invalid cell');
    cell.source = bindings[i];
  }
  const input: LayoutInput = { name: layout.name, body: layout.body };
  // Do not issue apply-layout: that switches the shared Program canvas.
  await updateLayout(client, destination.id, input, etag, signal);
}

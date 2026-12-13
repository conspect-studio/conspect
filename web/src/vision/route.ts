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
  if (!source) throw new Error('A source id is required');
  if (destination.kind === 'preview' || destination.kind === 'program') {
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

  if (destination.kind !== 'layout') throw new Error('Unsupported destination');
  if (!destination.id || !Number.isSafeInteger(destination.cell) || destination.cell < 1) {
    throw new Error('Layout id and a positive 1-based cell position are required');
  }
  const { layout, etag } = await fetchLayoutWithEtag(client, destination.id, signal);
  abortIfNeeded(signal);
  if (!etag) throw new Error('A fresh layout ETag is required for an optimistic update');
  if (!record(layout.body) || !Array.isArray(layout.body.cells) || layout.body.cells.length === 0) {
    throw new Error('Unsafe layout shape: expected a non-empty cells array');
  }
  const cells = layout.body.cells;
  if (destination.cell > cells.length) throw new Error('Destination cell is outside layout capacity');
  if (cells.some((cell) => {
    if (!record(cell) || !record(cell.source)) return true;
    const binding = cell.source;
    const hasManagedId = typeof binding.input_id === 'string' && binding.input_id.length > 0;
    const hasInlineKind = typeof binding.kind === 'string' && binding.kind.length > 0;
    if (!hasManagedId && !hasInlineKind) return true;
    const area = typeof cell.area === 'string' && cell.area.length > 0;
    if (area === record(cell.rect)) return true; // exactly one placement shape
    if (!area) {
      const rect = cell.rect as Record<string, unknown>;
      if (!['x', 'y', 'w', 'h'].every((key) => typeof rect[key] === 'number' && Number.isFinite(rect[key]))) return true;
    }
    return false;
  })) throw new Error('Unsafe layout shape: expected valid source bindings and exactly one valid cell placement');
  const sourceIndices = cells.flatMap((cell, index) => {
    const binding = (cell as Record<string, unknown>).source as Record<string, unknown>;
    return binding.input_id === source ? [index] : [];
  });
  if (sourceIndices.length > 1) throw new Error('Unsafe layout shape: source is duplicated');

  // Reorder only source-binding records, leaving each cell's geometry and other
  // properties attached to that cell. A new binding carries only the requested id.
  const bindings = cells.map((cell) => ({ ...((cell as Record<string, unknown>).source as Record<string, unknown>) }));
  const currentIndex = sourceIndices[0];
  const requestedBinding = currentIndex === undefined ? { input_id: source } : bindings[currentIndex]!;
  if (currentIndex !== undefined) bindings.splice(currentIndex, 1);
  bindings.splice(destination.cell - 1, 0, requestedBinding);
  const reorderedBindings = bindings.slice(0, cells.length);
  const changed = reorderedBindings.some((binding, index) => {
    const old = (cells[index] as Record<string, unknown>).source as Record<string, unknown>;
    return Object.keys(binding).length !== Object.keys(old).length
      || Object.keys(binding).some((key) => binding[key] !== old[key]);
  });
  if (!changed) return;
  const reordered = cells.map((cell, index) => ({ ...(cell as Record<string, unknown>), source: reorderedBindings[index] }));
  const input: LayoutInput = { name: layout.name, body: { ...layout.body, cells: reordered } };
  abortIfNeeded(signal);
  await updateLayout(client, destination.id, input, etag, signal);
  abortIfNeeded(signal);
  // The persisted resource is the routed state for layout destinations; do not
  // issue apply-layout here because that switches the shared Program canvas.
  abortIfNeeded(signal);
}

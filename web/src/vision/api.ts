import { inspectionFormat, readInspection } from './inspectionStream';
import { z } from 'zod';
import { createApiClient } from '../api/client';
import type { components } from '../api/types';

const coord = z.number().min(0).max(1);
const box = z.array(coord).length(4);
const strings = z.record(z.string(), z.string());
const record = z.object({
  ocr_skipped: z.boolean().optional(),
  fields: z.record(z.string(), z.string().nullable()).optional(),
  summary: z.string(),
  scene: strings,
  objects: z.array(
    z.object({
      id: z.int(),
      name: z.string(),
      bbox: box,
      score: z.number(),
      mask: z.array(z.array(coord)),
      attributes: strings,
    }),
  ),
  text: z.array(z.object({ string: z.string(), bbox: box, score: z.number() })),
  relations: z.array(z.object({ subject: z.int(), predicate: z.string(), object: z.int() })),
  events: z.array(z.string()),
  classification: z
    .object({ value: z.string().nullable(), probabilities: z.record(z.string(), z.number()) })
    .nullable(),
});
const moment = z.object({
  source: z.string(),
  epoch: z.string(),
  pts_ns: z.string().regex(/^-?\d+$/u),
  utc_ms: z.int(),
});
const inspection = moment.extend({ record, jpeg: z.union([z.string(), z.instanceof(Blob)]), token: z.string(), id: z.int().nullable() });
const hit = moment.extend({ id: z.int(), summary: z.string(), score: z.number().default(0) });
const detail = hit.extend({ record, model: z.string().optional() });
export type VisionRecord = z.infer<typeof record>;
export type Inspection = z.infer<typeof inspection>;
export type Hit = z.infer<typeof hit>;
export type Detail = z.infer<typeof detail>;
export type Moment = z.infer<typeof moment>;

const fastProfile = z.enum(['live', 'news', 'sport', 'people', 'compliance', 'describe']);
const fastResult = z.object({
  source: z.string(),
  active: z.boolean(),
  profile: fastProfile,
  phrase: z.string(),
  latest: z.object({
    pts_ns: z.string().regex(/^-?\d+$/u),
    epoch: z.string(),
    utc_ms: z.int(),
    objects: z.array(z.object({ label: z.string(), score: z.number(), box: z.tuple([coord, coord, coord, coord]), track_id: z.number().optional() })),
    people_masks: z.array(z.array(coord)).optional(),
    text: z.array(z.object({ text: z.string(), score: z.number(), box: z.tuple([coord, coord, coord, coord]) })),
    events: z.array(z.string()),
    alert: z.boolean(),
    description: z.string().optional(),
  }).optional(),
  diagnostics: z.object({
    model: z.string(), provider: z.string(), device: z.string(), vram_mb: z.number().optional(),
    p50_ms: z.number(), p95_ms: z.number(), fps: z.number(), dropped: z.number(), warm: z.boolean(), fallback: z.boolean(),
  }).optional(),
    jpeg: z.union([z.string(), z.instanceof(Blob)]).optional(),
});
export type FastProfile = z.infer<typeof fastProfile>;
export type FastResult = z.infer<typeof fastResult>;
type FastRequest = { op: 'fast' | 'monitor_start'; profile: FastProfile; phrase?: string } | { op: 'monitor_stop' | 'monitor_status' } | { op: 'monitor_save'; epoch: string; pts_ns: string };

async function fastRequest(source: string, body: FastRequest, signal: AbortSignal, onFrame: (jpeg: Blob) => void = () => undefined): Promise<FastResult> {
  const response: Response = await globalThis.fetch(`/api/v1/vision/${encodeURIComponent(source)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: `${inspectionFormat}, application/json` },
    body: JSON.stringify(body), signal, cache: 'no-store',
  });
  if (!response.ok) throw new VisionError(response.status);
  const expected = fastResult.extend({ source: z.literal(source) });
  const type = response.headers.get('content-type')?.split(';')[0];
  if (type === 'application/json') return expected.parse(await response.json());
  if (type !== inspectionFormat || !response.body) throw new VisionError(503);
  const { jpeg, result } = await readInspection(response.body, onFrame);
  if (!result || typeof result !== 'object') throw new VisionError(503);
  return expected.parse({ ...result, jpeg });
}

export function fastInspect(source: string, profile: FastProfile, phrase: string, signal: AbortSignal, onFrame?: (jpeg: Blob) => void): Promise<FastResult> {
  return fastRequest(source, { op: 'fast', profile, ...(phrase.trim() ? { phrase: phrase.trim() } : {}) }, signal, onFrame);
}

export function monitorStart(source: string, profile: FastProfile, phrase: string, signal: AbortSignal): Promise<FastResult> {
  return fastRequest(source, { op: 'monitor_start', profile, ...(phrase.trim() ? { phrase: phrase.trim() } : {}) }, signal);
}
export function monitorStop(source: string, signal: AbortSignal): Promise<FastResult> {
  return fastRequest(source, { op: 'monitor_stop' }, signal);
}
export function monitorStatus(source: string, signal: AbortSignal): Promise<FastResult> {
  return fastRequest(source, { op: 'monitor_status' }, signal);
}
export async function monitorSave(source: string, epoch: string, pts_ns: string, signal: AbortSignal): Promise<number> {
  return z.object({ source: z.literal(source), id: z.int() }).parse(await request(source, { op: 'monitor_save', epoch, pts_ns }, signal)).id;
}

export class VisionError extends Error {
  constructor(readonly status: number) {
    super(`Vision: ${String(status)}`);
  }
}

async function request(
  source: string,
  body: components['schemas']['VisionRequest'] | FastRequest,
  signal: AbortSignal,
): Promise<unknown> {
  if ('op' in body && ['fast', 'monitor_start', 'monitor_stop', 'monitor_status', 'monitor_save'].includes(body.op)) {
    const { data, response } = await createApiClient().POST('/api/v1/vision/{id}', {
      params: { path: { id: source } },
      // Fast/monitor operations exist on the server but not in the published OpenAPI yet.
      // eslint-disable-next-line @typescript-eslint/no-unsafe-type-assertion
      body: body as components['schemas']['VisionRequest'],
      signal,
      cache: 'no-store',
    });
    if (!response.ok) throw new VisionError(response.status);
    z.object({ source: z.literal(source) }).parse(data);
    return data;
  }
  if (!('op' in body) || !['inspect', 'save', 'search', 'get', 'clear', 'segment'].includes(body.op)) {
    throw new VisionError(400);
  }
  const { data, response } = await createApiClient().POST('/api/v1/vision/{id}', {
    params: { path: { id: source } },
    // The runtime guard above proves this operation belongs to the generated enum.
    // eslint-disable-next-line @typescript-eslint/no-unsafe-type-assertion
    body: body as components['schemas']['VisionRequest'], signal, cache: 'no-store',
  });
  if (!response.ok) throw new VisionError(response.status);
  z.object({ source: z.literal(source) }).parse(data);
  return data;
}

export async function inspect(
  source: string,
  labels: string[],
  save: boolean,
  signal: AbortSignal,
  fields = false,
  language = 'en',
  onFrame: (picture: Blob) => void = () => undefined,
  skipOcr = false,
): Promise<Inspection> {
  const { response } = await createApiClient().POST('/api/v1/vision/{id}', {
    params: { path: { id: source } },
    body: { op: 'inspect', labels, save, fields, language, ...(skipOcr ? { skip_ocr: true } : {}) },
    signal,
    cache: 'no-store',
    headers: { Accept: inspectionFormat },
    parseAs: 'stream',
  });
  if (!response.ok) throw new VisionError(response.status);
  const schema = inspection.extend({ source: z.literal(source) });
  const type = response.headers.get('content-type')?.split(';')[0];
  // A previous server can answer JSON. Never replay a POST (watch can save).
  if (type === 'application/json') return schema.parse(await response.json());
  if (type !== inspectionFormat || !response.body) throw new VisionError(503);
  const { jpeg, result } = await readInspection(response.body, onFrame);
  if (!result || typeof result !== 'object') throw new VisionError(503);
  if ('status' in result && typeof result.status === 'number') throw new VisionError(result.status);
  return schema.parse({ ...result, jpeg });
}
export async function saveInspection(source: string, token: string, signal: AbortSignal): Promise<number> {
  return z.object({ id: z.int() }).parse(await request(source, { op: 'save', token }, signal)).id;
}
export async function searchMetadata(
  source: string,
  query: string,
  semantic: boolean,
  startMs: number | undefined,
  endMs: number | undefined,
  signal: AbortSignal,
): Promise<Hit[]> {
  const reply = await request(
    source,
    { op: 'search', query, semantic, start_ms: startMs ?? null, end_ms: endMs ?? null },
    signal,
  );
  return z.object({ hits: z.array(hit.extend({ source: z.literal(source) })) }).parse(reply).hits;
}
export async function getMetadata(source: string, id: number, signal: AbortSignal): Promise<Detail> {
  return detail.extend({ id: z.literal(id) }).parse(await request(source, { op: 'get', id }, signal));
}
export async function clearMetadata(source: string, signal: AbortSignal): Promise<number> {
  return z.object({ deleted: z.int() }).parse(await request(source, { op: 'clear' }, signal)).deleted;
}

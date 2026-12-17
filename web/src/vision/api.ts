import { inspectionFormat, readInspection } from './inspectionStream';
import { z } from 'zod';
import { createApiClient } from '../api/client';
import type { components } from '../api/types';

const coord = z.number().min(0).max(1000);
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

export class VisionError extends Error {
  constructor(readonly status: number) {
    super(`Vision: ${String(status)}`);
  }
}

async function request(
  source: string,
  body: components['schemas']['VisionRequest'],
  signal: AbortSignal,
): Promise<unknown> {
  const { data, response } = await createApiClient().POST('/api/v1/vision/{id}', {
    params: { path: { id: source } },
    body,
    signal,
    cache: 'no-store',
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

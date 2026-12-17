import type { MultiviewApiClient } from './client';
import type { components } from './types';
import { OperationApiError } from './operations';

export type BusAddress = components['schemas']['Bus'];
export type BusEntry = components['schemas']['BusEntry'];

export function busAddressKey(address: BusAddress): string {
  const { node, producer, plane, track, tap } = address;
  const { kind } = producer;
  const owner = kind === 'cell' ? { kind, layout: producer.layout, cell: producer.cell }
    : kind === 'delay' ? { kind, id: producer.id, ticks: producer.ticks }
      : { kind, id: producer.id };
  const stage = tap?.stage ?? 'auto';
  return JSON.stringify({ node, producer: owner, plane, track: track ?? undefined,
    tap: tap?.stage === 'derived' ? { stage, key: tap.key } : { stage } });
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function isBusAddress(value: unknown): value is BusAddress {
  if (!isRecord(value) || typeof value.node !== 'string' || typeof value.plane !== 'string') return false;
  if (!['video', 'audio', 'subtitle', 'event', 'metadata', 'timecode'].includes(value.plane)) return false;
  const { producer, tap, track } = value;
  if (track != null && typeof track !== 'string') return false;
  if (!isRecord(producer)) return false;
  switch (producer.kind) {
    case 'cell':
      if (typeof producer.layout !== 'string' || typeof producer.cell !== 'string') return false;
      break;
    case 'delay':
      if (typeof producer.id !== 'string' || typeof producer.ticks !== 'number' || !Number.isSafeInteger(producer.ticks) || producer.ticks <= 0) return false;
      break;
    case 'source': case 'layout': case 'mixer': case 'output':
      if (typeof producer.id !== 'string') return false;
      break;
    default: return false;
  }
  if (tap === undefined) return true;
  if (!isRecord(tap)) return false;
  return tap.stage === 'derived' ? typeof tap.key === 'string'
    : tap.stage === 'auto' || tap.stage === 'original' || tap.stage === 'formatted' || tap.stage === 'encoded';
}

function isPictureWork(value: unknown): value is components['schemas']['PictureWork'] {
  if (!isRecord(value)) return false;
  const history = value.history;
  if (history != null && (!isRecord(history) || !['reserved_bytes', 'copied_bytes', 'reused', 'missing_reads', 'exhausted', 'incompatible'].every((key) => {
    const count = history[key];
    return typeof count === 'number' && Number.isSafeInteger(count) && count >= (key === 'reserved_bytes' ? 1 : 0);
  }))) return false;
  return ['tick', 'width', 'height', 'published', 'fitted', 'reused', 'shared_cells', 'box_blits', 'forwarded', 'baked'].every((key) => {
    const count = value[key];
    return typeof count === 'number' && Number.isSafeInteger(count) && count >= (key === 'width' || key === 'height' ? 1 : 0);
  });
}

function isFormattedVideo(value: unknown): value is components['schemas']['FormattedVideo'] {
  if (!isRecord(value)) return false;
  return ['tick', 'width', 'height', 'submitted'].every((key) => {
    const field = value[key];
    return typeof field === 'number' && Number.isSafeInteger(field) && field >= (key === 'tick' ? 0 : 1);
  });
}

function isEncodedVideoWork(value: unknown): value is components['schemas']['EncodedVideoWork'] {
  if (!isRecord(value)) return false;
  const { windows, packets, bytes, keyframes } = value;
  return typeof windows === 'number' && Number.isSafeInteger(windows) && windows > 0
    && typeof packets === 'number' && Number.isSafeInteger(packets) && packets >= windows
    && typeof bytes === 'number' && Number.isSafeInteger(bytes) && bytes >= packets
    && typeof keyframes === 'number' && Number.isSafeInteger(keyframes) && keyframes >= 0 && keyframes <= packets;
}

function parseBusEntry(value: unknown): BusEntry | undefined {
  if (!isRecord(value) || !isBusAddress(value.address) || typeof value.label !== 'string' || typeof value.selectable !== 'boolean' || !Array.isArray(value.consumers) || !value.consumers.every(isBusAddress)) return undefined;
  const video = value.address.producer.kind === 'output' && value.address.plane === 'video';
  const stage = value.address.tap?.stage ?? 'auto';
  return { address: value.address, label: value.label, selectable: value.selectable, consumers: value.consumers,
    ...(video && stage === 'formatted' && isFormattedVideo(value.formatted) ? { formatted: value.formatted } : {}),
    ...(video && stage === 'encoded'
      && isEncodedVideoWork(value.encoded) ? { encoded: value.encoded } : {}),
    ...(video && stage === 'auto' && isPictureWork(value.work) ? { work: value.work } : {}) };
}

export async function getBuses(client: MultiviewApiClient): Promise<readonly BusEntry[]> {
  const { data, response, error } = await client.GET('/api/v1/buses');
  if (error !== undefined) throw new OperationApiError(error.detail ?? error.title, response.status, error.detail ?? undefined);
  if (!response.ok) throw new OperationApiError(response.statusText);
  const body: unknown = data;
  if (!isRecord(body) || !Array.isArray(body.buses)) throw new OperationApiError('The server returned an unexpected bus inventory.');
  const buses = body.buses.map(parseBusEntry);
  if (buses.some((bus) => bus === undefined)) throw new OperationApiError('The server returned an invalid bus address.');
  return buses.filter((bus): bus is BusEntry => bus !== undefined);
}

export type ReturnPatch = components['schemas']['ReturnPatch'];
export type ReturnPlan = components['schemas']['ReturnPlan'];
export type ReturnStatus = components['schemas']['ReturnStatus'];

function checkPlan(data: unknown, patch: ReturnPatch): ReturnPlan {
  if (!isRecord(data) || !isFormattedVideo(data.sample) || data.change_class !== 1
    || typeof data.submission_enabled !== 'boolean' || typeof data.review !== 'string' || !/^[a-f0-9]{64}$/.test(data.review)
    || !Number.isSafeInteger(data.end_tick) || data.end_tick !== data.sample.tick + patch.duration
    || !Number.isSafeInteger(data.history_bytes) || data.history_bytes !== data.sample.width * data.sample.height * 1.5 * (patch.delay + 2)) {
    throw new OperationApiError('Invalid return plan.');
  }
  return { sample: data.sample, review: data.review, change_class: 1, submission_enabled: data.submission_enabled,
    end_tick: data.end_tick, history_bytes: data.history_bytes };
}

function checkStatus(data: unknown, id?: string): ReturnStatus {
  if (!isRecord(data) || typeof data.operation_id !== 'string' || !/^[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}$/.test(data.operation_id)
    || (id !== undefined && data.operation_id !== id) || typeof data.finished !== 'boolean'
    || (data.applied_tick != null && (typeof data.applied_tick !== 'number' || !Number.isSafeInteger(data.applied_tick) || data.applied_tick < 0))) {
    throw new OperationApiError('Invalid return operation.');
  }
  return { operation_id: data.operation_id, finished: data.finished, applied_tick: data.applied_tick ?? null };
}

// openapi-fetch consumes the problem body. Only the actual HTTP status
// determines whether a failed submission can be safely classified.
function returnProblem(response: Response, error: unknown): OperationApiError {
  const problem = isRecord(error) ? error : {};
  return new OperationApiError(typeof problem.title === 'string' ? problem.title : response.statusText,
    response.status, typeof problem.detail === 'string' ? problem.detail : undefined,
    typeof problem.type === 'string' ? problem.type : undefined);
}

export async function planReturn(client: MultiviewApiClient, body: ReturnPatch): Promise<ReturnPlan> {
  const { data, response, error } = await client.POST('/api/v1/buses/returns/plan', { body });
  if (response.status !== 200) throw returnProblem(response, error);
  return checkPlan(data, body);
}

export async function applyReturn(client: MultiviewApiClient, body: ReturnPatch, plan: ReturnPlan, key: string): Promise<ReturnStatus> {
  if (!checkPlan(plan, body).submission_enabled || !key) throw new OperationApiError('Return not enabled.');
  const { data, response, error } = await client.POST('/api/v1/buses/returns', {
    body, params: { header: { 'If-Match': `"${plan.review}"`, 'Idempotency-Key': key } },
  });
  if (response.status !== 202) throw returnProblem(response, error);
  return checkStatus(data);
}

export async function getReturn(client: MultiviewApiClient, id: string): Promise<ReturnStatus> {
  const { data, response } = await client.GET('/api/v1/buses/returns/{id}', { params: { path: { id } } });
  if (response.status !== 200) throw new OperationApiError(response.statusText, response.status);
  return checkStatus(data, id);
}

export async function cancelReturn(client: MultiviewApiClient, id: string): Promise<ReturnStatus> {
  const { data, response } = await client.DELETE('/api/v1/buses/returns/{id}', { params: { path: { id } } });
  if (response.status !== 200) throw new OperationApiError(response.statusText, response.status);
  const status = checkStatus(data, id);
  if (!status.finished) throw new OperationApiError('Return not released.');
  return status;
}

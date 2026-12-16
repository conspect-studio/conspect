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

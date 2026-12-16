import type { MultiviewApiClient } from './client';
import type { components } from './types';
import { OperationApiError } from './operations';

export type BusAddress = components['schemas']['Bus'];
export type BusEntry = components['schemas']['BusEntry'];

export function busAddressKey(address: BusAddress): string {
  return JSON.stringify(address);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function isBusAddress(value: unknown): value is BusAddress {
  if (!isRecord(value) || typeof value.node !== 'string' || typeof value.plane !== 'string') return false;
  return isRecord(value.producer) && typeof value.producer.kind === 'string' && isRecord(value.tap) && typeof value.tap.stage === 'string';
}

function parseBusEntry(value: unknown): BusEntry | undefined {
  if (!isRecord(value) || !isBusAddress(value.address) || typeof value.label !== 'string' || typeof value.selectable !== 'boolean' || !Array.isArray(value.consumers) || !value.consumers.every(isBusAddress)) return undefined;
  return { address: value.address, label: value.label, selectable: value.selectable, consumers: value.consumers };
}

export async function getBuses(client: MultiviewApiClient): Promise<readonly BusEntry[]> {
  const { data, response } = await client.GET('/api/v1/buses');
  if (!response.ok) throw new OperationApiError(response.statusText);
  const body: unknown = data;
  if (!isRecord(body) || !Array.isArray(body.buses)) throw new OperationApiError('The server returned an unexpected bus inventory.');
  const buses = body.buses.map(parseBusEntry);
  if (buses.some((bus) => bus === undefined)) throw new OperationApiError('The server returned an invalid bus address.');
  return buses.filter((bus): bus is BusEntry => bus !== undefined);
}

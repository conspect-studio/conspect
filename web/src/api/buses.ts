// Media-fabric bus inventory reads. The endpoint is intentionally pending in
// the generated API until the control-plane OpenAPI is regenerated.
import { apiUrl, buildHeaders, OperationApiError, readProblem } from './operations';
import type { RequestOptions } from './operations';

export interface BusAddress {
  readonly node: string;
  readonly producer: { readonly kind: string; readonly id?: string; readonly layout?: string; readonly cell?: string; readonly ticks?: number };
  readonly plane: string;
  readonly track?: string;
  readonly tap: { readonly stage: string; readonly key?: string } | 'auto' | 'original' | 'formatted' | 'encoded';
}

export function busAddressKey(address: BusAddress): string {
  return JSON.stringify(address);
}

export interface BusEntry {
  readonly address: BusAddress;
  readonly label: string;
  readonly consumers: readonly BusAddress[];
  readonly selectable: boolean;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function isBusAddress(value: unknown): value is BusAddress {
  if (!isRecord(value) || typeof value.node !== 'string' || typeof value.plane !== 'string') return false;
  return isRecord(value.producer) && typeof value.producer.kind === 'string' && (typeof value.tap === 'string' || (isRecord(value.tap) && typeof value.tap.stage === 'string'));
}

function parseBusEntry(value: unknown): BusEntry | undefined {
  if (!isRecord(value) || !isBusAddress(value.address) || typeof value.label !== 'string' || typeof value.selectable !== 'boolean' || !Array.isArray(value.consumers) || !value.consumers.every(isBusAddress)) return undefined;
  return { address: value.address, label: value.label, selectable: value.selectable, consumers: value.consumers };
}

export async function getBuses(options: RequestOptions = {}): Promise<readonly BusEntry[]> {
  const response = await fetch(apiUrl(options, '/api/v1/buses'), { headers: buildHeaders(options, false) });
  if (!response.ok) throw await readProblem(response);
  const body: unknown = await response.json();
  if (!isRecord(body) || !Array.isArray(body.buses)) throw new OperationApiError('The server returned an unexpected bus inventory.');
  const buses = body.buses.map(parseBusEntry);
  if (buses.some((bus) => bus === undefined)) throw new OperationApiError('The server returned an invalid bus address.');
  return buses.filter((bus): bus is BusEntry => bus !== undefined);
}

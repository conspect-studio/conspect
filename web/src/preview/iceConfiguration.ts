import { ICE_GATHER_TIMEOUT_MS } from './awaitIceGathering';

// Leave enough validity for the entire bounded gather and signaling round trip.
export const ICE_EXPIRY_MARGIN_MS = ICE_GATHER_TIMEOUT_MS + 15_000;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}
function isUrls(value: unknown): value is string[] {
  return Array.isArray(value) && value.length > 0 && value.length <= 8 && value.every((url: unknown) => typeof url === 'string' && /^turns:[a-zA-Z0-9.-]{1,253}:443\?transport=tcp$/.test(url));
}

function invalid(): never {
  // Never include the response: it contains short-lived credentials.
  throw new Error('Invalid or expired ICE configuration');
}

/** Validate the issuer response at the browser boundary, not the admin URL allowlist. */
export function validateIceConfiguration(value: unknown, now = Date.now()): RTCConfiguration {
  if (!isRecord(value)) return invalid();
  const record = value;
  if (!Array.isArray(record.iceServers) || record.iceServers.length > 1) return invalid();
  const servers: RTCIceServer[] = record.iceServers.map((item: unknown) => {
    if (!isRecord(item)) return invalid();
    const server = item;
    if (!isUrls(server.urls)) return invalid();
    if (typeof server.username !== 'string' || !server.username.trim() ||
        typeof server.credential !== 'string' || !server.credential.trim()) return invalid();
    return { urls: [...server.urls], username: server.username, credential: server.credential };
  });
  // The issuer supplies RFC3339 expires_at, including explicit host-only mode.
  const expiry = typeof record.expires_at === 'string' ? Date.parse(record.expires_at) : NaN;
  if (!Number.isFinite(expiry) || expiry <= now + ICE_EXPIRY_MARGIN_MS) return invalid();
  return { iceServers: servers, iceTransportPolicy: 'all' };
}

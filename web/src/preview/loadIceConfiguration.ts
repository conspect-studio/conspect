import { createApiClient } from '../api/client';
import type { components } from '../api/schema';

/** Only documented same-origin preview routes may request browser credentials. */
export async function loadIceConfiguration(endpoint: string, signal: AbortSignal): Promise<components['schemas']['IceConfig']> {
  const client = createApiClient();
  const options = { signal, cache: 'no-store' as const, redirect: 'error' as const };
  if (endpoint === '/api/v1/preview/program/whep') {
    const { data, response } = await client.GET('/api/v1/preview/program/ice-config', options);
    if (!response.ok || data === undefined) throw new Error('ICE configuration request failed');
    return data;
  }
  const input = /^\/api\/v1\/preview\/inputs\/([^/]+)\/whep$/.exec(endpoint);
  if (input?.[1] !== undefined) {
    const id = decodeURIComponent(input[1]);
    if (id === '.' || id === '..' || /[/\\?#]/.test(id)) throw new Error('Invalid ICE scope');
    const { data, response } = await client.GET('/api/v1/preview/inputs/{id}/ice-config', {
      ...options, params: { path: { id } },
    });
    if (!response.ok || data === undefined) throw new Error('ICE configuration request failed');
    return data;
  }
  // Do not guess an output token/authorization route or silently downgrade it.
  throw new Error('ICE configuration is unavailable for this preview scope');
}

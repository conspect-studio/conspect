import { afterEach, expect, it, vi } from 'vitest';
import { loadIceConfiguration } from './loadIceConfiguration';
import { setStoredToken } from '../api/token';

afterEach(() => { vi.unstubAllGlobals(); setStoredToken(''); });
it.each([
  ['/api/v1/preview/program/whep', '/api/v1/preview/program/ice-config'],
  ['/api/v1/preview/inputs/source%20one/whep', '/api/v1/preview/inputs/source%20one/ice-config'],
])('uses the authenticated generated client for %s', async (endpoint, expected) => {
  setStoredToken('test-token');
  const data = { iceServers: [], expires_at: new Date(Date.now() + 300_000).toISOString(), ttl_seconds: 300 };
  const fetchImpl = vi.fn<typeof fetch>().mockResolvedValue(Response.json(data));
  vi.stubGlobal('fetch', fetchImpl);
  await expect(loadIceConfiguration(endpoint, new AbortController().signal)).resolves.toEqual(data);
  const request = fetchImpl.mock.calls[0]?.[0];
  expect(request).toBeInstanceOf(Request);
  if (!(request instanceof Request)) throw new Error('Expected Request');
  expect(new URL(request.url).pathname).toBe(expected);
  expect(request.headers.get('Authorization')).toBe('Bearer test-token');
  expect(request.cache).toBe('no-store');
  expect(request.redirect).toBe('error');
});
it('rejects issuer errors and unsupported endpoints without leaking response bodies', async () => {
  const fetchImpl = vi.fn<typeof fetch>().mockResolvedValue(Response.json({ secret: 'not-for-display' }, { status: 503 }));
  vi.stubGlobal('fetch', fetchImpl);
  await expect(loadIceConfiguration('/api/v1/preview/program/whep', new AbortController().signal)).rejects.toThrow('ICE configuration request failed');
  fetchImpl.mockClear();
  await expect(loadIceConfiguration('https://other.example/whep', new AbortController().signal)).rejects.toThrow('unavailable');
  expect(fetchImpl).not.toHaveBeenCalled();
});

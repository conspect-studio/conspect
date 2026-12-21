import { expect, it } from 'vitest';
import { ICE_EXPIRY_MARGIN_MS, validateIceConfiguration } from './iceConfiguration';

const now = Date.now();
const valid = (): object => ({
  iceServers: [{ urls: ['turns:relay.example:443?transport=tcp'], username: 'temporary', credential: 'temporary' }],
  expires_at: new Date(now + 300_000).toISOString(),
});
it('keeps normal all-candidate policy and accepts explicit empty host-only config', () => {
  expect(validateIceConfiguration(valid(), now).iceTransportPolicy).toBe('all');
  expect(validateIceConfiguration({ iceServers: [], expires_at: new Date(Date.now() + 300_000).toISOString() }, now)).toEqual({ iceServers: [], iceTransportPolicy: 'all' });
});
it.each([undefined, {}, { iceServers: null }, { iceServers: [{}] }, { iceServers: [{ urls: ['https://relay.example'] }] }])('rejects malformed responses without including credentials', (value) => {
  expect(() => validateIceConfiguration(value, now)).toThrow('Invalid or expired ICE configuration');
});
it('rejects missing TURN credentials and insufficient expiry runway', () => {
  expect(() => validateIceConfiguration({ ...valid(), iceServers: [{ urls: ['turn:relay.example'] }] }, now)).toThrow();
  for (const expires_at of [null, 'invalid', new Date(now - 1).toISOString(), new Date(now + ICE_EXPIRY_MARGIN_MS).toISOString()]) {
    expect(() => validateIceConfiguration({ ...valid(), expires_at }, now)).toThrow();
  }
});

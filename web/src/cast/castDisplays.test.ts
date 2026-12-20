import { describe, expect, it } from 'vitest';

import { unescapeDnsName } from './castDisplays';

describe('unescapeDnsName', () => {
  it('decodes decimal and character escapes', () => {
    expect(unescapeDnsName('Living\\032Room')).toBe('Living Room');
    expect(unescapeDnsName('a\\.b')).toBe('a.b');
  });
  it('keeps an escaped backslash literal instead of decoding the digits after it', () => {
    expect(unescapeDnsName('a\\\\032')).toBe('a\\032');
  });
});

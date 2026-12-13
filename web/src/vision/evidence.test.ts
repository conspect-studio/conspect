import { describe, expect, it } from 'vitest';
import { Evidence, containsPhrase } from './evidence';

describe('visual route evidence', () => {
  it('matches whole consecutive words, never a substring or a pattern', () => {
    expect(containsPhrase('LIVE: BREAKING\nNEWS!', 'Breaking news')).toBe(true);
    expect(containsPhrase('Breaking newsletter', 'Breaking News')).toBe(false);
    expect(containsPhrase('breaking fake news', 'breaking news')).toBe(false);
    expect(containsPhrase('anything', '.*')).toBe(false);
  });
  it('requires both clocks to reach the threshold and sustained absence before another take', () => {
    const e = new Evidence(3000);
    for (const t of [0, 1000, 2000, 3000]) expect(e.observe(t, t * 0.9, true)).toBe(false);
    expect(e.observe(4000, 3600, true)).toBe(true);
    e.interrupt();
    e.observe(5000, 5000, false);
    for (let t = 6000; t <= 10000; t += 1000) expect(e.observe(t, t, true)).toBe(false);
    for (let t = 11000; t <= 14000; t += 1000) e.observe(t, t, false);
    for (let t = 15000; t < 18000; t += 1000) expect(e.observe(t, t, true)).toBe(false);
    expect(e.observe(18000, 18000, true)).toBe(true);
  });
  it('resets on missed samples, repeated frames, backwards jumps and stalls', () => {
    for (const [wall, frame, match] of [[3000, 3000, false], [3000, 2000, true], [3000, 1, true], [5000, 5000, true]] as const) {
      const e = new Evidence(3000);
      for (const t of [0, 1000, 2000]) e.observe(t, t, true);
      expect(e.observe(wall, frame, match)).toBe(false);
      expect(e.observe(wall + 1000, wall + 1000, true)).toBe(false);
    }
  });
});

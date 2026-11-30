import { describe, expect, it } from 'vitest';

import { flagFor, formatBitrate, formatSigned, languageOf, previewPathFor } from './castFormat';
import { chromeVersion, dbToFill, droppedPercent, parseNerd, redactId } from './castNerd';
import { parseReceiverReport } from './castReport';

describe('parseNerd', () => {
  it('is null when absent or not an object', () => {
    expect(parseNerd(undefined)).toBeNull();
    expect(parseNerd('x')).toBeNull();
    expect(parseReceiverReport({ state: 'playing' })?.nerd).toBeNull();
  });

  it('parses the agreed v1 schema and drops garbage', () => {
    const report = parseReceiverReport({
      state: 'playing',
      nerd: {
        v: 1, rung: 'moq', rung_mode: 'lock', rtt_ms: 12, latency_ms: { median: 240, p95: 400 },
        buffer_s: { video: 1.5, audio: 'bad' }, bitrate_bps: { video: 4_000_000 }, res: { w: 1920, h: 1080, fps: 29.97 },
        frames: { decoded: 900, dropped: 9, stalls: 1 }, avsync_ms: 40, codec: { video: 'avc1.640028' },
        levels_db: [{ id: 1, peak: -6, rms: -20 }, { nope: true }],
        steps: [{ at_ms: 5, from: 'srt', to: 'hls', reason: 'stall' }, 7],
        env: { chrome: '126.0.1', wt: true }, nonsense: 1,
      },
    });
    const n = report?.nerd;
    expect(n).toMatchObject({ rung: 'moq', rungMode: 'locked', rttMs: 12, latencyMedianMs: 240, bufferVideoS: 1.5, bufferAudioS: null, width: 1920, avsyncMs: 40, wt: true });
    expect(n?.levels).toEqual([{ id: 1, peakDb: -6, rmsDb: -20 }]);
    expect(n?.steps).toEqual([{ atMs: 5, from: 'srt', to: 'hls', reason: 'stall' }]);
    expect(droppedPercent(n!)).toBeCloseTo(0.99, 1);
  });

  it('bounds steps and levels', () => {
    const n = parseNerd({ steps: Array.from({ length: 20 }, (_, i) => ({ at_ms: i })), levels_db: Array.from({ length: 20 }, (_, i) => ({ id: i })) });
    expect(n?.steps).toHaveLength(8);
    expect(n?.levels).toHaveLength(8);
  });

  it('helpers', () => {
    expect(dbToFill(-60)).toBe(0);
    expect(dbToFill(0)).toBe(1);
    expect(dbToFill(null)).toBe(0);
    expect(redactId('abcdef123456')).toBe('abcd…56');
    expect(chromeVersion('Mozilla/5.0 CrKey/1.56 Chrome/126.0.6478.0')).toBe('126.0.6478.0');
  });
});

describe('castFormat', () => {
  it('formats', () => {
    expect(formatBitrate(4_200_000)).toBe('4.2 Mb/s');
    expect(formatBitrate(null)).toBe('—');
    expect(formatSigned(40)).toBe('+40 ms');
    expect(languageOf('eng')).toBe('en');
    expect(flagFor('en-AU')).toBe('🇦🇺');
    expect(flagFor('xx')).toBeNull();
    expect(previewPathFor({ source: 'a b' })).toBe('/api/v1/preview/inputs/a%20b.jpg');
    expect(previewPathFor({ layout: 'l' })).toBeNull();
  });
});

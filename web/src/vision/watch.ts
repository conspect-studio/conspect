import { createApiClient } from '../api/client';
import type { MultiviewApiClient } from '../api/client';
import { getStoredToken } from '../api/token';
import { Evidence, containsPhrase, maxGap } from './evidence';
import { sharePicture } from './thumbnails';
import { routeMatch } from './route';
import type { Destination } from './route';

export interface Rule {
  sources: readonly string[];
  phrase: string;
  seconds: number;
  top: number;
  height: number;
  destination: Destination;
  live: boolean;
}
export interface Observation {
  source: string;
  text: string;
  state: 'unavailable' | 'absent' | 'matching' | 'qualified' | 'submitted' | 'slow';
  elapsed: number;
}

async function sample(client: MultiviewApiClient, source: string, signal: AbortSignal): Promise<{ jpeg: Blob; frame: number } | undefined> {
  const { data, response } = await client.GET('/api/v1/preview/inputs/{id}', {
    params: { path: { id: `${source}.jpg` } }, parseAs: 'blob', signal, cache: 'no-store',
  });
  signal.throwIfAborted();
  if (response.status === 503) { sharePicture(source, null); return undefined; }
  if (!response.ok || !data) throw new Error('preview');
  sharePicture(source, URL.createObjectURL(data));
  const stamp = response.headers.get('x-multiview-frame-ns');
  if (stamp === null || !/^\d{1,20}$/u.test(stamp)) return undefined;
  return { jpeg: data, frame: Number(stamp) / 1e6 };
}

/** Only one sample or action in flight. Never replay missed polls after a stall. */
export async function watch(rule: Rule, signal: AbortSignal, report: (item: Observation) => void): Promise<void> {
  const client = createApiClient();
  const token = getStoredToken();
  const check = (): void => {
    signal.throwIfAborted();
    if (document.hidden || token !== getStoredToken()) throw new Error('session');
  };
  const { createReader } = await import('./ocr');
  check();
  const reader = await createReader(signal);
  const inputs = rule.sources.map(source => ({ source, history: new Evidence(rule.seconds * 1000) }));
  const clear = (): void => { for (const { source } of inputs) sharePicture(source, undefined); };
  try {
    check();
    for (const { source } of inputs) sharePicture(source, null);
    signal.addEventListener('abort', clear, { once: true });
    while (!signal.aborted) {
      for (const { source, history } of inputs) {
        check();
        const start = performance.now();
        const still = await sample(client, source, AbortSignal.any([signal, AbortSignal.timeout(5000)]));
        check();
        const text = still ? await reader.read(still.jpeg, rule.top, rule.height) : '';
        check();
        const took = performance.now() - start;
        if (!still || took > maxGap) {
          history.interrupt();
          report({ source, text: '', state: still ? 'slow' : 'unavailable', elapsed: 0 });
        } else {
          const match = containsPhrase(text, rule.phrase);
          const qualified = history.observe(start, still.frame, match);
          if (qualified && rule.live) {
            await routeMatch(client, rule.destination, source, AbortSignal.any([signal, AbortSignal.timeout(5000)]));
            check();
          }
          const state = qualified ? (rule.live ? 'submitted' : 'qualified') : (match ? 'matching' : 'absent');
          report({ source, text: text.trim().slice(0, 160), state, elapsed: match ? history.elapsed : 0 });
        }
        const remaining = 1000 / inputs.length - (performance.now() - start);
        if (remaining > 0) await new Promise<void>(resolve => { setTimeout(resolve, remaining); });
      }
    }
  } finally {
    signal.removeEventListener('abort', clear);
    if (!signal.aborted) clear();
    reader.close();
  }
}

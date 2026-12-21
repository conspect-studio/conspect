import { useEffect, useState } from 'react';
import { validateIceConfiguration } from './iceConfiguration';

export type IceConfigurationLoader = (endpoint: string, signal: AbortSignal) => Promise<unknown>;
type ConfigurationState =
  | { readonly status: 'loading' }
  | { readonly status: 'failed' }
  | { readonly status: 'ready'; readonly rtcConfig: RTCConfiguration };

/** Per-attempt, memory-only credentials. No query cache, persistence, or stale fallback. */
export function useIceConfiguration(endpoint: string, load: IceConfigurationLoader): ConfigurationState {
  const [result, setResult] = useState<{ endpoint: string; state: ConfigurationState }>();
  useEffect(() => {
    const abort = new AbortController();
    const timeout = window.setTimeout(() => {
      abort.abort();
      setResult({ endpoint, state: { status: 'failed' } });
    }, 10_000);
    void load(endpoint, abort.signal).then((value) => {
      if (abort.signal.aborted) return;
      const rtcConfig = validateIceConfiguration(value);
      setResult({ endpoint, state: { status: 'ready', rtcConfig } });
    }).catch(() => {
      if (!abort.signal.aborted) setResult({ endpoint, state: { status: 'failed' } });
    }).finally(() => { window.clearTimeout(timeout); });
    return (): void => { window.clearTimeout(timeout); abort.abort(); };
  }, [endpoint, load]);
  return result?.endpoint === endpoint ? result.state : { status: 'loading' };
}

import { useCallback, useSyncExternalStore } from 'react';

// Only watched tiles subscribe to picture updates. A subscriber never owns a URL.
// `undefined` resumes the ordinary poll; null waits for the first shared picture.
const pictures = new Map<string, string | null>();
const listeners = new Map<string, Set<() => void>>();

export function sharePicture(source: string, url: string | null | undefined): void {
  const old = pictures.get(source);
  if (old === url) return;
  if (old) URL.revokeObjectURL(old);
  if (url === undefined) pictures.delete(source);
  else pictures.set(source, url);
  listeners.get(source)?.forEach(notify => { notify(); });
}

export function useSharedPicture(source: string): string | null | undefined {
  const subscribe = useCallback((notify: () => void) => {
    const set = listeners.get(source) ?? new Set<() => void>();
    listeners.set(source, set);
    set.add(notify);
    return () => {
      set.delete(notify);
      if (set.size === 0) listeners.delete(source);
    };
  }, [source]);
  return useSyncExternalStore(subscribe, () => pictures.get(source));
}

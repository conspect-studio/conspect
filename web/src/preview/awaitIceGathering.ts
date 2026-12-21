/** Vanilla ICE cannot send a partial offer: allow cold TURN TLS, then fail closed. */
export const ICE_GATHER_TIMEOUT_MS = 15_000;

type GatheringPeer = Pick<RTCPeerConnection, 'iceGatheringState' | 'addEventListener' | 'removeEventListener'>;

export function awaitIceGathering(pc: GatheringPeer, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted === true) return Promise.reject(new DOMException('Aborted', 'AbortError'));
  if (pc.iceGatheringState === 'complete') return Promise.resolve();
  return new Promise<void>((resolve, reject) => {
    const finish = (error?: Error): void => {
      clearTimeout(timer);
      pc.removeEventListener('icegatheringstatechange', onChange);
      signal?.removeEventListener('abort', onAbort);
      if (error === undefined) resolve();
      else reject(error);
    };
    const onChange = (): void => {
      if (pc.iceGatheringState === 'complete') finish();
    };
    const onAbort = (): void => { finish(new DOMException('Aborted', 'AbortError')); };
    const timer = setTimeout(() => { finish(new Error('ICE gathering timed out before a complete offer')); }, ICE_GATHER_TIMEOUT_MS);
    pc.addEventListener('icegatheringstatechange', onChange);
    signal?.addEventListener('abort', onAbort, { once: true });
    onChange();
  });
}

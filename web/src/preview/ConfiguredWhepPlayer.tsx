import { useEffect, useRef } from 'react';
import type { ComponentProps, JSX } from 'react';
import { Trans } from '@lingui/react/macro';
import { WhepPlayer } from './WhepPlayer';
import { useIceConfiguration } from './useIceConfiguration';
import type { IceConfigurationLoader } from './useIceConfiguration';

type Props = ComponentProps<typeof WhepPlayer> & { readonly loadIceConfiguration: IceConfigurationLoader; readonly onConfigurationFailure?: () => void };

/** Mount once per attempt and endpoint. The player cannot acquire capacity until config resolves. */
export function ConfiguredWhepPlayer({ loadIceConfiguration, onConfigurationFailure, ...props }: Props): JSX.Element {
  const configuration = useIceConfiguration(props.endpoint, loadIceConfiguration);
  const callbacks = useRef(props);
  const handedToPlayer = useRef(false);
  useEffect(() => { callbacks.current = props; });
  useEffect(() => () => {
    // No WHEP POST exists before handoff. After handoff only the player's
    // late-answer DELETE may release the focus barrier.
    if (!handedToPlayer.current) {
      callbacks.current.onLeaseState?.('released');
      callbacks.current.onSessionReleased?.();
    }
  }, []);
  useEffect(() => {
    if (configuration.status === 'ready') handedToPlayer.current = true;
    if (configuration.status === 'failed') onConfigurationFailure?.();
  }, [configuration.status, onConfigurationFailure]);
  if (configuration.status === 'loading') return <div role="status"><Trans>Loading live preview configuration…</Trans></div>;
  if (configuration.status === 'failed') return <div role="alert"><Trans>Live preview configuration failed. Close and reopen the preview to retry.</Trans></div>;
  return <WhepPlayer {...props} rtcConfig={{ ...props.rtcConfig, ...configuration.rtcConfig, iceTransportPolicy: props.rtcConfig?.iceTransportPolicy ?? 'all' }} />;
}

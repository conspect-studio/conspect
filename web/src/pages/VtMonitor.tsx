import { useState, type JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import { useQuery } from '@tanstack/react-query';
import { PreviewSurface } from '../preview/PreviewSurface';
import { usePreviewCapabilities } from '../preview/capabilities';
import { listResources } from '../resources/api';
import type { components } from '../api/types';

export type DeckStatus = components['schemas']['PlayerStatus'];

/** Keep exactly one input preview on the page, never one session per slot. */
export function VtMonitor({ id, epoch }: { id: string; epoch: number }): JSX.Element {
  const { t } = useLingui();
  const sources = useQuery({
    queryKey: ['vt-inputs', epoch],
    queryFn: async () =>
      (await listResources('sources'))
        .filter((s) => s.body.kind === 'media_player')
        .map((s) => ({ id: s.id, player: s.body.player, name: s.name })),
    retry: false,
    staleTime: 30000,
  });
  const [monitor, setMonitor] = useState(true);
  const input = sources.data?.find((s) => s.player === id);
  return (
    <>
      <div className="vt-line vt-monitor-head">
        <h3>
          {id} · <Trans>Source preview</Trans>
        </h3>
        {input ? (
          <>
            <span>
              {input.name} · {input.id}
            </span>
            <button
              type="button"
              aria-pressed={monitor}
              onClick={() => {
                setMonitor(!monitor);
              }}
            >
              {monitor ? t`Close preview` : t`Open preview`}
            </button>
          </>
        ) : null}
      </div>
      <div className="vt-picture">
        {input && monitor ? (
          <InputPicture key={input.id} source={input.id} />
        ) : (
          <p role="status">
            {sources.isPending
              ? t`Looking up the player source…`
              : sources.isError
                ? t`Could not read source assignments.`
                : input
                  ? t`Preview closed`
                  : t`No accessible input is assigned to ${id}.`}
          </p>
        )}
      </div>
    </>
  );
}
function InputPicture({ source }: { source: string }): JSX.Element {
  const caps = usePreviewCapabilities();
  const path = `/api/v1/preview/inputs/${encodeURIComponent(source)}`;
  return (
    <PreviewSurface
      scope="input"
      whepEndpoint={`${path}/whep`}
      jpegPath={path}
      label={source}
      capabilities={caps.data}
      className="aspect-video w-full object-contain bg-black"
    />
  );
}

function time(frames: number, num: number, den: number): string {
  const ms = Math.round((frames * den * 1000) / num);
  const pad = (n: number): string => String(n).padStart(2, '0');
  return `${pad(Math.floor(ms / 60000))}:${pad(Math.floor(ms / 1000) % 60)}.${String(ms % 1000).padStart(3, '0')}`;
}

export function Playhead({
  id,
  status,
  position,
  disabled,
  seek,
}: {
  id: string;
  status: DeckStatus | undefined;
  position: number | undefined;
  disabled: boolean;
  seek: (frame: number) => void;
}): JSX.Element {
  const { t } = useLingui();
  const [target, setTarget] = useState<number>();
  const total = status?.duration_frames;
  const num = status?.cadence_num;
  const den = status?.cadence_den;
  const frame = target ?? position;
  const display = (n: number | undefined): string =>
    n !== undefined && num && den && num > 0 && den > 0 ? time(n, num, den) : '—';
  const commit = (): void => {
    if (target !== undefined && !disabled) seek(target);
    setTarget(undefined);
  };
  return (
    <div className="vt-time" data-testid={`vt-scrub-${id}`}>
      <div className="vt-line">
        <div>
          <small>
            <Trans>Elapsed</Trans>
          </small>
          <strong>{display(frame)}</strong>
        </div>
        <div className="text-center">
          <small>
            <Trans>Frame</Trans>
          </small>
          <b data-testid={`vt-tc-${id}`}>
            {frame !== undefined ? `${String(frame)} ${t`frames`}` : t`Unknown`}
            {total ? ` / ${String(total)}` : null}
          </b>
        </div>
        <div className="text-end">
          <small>
            <Trans>Remaining</Trans>
          </small>
          <strong className="vt-remaining">
            {display(total && frame !== undefined ? Math.max(0, total - frame) : undefined)}
          </strong>
        </div>
      </div>
      {total && total > 0 ? (
        <>
          <input
            type="range"
            aria-label={t`Seek ${id}`}
            min={0}
            max={total - 1}
            value={Math.min(frame ?? 0, total - 1)}
            disabled={disabled}
            onChange={(e) => {
              setTarget(e.currentTarget.valueAsNumber);
            }}
            onPointerUp={commit}
            onPointerCancel={() => {
              setTarget(undefined);
            }}
            onKeyUp={commit}
            onBlur={() => {
              setTarget(undefined);
            }}
          />
          <div className="vt-line">
            <span>{disabled ? t`Pause to jog or seek` : t`Release to seek`}</span>
            <span>
              <Trans>Duration</Trans> {display(total)}
            </span>
          </div>
        </>
      ) : (
        <span>
          <Trans>Duration unknown</Trans> · <Trans>Timecode unavailable</Trans>
        </span>
      )}
    </div>
  );
}

import { useState, type JSX } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Trans, useLingui } from '@lingui/react/macro';
import { createApiClient } from '../api/client';
import { windyFillId } from '../api/web-capture';
import { Button } from '../components/ui/button';

function utc(ms: number): string {
  const date = new Date(ms);
  return Number.isFinite(date.valueOf()) ? date.toISOString().slice(0, 19).replace('T', ' ') : '—';
}

/** Read only on explicit inspection. Never download the clip or poll per player. */
export function WindyRecording({ playerId, epoch }: { playerId: string; epoch: number }): JSX.Element {
  const { t } = useLingui();
  const [open, setOpen] = useState(false);
  const id = windyFillId(playerId);
  const query = useQuery({
    queryKey: ['windy-recording', epoch, id],
    enabled: open,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    queryFn: async ({ signal }) => {
      const { data, error, response } = await createApiClient().GET('/api/v1/media/fills/{id}/recording', {
        params: { path: { id } },
        signal,
      });
      if (response.status === 404) return null;
      if (error !== undefined) throw new Error('Recording lookup failed');
      return data;
    },
  });
  const clip = query.data;
  return (
    <div className="mt-2 text-sm">
      <Button
        type="button"
        size="sm"
        variant="outline"
        aria-expanded={open}
        onClick={(): void => {
          setOpen(!open);
        }}
      >
        <Trans>Recording details</Trans>
      </Button>
      {open ? (
        <section className="mt-2 grid gap-2 rounded-lg border p-3 text-xs tabular-nums">
          <div className="flex items-center justify-between gap-2">
            <h4 className="font-semibold">
              <Trans>Latest Windy recording</Trans>
            </h4>
            <Button
              type="button"
              size="sm"
              variant="ghost"
              disabled={query.isFetching}
              onClick={(): void => {
                void query.refetch();
              }}
            >
              <Trans>Refresh details</Trans>
            </Button>
          </div>
          {query.isFetching ? (
            <p role="status">
              <Trans>Reading recording details…</Trans>
            </p>
          ) : query.isError ? (
            <p role="alert">
              <Trans>Could not read recording details.</Trans>
            </p>
          ) : !clip ? (
            <p>
              <Trans>No recording details for this account. Older clips have no metadata.</Trans>
            </p>
          ) : (
            <>
              <p className="text-muted-foreground">
                <Trans>The latest successful capture may differ from the clip on air.</Trans>
              </p>
              <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 break-words">
                <dt>
                  <Trans>Source</Trans>
                </dt>
                <dd>
                  Windy · {clip.premium_requested ? t`Premium` : t`Public`} ·{' '}
                  {clip.overlay === 'radar' ? t`Radar` : t`Wind`}
                </dd>
                <dt>
                  <Trans>Map centre</Trans>
                </dt>
                <dd>
                  {clip.lat}, {clip.lon} · <Trans>Zoom {clip.zoom}</Trans>
                </dd>
                <dt>
                  <Trans>Capture (UTC)</Trans>
                </dt>
                <dd>
                  {utc(clip.started_at_ms)} → {utc(clip.finished_at_ms)}
                </dd>
                {clip.radar_start_ms != null && clip.radar_end_ms != null ? (
                  <>
                    <dt>
                      <Trans>Radar (UTC)</Trans>
                    </dt>
                    <dd>
                      {utc(clip.radar_start_ms)} → {utc(clip.radar_end_ms)}
                    </dd>
                  </>
                ) : null}
                <dt>
                  <Trans>Video</Trans>
                </dt>
                <dd>
                  {clip.width}×{clip.height} · {clip.output_fps_num}/{clip.output_fps_den} FPS
                </dd>
                <dt>
                  <Trans>Duration</Trans>
                </dt>
                <dd>
                  <Trans>
                    {clip.encoded_frames} frames ·{' '}
                    {((clip.encoded_frames * clip.output_fps_den) / clip.output_fps_num).toFixed(3)} s
                  </Trans>
                </dd>
                <dt>
                  <Trans>Playback</Trans>
                </dt>
                <dd>
                  {clip.mode === 'steps' ? (
                    <>
                      <Trans>
                        {clip.steps_kept} radar images · {clip.frame_ms} ms per step · {clip.end_hold_ms} ms end
                        hold
                      </Trans>
                      {' · '}
                      {clip.timing === 'equal' ? t`Equal` : t`Proportional to radar time`}
                    </>
                  ) : (
                    t`Realtime`
                  )}
                </dd>
                <dt>
                  <Trans>Recording ID</Trans>
                </dt>
                <dd className="break-all">
                  {clip.artifact_id} · {(clip.bytes / 1_000_000).toFixed(1)} MB
                </dd>
              </dl>
            </>
          )}
        </section>
      ) : null}
    </div>
  );
}

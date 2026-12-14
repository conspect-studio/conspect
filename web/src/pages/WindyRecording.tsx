import { useState, type JSX } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Trans, useLingui } from '@lingui/react/macro';
import { createApiClient } from '../api/client';
import { windyFillId } from '../api/web-capture';
import { layerOf, productOf } from './windyCatalog';
import { Button } from '../components/ui/button';

function utc(ms: number): string {
  const date = new Date(ms);
  return Number.isFinite(date.valueOf()) ? date.toISOString().slice(0, 19).replace('T', ' ') : '—';
}

/** Read once when a loaded clip changes or the operator requests details. Never download the clip or poll per player. */
export function WindyRecording({
  playerId,
  epoch,
  loaded,
}: {
  playerId: string;
  epoch: number;
  loaded?: string | undefined;
}): JSX.Element {
  const { t } = useLingui();
  const [requested, setOpen] = useState<boolean>();
  const open = requested ?? Boolean(loaded);
  const id = windyFillId(playerId);
  const query = useQuery({
    queryKey: ['windy-recording', id, epoch, loaded],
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
        {open ? t`Hide recording details` : t`Recording details`}
      </Button>
      {open ? (
        <section className="grid gap-2 text-xs tabular-nums">
          <div className="vt-line">
            <h4 className="font-semibold">
              {clip && loaded === clip.artifact_id ? (
                <Trans>Loaded Windy recording</Trans>
              ) : (
                <Trans>Latest Windy recording</Trans>
              )}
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
                {loaded !== clip.artifact_id ? (
                  <Trans>Capture history only. This is not a confirmed match for the loaded clip.</Trans>
                ) : null}
              </p>
              <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 break-words">
                <dt>
                  <Trans>Source</Trans>
                </dt>
                <dd>
                  Windy · {clip.premium_requested ? t`Premium` : t`Public`} ·{' '}
                  {clip.overlay === 'radar' ? t`Radar` : (layerOf(clip.overlay)?.name ?? clip.overlay)}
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
                {clip.model && clip.model !== clip.overlay ? (
                  <>
                    <dt>
                      <Trans>Model</Trans>
                    </dt>
                    <dd>{productOf(clip.model)?.name ?? clip.model}</dd>
                  </>
                ) : null}
                {clip.history_minutes != null && clip.forecast_minutes != null ? (
                  <>
                    <dt>
                      <Trans>Requested</Trans>
                    </dt>
                    <dd>
                      {clip.history_minutes} min {t`history`} · {clip.forecast_minutes} min {t`forecast`}
                    </dd>
                  </>
                ) : null}
                {clip.weather_start_ms != null && clip.weather_end_ms != null ? (
                  <>
                    <dt>
                      <Trans>Weather (UTC)</Trans>
                    </dt>
                    <dd>
                      {utc(clip.weather_start_ms)} → {utc(clip.weather_end_ms)}
                    </dd>
                  </>
                ) : clip.radar_start_ms != null && clip.radar_end_ms != null ? (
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
                      {clip.overlay === 'radar' ? (
                        <Trans>
                          {clip.steps_kept} radar images · {clip.frame_ms} ms per step · {clip.end_hold_ms} ms end
                          hold
                        </Trans>
                      ) : (
                        <Trans>
                          {clip.steps_kept} weather images · {clip.frame_ms} ms per step · {clip.end_hold_ms} ms
                          end hold
                        </Trans>
                      )}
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

import type { JSX } from 'react';
import { Trans, useLingui } from '@lingui/react/macro';
import type { VisionRecord } from './api';

export function RecordView({ record }: { record: VisionRecord }): JSX.Element {
  const { t } = useLingui();
  return (
    <div className="space-y-4 break-words">
      <section aria-labelledby="vision-scene">
        <h3 id="vision-scene" className="text-lg font-semibold">
          <Trans>Scene</Trans>
        </h3>
        <p dir="auto" className="mt-2 text-sm text-muted-foreground">
          {record.summary.split('. OCR:')[0]?.split('. Objects:')[0]}
        </p>
        {Object.entries(record.scene).map(([key, value]) => (
          <p dir="auto" key={key}>
            <strong>{key}: </strong>
            {value}
          </p>
        ))}
        {record.fields && (
          <div className="vision-prediction">
            <h4 className="mt-2 font-semibold">
              <Trans>Predicted fields</Trans> · <Trans>Verify against the picture</Trans>
            </h4>
            <p>
              <Trans>Headline</Trans>: {record.fields.headline ?? <Trans>Unknown</Trans>}
            </p>
            <p>
              <Trans>People</Trans>: {record.fields.people ?? <Trans>Unknown</Trans>}
            </p>
          </div>
        )}
        {record.classification && (
          <p>
            <strong>
              <Trans>Class</Trans>:{' '}
            </strong>
            {record.classification.value ?? <Trans>Unknown</Trans>}
          </p>
        )}
        {record.classification?.value && Object.keys(record.classification.probabilities).length > 0 && (
          <ul aria-label={t`Classification probabilities`}>
            {Object.entries(record.classification.probabilities).map(([name, score]) => (
              <li key={name}>
                {name}: {(score * 100).toFixed(1)}%
              </li>
            ))}
          </ul>
        )}
      </section>
      <section aria-labelledby="vision-objects">
        <h3 id="vision-objects" className="text-lg font-semibold">
          <Trans>Objects</Trans>
        </h3>
        {record.objects.length ? (
          <ul className="mt-2 space-y-2 text-sm">
            {record.objects.map((o, i) => (
              <li dir="auto" key={i}>
                <strong>{o.name} #{o.id}</strong> · {(o.score * 100).toFixed(0)}%
                {Object.entries(o.attributes).map(([key, value]) => (
                  <span key={key}>
                    {' '}
                    · {key}: {value}
                  </span>
                ))}
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-muted-foreground">
            <Trans>No objects detected.</Trans>
          </p>
        )}
      </section>
      <section aria-labelledby="vision-text">
        <h3 id="vision-text" className="text-lg font-semibold">
          <Trans>Text</Trans>
        </h3>
        {record.ocr_skipped ? <p><Trans>Text recognition was off for this frame.</Trans></p> : record.text.length ? (
          <ul className="mt-2">
            {record.text.map((item, i) => (
              <li dir="auto" key={`${String(i)}-${item.string}`}>{item.string}</li>
            ))}
          </ul>
        ) : (
          <p className="text-muted-foreground">
            <Trans>No text detected.</Trans>
          </p>
        )}
      </section>
      <section aria-labelledby="vision-relations">
        <h3 id="vision-relations" className="text-lg font-semibold">
          <Trans>Relationships and events</Trans>
        </h3>
        <ul className="mt-2 space-y-1 text-sm">
          {record.relations.map((r, i) => {
            const subject = record.objects.find((o) => o.id === r.subject)?.name ?? String(r.subject);
            const object = record.objects.find((o) => o.id === r.object)?.name ?? String(r.object);
            return (
              <li dir="auto" key={i}>
                {subject} #{r.subject} {r.predicate} {object} #{r.object}
              </li>
            );
          })}
          {record.events.map((event, i) => (
            <li dir="auto" key={`event-${String(i)}`}>{event}</li>
          ))}
        </ul>
        {!record.relations.length && !record.events.length && (
          <p className="text-muted-foreground">
            <Trans>No relationships or events.</Trans>
          </p>
        )}
      </section>
    </div>
  );
}

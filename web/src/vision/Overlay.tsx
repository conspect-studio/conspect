import type { JSX } from 'react';
import { useLingui } from '@lingui/react/macro';
import type { VisionRecord } from './api';

export interface OverlayProps {
  record: VisionRecord;
  width: number;
  height: number;
  boxes?: boolean;
  masks?: boolean;
  textRegions?: boolean;
  selectedId?: number | undefined;
  onSelect?: (id: number) => void;
}

/** The SVG stretches with the uncropped image. Mirage uses corners, not dimensions. */
export function Overlay({
  record,
  width,
  height,
  boxes = true,
  masks = false,
  textRegions = false,
  selectedId,
  onSelect,
}: OverlayProps): JSX.Element {
  const { t } = useLingui();
  const rect = ([left = 0, top = 0, right = 0, bottom = 0]: number[]): {
    x: number;
    y: number;
    width: number;
    height: number;
  } => ({
    x: (left * width) / 1000,
    y: (top * height) / 1000,
    width: ((right - left) * width) / 1000,
    height: ((bottom - top) * height) / 1000,
  });
  const points = (ring: number[]): string => {
    const pairs: string[] = [];
    for (let i = 0; i + 1 < ring.length; i += 2)
      pairs.push(
        `${String(((ring[i] ?? 0) * width) / 1000)},${String(((ring[i + 1] ?? 0) * height) / 1000)}`,
      );
    return pairs.join(' ');
  };
  return (
    <svg
      className="pointer-events-none absolute inset-0 h-full w-full"
      viewBox={`0 0 ${String(width)} ${String(height)}`}
      preserveAspectRatio="none"
      role="img"
      aria-label={t`Frame annotations`}
    >
      {record.objects.map((object, index) => {
        const selected = selectedId === object.id;
        const bounds = rect(object.bbox);
        const large = bounds.width * bounds.height > 0.55 * width * height;
        const stroke = selected ? '#5eead4' : '#fbbf24';
        return (
          <g key={index}>
            <title>{object.name}</title>
            {masks && (selected || (selectedId === undefined && !large)) &&
              object.mask.map((ring, i) => (
                <polygon
                  key={i}
                  points={points(ring)}
                  fill={selected ? '#22d3ee50' : '#22d3ee20'}
                  stroke="#22d3ee"
                  vectorEffect="non-scaling-stroke"
                />
              ))}
            {boxes && (selected || selectedId === undefined) && (
              <rect
                {...bounds}
                fill="transparent"
                stroke={stroke}
                strokeWidth={selected ? 4 : 2}
                vectorEffect="non-scaling-stroke"
                onClick={
                  onSelect
                    ? () => {
                        onSelect(object.id);
                      }
                    : undefined
                }
                className={onSelect && !large ? 'pointer-events-auto cursor-pointer' : ''}
              />
            )}
          </g>
        );
      })}
      {textRegions &&
        record.text.map((item, i) => (
          <rect
            key={i}
            {...rect(item.bbox)}
            fill="none"
            stroke="#fb7185"
            strokeDasharray="6 4"
            strokeWidth={2}
            vectorEffect="non-scaling-stroke"
          />
        ))}
    </svg>
  );
}

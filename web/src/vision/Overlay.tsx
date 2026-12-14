import type { JSX } from 'react';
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

/** SVG overlay uses intrinsic frame coordinates via the image's aspect ratio. */
export function Overlay({ record, width, height, boxes = true, masks = false, textRegions = false, selectedId, onSelect }: OverlayProps): JSX.Element {
  const point = (n: number, axis: 'x' | 'y'): number => n >= 0 && n <= 1 ? n * (axis === 'x' ? width : height) : n;
  const rect = (values: number[]): [number, number, number, number] => {
    const x = values[0] ?? 0; const y = values[1] ?? 0; const a = values[2] ?? 0; const b = values[3] ?? 0;
    return [point(x, 'x'), point(y, 'y'), point(a, 'x'), point(b, 'y')];
  };
  return <svg className="pointer-events-none absolute inset-0 h-full w-full" viewBox={`0 0 ${String(width)} ${String(height)}`} preserveAspectRatio="none" role="img" aria-label="Frame annotations">
    {record.objects.map(object => {
      const [x, y, w, h] = rect(object.bbox);
      const polygonPoints = object.mask.map(vertex => `${String(point(vertex[0] ?? 0, 'x'))},${String(point(vertex[1] ?? 0, 'y'))}`).join(' ');
      return <g key={object.id}>
        {masks && object.mask.length > 0 && <polygon points={polygonPoints} fill="rgba(34,211,238,.22)" stroke="#22d3ee" strokeWidth={Math.max(2, width / 500)} />}
        {boxes && <rect x={x} y={y} width={w} height={h} fill="none" stroke={selectedId === object.id ? '#5eead4' : '#fbbf24'} strokeWidth={Math.max(2, width / 500)} onClick={onSelect ? () => { onSelect(object.id); } : undefined} className={onSelect ? 'pointer-events-auto cursor-pointer' : ''} />}
      </g>;
    })}
    {textRegions && record.text.map((item, i) => { const [x, y, w, h] = rect(item.bbox); return <rect key={i} x={x} y={y} width={w} height={h} fill="none" stroke="#fb7185" strokeDasharray="6 4" strokeWidth={Math.max(2, width / 500)} />; })}
  </svg>;
}

/** Detail is bounded by real, non-null points, across the visible series. */
export const DETAIL_POINT_LIMIT = 3000;

/**
 * G3: where each series' values sit in a chart result. A reduced one is x, then mean, min and max
 * per series (the engine's bucket_sql); an exact one has each series by name and no band.
 */
export function seriesColumns(columns: readonly string[], yColumns: readonly string[], reduced: boolean) {
  return yColumns.map((name, i) => reduced
    ? { mean: 1 + 3 * i, min: 2 + 3 * i, max: 3 + 3 * i }
    : { mean: columns.indexOf(name), min: -1, max: -1 });
}

export interface ZoomRange {
  start?: number;
  end?: number;
  startValue?: number;
  endValue?: number;
  batch?: ZoomRange[];
}

export function zoomBounds(
  event: ZoomRange,
  extent: [number, number],
  previous: [number, number],
  category: boolean
): [number, number] {
  const range = event.batch?.[0] ?? event;
  const resolve = (value: number | undefined, percent: number | undefined, fallback: number) => {
    const result = value ?? (percent == null ? fallback : extent[0] + (extent[1] - extent[0]) * percent / 100);
    return category ? Math.round(result) : result;
  };
  const a = resolve(range.startValue, range.start, previous[0]);
  const b = resolve(range.endValue, range.end, previous[1]);
  return [Math.min(a, b), Math.max(a, b)];
}

/**
 * The zoom window (percent of the whole axis) after one wheel or pinch event, holding the point `at`
 * (0..1 across the plot) still. In proportion to the distance scrolled: ECharts' own step is at least
 * 10% per event whatever its size, and a trackpad sends dozens of events per swipe.
 */
export function wheelZoom([start, end]: [number, number], at: number, deltaY: number, pinch: boolean): [number, number] {
  const scale = Math.exp(Math.max(-0.2, Math.min(0.2, deltaY * (pinch ? 0.01 : 0.001))));
  const span = (end - start) * scale;
  if (span >= 100) return [0, 100];
  const from = Math.max(0, Math.min(100 - span, start + at * (end - start - span)));
  return [from, from + span];
}

/** Sorted x positions let wheel events count points without scanning the dataset. */
export function countVisiblePoints(xs: readonly number[], [lo, hi]: [number, number]): number {
  const bound = (value: number, inclusive: boolean) => {
    let left = 0;
    let right = xs.length;
    while (left < right) {
      const mid = (left + right) >>> 1;
      if (xs[mid] < value || (inclusive && xs[mid] === value)) left = mid + 1;
      else right = mid;
    }
    return left;
  };
  return bound(hi, true) - bound(lo, false);
}

export function detailStyle(mode: 'line' | 'scatter', enabled: boolean) {
  return {
    ...(mode === 'line' ? { showSymbol: enabled, showAllSymbol: enabled, symbol: 'circle', symbolSize: 3.5 } : {}),
    large: !enabled,
    largeThreshold: 2000,
    // Brush blocks the upstream layout task in ECharts 6.1. Incremental
    // scatter rendering then consumes mismatched point ranges on zoom reset.
    // Large mode still batches dense points into a single canvas path.
    progressive: 0,
    progressiveThreshold: 2000,
  };
}

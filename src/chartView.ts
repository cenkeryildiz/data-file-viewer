/**
 * The chart tab's script. Receives one message and draws it; that is all it
 * does, which is why it can be its own bundle and keep ECharts out of the
 * grid's.
 */

import {
  toSeriesPoints,
  toValuePoints,
  toCategoryLabels,
  toCategoryValues,
  finiteExtent,
  padTimeRange,
  padValueRange,
  evenBreaks,
  tickDigits,
  axisSides,
  type Extent,
  hoverNumber,
  axisDateLabel,
  pointDateLabel,
  seriesShape,
  seriesPalette,
  seriesLineType,
  type ChartMode,
  type SeriesFrequency,
} from './chartSpec';
// Modular import rather than `from 'echarts'`: the umbrella entry point
// registers every chart type and component and took a bundle from 468 KB to
// 1.5 MB. This registers the line chart and the components actually used
// below, and nothing else.
import { DETAIL_POINT_LIMIT, countVisiblePoints, zoomBounds, wheelZoom, detailStyle, seriesColumns, type ZoomRange } from './chartDetail';
import * as echarts from 'echarts/core';
import { LineChart, ScatterChart } from 'echarts/charts';
import {
  GridComponent,
  TooltipComponent,
  LegendComponent,
  DataZoomInsideComponent,
  BrushComponent,
} from 'echarts/components';
import { CanvasRenderer } from 'echarts/renderers';

echarts.use([
  LineChart,
  // The scatter the toolbar toggles to. A real series type rather than a line
  // with its width set to zero: the scatter renderer has its own large-mode
  // point painter, and a 200,000-point line asked to draw a symbol per point
  // instead draws 200,000 graphic elements.
  ScatterChart,
  GridComponent,
  TooltipComponent,
  LegendComponent,
  // Inside only: ECharts' slider thumb shrinks to a few pixels on a deep zoom. See sliderEl.
  DataZoomInsideComponent,
  BrushComponent,
  CanvasRenderer,
]);

interface VsCodeApi {
  postMessage(message: unknown): void;
}
declare function acquireVsCodeApi(): VsCodeApi;

type ChartMessage =
  | {
      command: 'chart';
      xColumn: string;
      yColumns: string[];
      columns: string[];
      rows: unknown[][];
      xAxisMode: 'time' | 'category' | 'value';
      // What the host did to the data that the chart alone would not show (rows without a date left out, ...).
      note?: string;
      // Absent whenever the file does not declare one, which is most files.
      // Wording only -- see chartSpec's KNOWN_FREQUENCIES.
      frequency?: SeriesFrequency | null;
      truncated: boolean;
      maxPoints: number;
      // G3: set when the rows are x buckets (x, then mean/min/max per series) standing for this many points.
      reducedFrom?: number;
    }
  // G3: the host's answer to a chartZoom, matched to it by `seq`.
  | { command: 'chartRange'; seq: number; columns?: string[]; rows?: unknown[][]; truncated?: boolean; reducedFrom?: number; error?: string }
  | { command: 'chartError'; message: string };
type RangeMessage = Extract<ChartMessage, { command: 'chartRange' }>;

// Series colours are the R scripts' own (build_hue_color_map): see
// seriesPalette() in chartSpec.ts.

// Stated, not read from --vscode-* variables: the chart page is white whatever
// the editor theme is, because a chart is a figure -- it gets screenshotted,
// pasted into a document and printed, and a dark-theme one arrives everywhere
// else as a negative of itself. Only this tab is white; the grid still follows
// the theme.
//
// The values are the ones helpers_echarts.R draws with, so a series opened
// here and the same series opened from long_run_3.R are one figure: gridlines at
// rgb(229,229,229) hairline-width, serif labels. The frame follows the ggplot
// report theme (base_theme in helpers_core.R) rather than the ECharts one: a thin
// rule on all four sides, major gridlines only, centred title over a grey subtitle.
//
// Intentional differences from helpers_echarts.R (PLOT-01), so a later
// comparison does not "fix" them back:
//   * Text is INK (#1f1f1f) where R leaves ECharts' default grey: this figure is
//     screenshotted and printed, and the lighter grey does not survive that.
//   * The title is the HTML bar above the canvas (it carries the point count and
//     the interaction hint), so the grid has no 40px title band at the top, and
//     there is no 65px bottom band because there is no x-axis name; the legend
//     only reserves room when there are two or more series, as in R, one row or as many as it needs.
//   * x ticks are ECharts' own (zoom-adaptive), not R's six pinned dates; the
//     frequency wording is R's. y ticks ARE R's (evenBreaks).
//   * The hover popup is short (label plus up to six values at four significant
//     digits); the EXACT stored values and timestamp are in the corner readout
//     (.chart-readout), parked in the plot corner with the fewest points under
//     it. R's tooltip keeps everything in the popup. A percent axis is never inferred (R's use_percent is a
//     per-script setting that has no equivalent here, and guessing it would
//     relabel a 0..1 ratio as "50.00%").
//   * Moving-average, trend, average, zero, event and crisis overlays are R
//     script options and are not drawn. Neither are R's optional subtitle and
//     caption (both off by default): the viewer has no text to put in them.
//   * A drag under MIN_DRAG_PX is a click (R uses the same); see below.
const INK = '#1f1f1f';
const AXIS_LINE = '#333333';
const SPLIT_LINE = '#e5e5e5';
const CHART_FONT = 'serif';
const AXIS_FONT_SIZE = 11;
/** The legend sample of each mark: ECharts' own line sample, which shows the dash, without its dot; or the dot. */
const LEGEND_KEY = {
  line: { icon: 'inherit', itemHeight: 7, itemStyle: { opacity: 0 } },
  scatter: { icon: 'circle', itemHeight: 7, itemStyle: { opacity: 1 } },
};
const LEGEND_FONT_SIZE = 12;
const LEGEND_ITEM_WIDTH = 24;
const LEGEND_GAP = 22;
/** From one legend row to the next: the text's height plus the gap, which ECharts uses in both directions. */
const LEGEND_ROW = 34;

/** The x axis these charts always have exactly one of. */
const X_AXIS_INDEX = 0;

/** y ticks per axis -- `y_ticks` in long_run_3.R. */
const Y_TICKS = 8;

// A drag narrower than this is a click, not a zoom. Load-bearing for
// double-click-to-reset: with the brush cursor active every click IS a
// zero-width drag, so without this floor the two clicks of a double-click
// each zoom into a slice a few pixels wide before the dblclick arrives, and
// the reset lands on a chart that has already thrown its range away.
const MIN_DRAG_PX = 12;

const vscode = acquireVsCodeApi();

const root = document.getElementById('chart-root');
if (!root) throw new Error('missing #chart-root element');

const titleEl = document.createElement('div');
titleEl.className = 'chart-title';
const plotEl = document.createElement('div');
plotEl.className = 'chart-plot';
const canvasEl = document.createElement('div');
canvasEl.className = 'chart-canvas';
// The tools live beside the title rather than in ECharts' toolbox: its own
// "restore" action resets legend selection along with zoom, so a user who had
// hidden a series would see it come back just from zooming out.
const toolsEl = document.createElement('div');
toolsEl.className = 'chart-tools';
// Hidden as a group -- there is nothing to reset or reshape until a chart is
// actually drawn, and a toolbar over an error message is furniture.
toolsEl.hidden = true;
// Each button says what pressing it DOES, not what is on screen: the mark
// currently drawn is already visible in the plot.
const modeEl = document.createElement('button');
modeEl.className = 'chart-mode';
modeEl.addEventListener('click', () => setMode(mode === 'line' ? 'scatter' : 'line'));
const resetEl = document.createElement('button');
resetEl.className = 'chart-reset';
resetEl.title = 'Reset zoom (or double-click the plot)';
resetEl.textContent = '⟲';
resetEl.addEventListener('click', () => resetZoom());
toolsEl.appendChild(modeEl);
toolsEl.appendChild(resetEl);
// Exact values for the point under the pointer, parked in whichever plot corner
// has the fewest points under it. pointer-events:none, so it never steals a hover.
const readoutEl = document.createElement('div');
readoutEl.className = 'chart-readout';
readoutEl.hidden = true;
let showReadout: (parts: TipParts | null) => void = () => {};
plotEl.appendChild(canvasEl);
plotEl.appendChild(readoutEl);
root.appendChild(titleEl);
root.appendChild(plotEl);
// Moves a zoomed view left or right at the same zoom. Its room is always kept, so the plot
// does not jump when it appears.
const sliderEl = document.createElement('input');
sliderEl.type = 'range';
sliderEl.className = 'chart-slider';
sliderEl.min = '0';
sliderEl.step = 'any';
sliderEl.setAttribute('aria-label', 'Move the zoomed view');
sliderEl.addEventListener('input', () => {
  const [start, end] = zoomWindow();
  const from = Number(sliderEl.value);
  panning = true;
  try {
    chart?.dispatchAction({ type: 'dataZoom', xAxisIndex: X_AXIS_INDEX, start: from, end: Math.min(100, from + end - start) });
  } finally { panning = false; }
});
root.appendChild(sliderEl);
root.appendChild(toolsEl);

// Bound once, on the container, rather than through chart.on('dblclick'):
// zrender never sees a double-click here, because the brush cursor consumes
// both clicks as drags of its own. The browser still dispatches a native
// dblclick — brush calls preventDefault on mousedown/mouseup, which suppresses
// selection and focus but not the click pair — so the DOM is where this has to
// be listened for.
// Only inside the plot area, as in helpers_echarts.R: a double-click on a legend
// entry toggles it twice and must not also throw away the zoom.
canvasEl.addEventListener('dblclick', (event) => {
  const box = canvasEl.getBoundingClientRect();
  if (chart?.containPixel({ gridIndex: 0 }, [event.clientX - box.left, event.clientY - box.top])) resetZoom();
});

let chart: echarts.ECharts | undefined;
/** True while the slider moves the view, which may cross a stretch without points. */
let panning = false;

interface ChartModel {
  getComponent(name: 'grid'): { coordinateSystem: { getRect(): { x: number; y: number; width: number; height: number } } };
  getComponent(name: 'dataZoom'): { getPercentRange(): [number, number] };
}
const chartModel = () => (chart as unknown as { getModel(): ChartModel }).getModel();
/** The visible part of the x axis, in percent. Read from the model: getOption() copies every point. */
const zoomWindow = (): [number, number] => (chart ? chartModel().getComponent('dataZoom').getPercentRange() : [0, 100]);

function syncSlider(): void {
  const [start, end] = zoomWindow();
  const span = end - start;
  sliderEl.style.visibility = span < 99.999 ? 'visible' : 'hidden';
  sliderEl.max = String(100 - span);
  sliderEl.value = String(start);
  sliderEl.style.setProperty('--thumb', `${span}%`);
}

// G3: a reduced chart re-reads its zoomed range. Every zoom and every new chart takes a new sequence
// number, so a reply to anything older is dropped rather than drawn over the current view.
let zoomSeq = 0;
let zoomTimer: ReturnType<typeof setTimeout> | undefined;
let applyRange: ((reply: RangeMessage) => void) | undefined;
/** Makes room for the legend rows of the chart on screen, again after a resize. */
let fitLegend: (() => void) | undefined;
const ZOOM_SETTLE_MS = 250;

/**
 * The mark the plot is drawn with. Deliberately NOT carried across plots --
 * render() puts it back to 'line', so clicking a column always starts from the
 * chart the R scripts draw, and a scatter is something you asked for about the
 * series in front of you.
 */
let mode: ChartMode = 'line';

/**
 * render()'s series builder, kept so the toolbar can rebuild them for the other
 * mark without re-running the whole draw. Undefined until something is drawn.
 */
let buildSeries: ((mode: ChartMode) => unknown[]) | undefined;

/** Brush mode on, so a drag zooms without arming anything first. */
function armBrush(): void {
  chart?.dispatchAction({
    type: 'takeGlobalCursor',
    key: 'brush',
    brushOption: { brushType: 'lineX', brushMode: 'single' },
  });
}

function syncModeButton(): void {
  modeEl.textContent = mode === 'line' ? '∴' : '∿';
  modeEl.title = mode === 'line' ? 'Show as a scatter' : 'Show as a line';
}

function setMode(next: ChartMode): void {
  if (next === mode) return;
  mode = next;
  syncModeButton();
  if (!chart || !buildSeries) return;
  // replaceMerge over a plain merge, and over a full redraw: it swaps the
  // series wholesale -- a line and a scatter share no style fields to reconcile
  // -- while leaving dataZoom, brush, legend and tooltip untouched. So the
  // toggle keeps the range you had zoomed into and any series you had hidden,
  // where re-running render() would reset both.
  // A lone series has no legend, and merging one in would create it.
  const legend = (chart.getOption().legend as unknown[] | undefined)?.[0] && LEGEND_KEY[mode];
  chart.setOption({ series: buildSeries(mode), ...(legend ? { legend } : {}) }, { replaceMerge: 'series' });
  // Re-armed rather than assumed: the brush cursor is a mode held outside the
  // option tree, and a chart you could no longer drag-zoom on after one click
  // of a toolbar button would be a strange thing to debug later. Dispatching it
  // again when it was already on costs nothing.
  armBrush();
}

function resetZoom(): void {
  if (!chart) return;
  chart.dispatchAction({ type: 'dataZoom', xAxisIndex: X_AXIS_INDEX, start: 0, end: 100 });
  chart.dispatchAction({ type: 'brush', areas: [] });
}

function showMessage(text: string): void {
  clearTimeout(zoomTimer);
  applyRange = undefined;
  chart?.dispose();
  chart = undefined;
  syncSlider();
  buildSeries = undefined;
  titleEl.textContent = '';
  toolsEl.hidden = true;
  readoutEl.hidden = true;
  canvasEl.textContent = text;
}

/** Axis labels: three significant digits -- .echarts_number_formatter_js, non-percent branch. */
function formatAxisNumber(value: number): string {
  return value.toLocaleString(undefined, { maximumSignificantDigits: 3 });
}

interface TooltipParam {
  marker?: string;
  seriesName?: string;
  axisValueLabel?: string;
  value?: unknown;
}

/** Fewer lines than series are listed in the popup; the corner readout always has every one. */
const MAX_TIP_LINES = 6;

interface TipParts {
  header: string;
  rows: { marker: string; name: string; value: number }[];
}

/** What the pointer is on: the point's label and one row per series that has a number there. */
function tipParts(params: TooltipParam[], isCategory: boolean, frequency?: SeriesFrequency, isValue = false): TipParts | null {
  if (!params || params.length === 0) return null;
  const first = params[0];
  const header = isCategory
    ? (first.axisValueLabel ?? '')
    : isValue
      ? String((first.value as [number, unknown])?.[0])
      : pointDateLabel((first.value as [number, unknown])?.[0], frequency);
  const rows: TipParts['rows'] = [];
  for (const p of params) {
    const raw = isCategory ? p.value : (p.value as [number, unknown])?.[1];
    if (raw === null || raw === undefined || typeof raw !== 'number') continue;
    rows.push({ marker: p.marker ?? '', name: p.seriesName ?? '', value: raw });
  }
  return { header, rows };
}

/**
 * The hover popup, kept small: label plus a few rounded values. The corner readout
 * has every series; the exact values are in the grid.
 * `axisValueLabel` is a cell value and `seriesName` a column name, both from the
 * FILE and inserted as innerHTML, so both are escaped; `marker` is ECharts' own
 * swatch markup and deliberately is not.
 */
function formatTooltip(parts: TipParts | null): string {
  if (!parts) return '';
  const shown = parts.rows.slice(0, MAX_TIP_LINES);
  const lines = [`<b>${escapeHtml(parts.header)}</b>`];
  for (const r of shown) {
    lines.push(`${r.marker} ${escapeHtml(r.name)}: <b>${hoverNumber(r.value)}</b>`);
  }
  if (parts.rows.length > shown.length) lines.push(`+${parts.rows.length - shown.length} more (see corner)`);
  return lines.join('<br/>');
}

/** The corner readout: the same label and rounding, for every series. */
function formatReadout(parts: TipParts): string {
  const lines = [`<b>${escapeHtml(parts.header)}</b>`];
  for (const r of parts.rows) lines.push(`${r.marker} ${escapeHtml(r.name)}: <b>${hoverNumber(r.value)}</b>`);
  return lines.join('<br/>');
}

/** Text that is about to be put into innerHTML, made inert. */
function escapeHtml(text: unknown): string {
  return String(text ?? '')
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function render(message: Extract<ChartMessage, { command: 'chart' }>): void {
  zoomSeq += 1;
  clearTimeout(zoomTimer);
  applyRange = undefined;
  if (message.truncated) {
    // Refused, not truncated. runChartQuery strips the preview's LIMIT so the
    // chart is of the whole series; drawing the first N here would put back
    // exactly the lie that stripping it removed, and a chart that stops early
    // looks identical to a series that ends early.
    showMessage(
      `Too many points to chart (over ${message.maxPoints.toLocaleString()}). ` +
        'Narrow the query, or raise dataFileViewer.chartMaxPoints.'
    );
    return;
  }

  const xIndex = message.columns.indexOf(message.xColumn);
  if (xIndex < 0) {
    showMessage('The chart query did not return its x column.');
    return;
  }
  const isCategory = message.xAxisMode === 'category';
  const isValue = message.xAxisMode === 'value';
  // Optional throughout: undefined means every date label falls back to its
  // plain form, and nothing else about the chart changes.
  const frequency = message.frequency ?? undefined;
  // Only the cadences ECharts cannot express take over the axis. Its own time
  // labels already read well day to day and adapt as you zoom, and forcing
  // "14 Jun 1961" onto every tick of a 60-year daily series is worse than what
  // it does unaided; what it has no idea about is that a point stands for a
  // quarter or a half-year. The tooltip takes the frequency either way, since
  // there it names one point rather than crowding an axis.
  const axisFrequency =
    frequency && frequency !== 'daily' && frequency !== 'weekly' ? frequency : undefined;
  // Ticks are labelled in order and the run starts again at index 0 on every
  // repaint, so a tick whose label repeats the one before it is blanked rather
  // than drawing "2020 Q1" three times where ECharts placed three ticks inside
  // one quarter.
  let previousLabel = '';
  const labelTick = (value: number, index: number): string => {
    const label = axisDateLabel(value, axisFrequency) ?? '';
    if (index === 0) {
      previousLabel = label;
      return label;
    }
    if (label === previousLabel) return '';
    previousLabel = label;
    return label;
  };
  const labels = isCategory ? toCategoryLabels(message.rows.map((row) => row[xIndex])) : [];

  // G3: x buckets stand in for a view with more points than the cap. A zoom re-reads the range, so
  // detail returns as it narrows; only a reduced chart ever asks.
  const zoomable = message.reducedFrom !== undefined;
  let reducedFrom = message.reducedFrom;
  // Built once per read and reused for both marks: only the style fields seriesShape
  // owns differ between a line and a scatter, and re-deriving the points on
  // every toggle would walk every row again for a change of stroke.
  const read = (columns: readonly string[], rows: unknown[][], reduced: boolean) => {
    const xs = rows.map((row) => row[xIndex]);
    // Gaps stay in the DATA as nulls -- dropping the point would move the
    // series in x, not just close a hole. Whether the line bridges them is a
    // rendering choice, and seriesShape() makes it (connectNulls, matching R).
    const at = (index: number) => {
      const ys = index < 0 ? [] : rows.map((row) => row[index]);
      return isCategory ? toCategoryValues(ys) : isValue ? toValuePoints(xs, ys) : toSeriesPoints(xs, ys);
    };
    const where = seriesColumns(columns, message.yColumns, reduced);
    return {
      data: where.map((c) => at(c.mean)),
      // A reduced series' band: each bucket's min and max, so a spike the mean hides is still drawn.
      low: where.map((c) => (c.min < 0 ? [] : at(c.min))),
      high: where.map((c) => (c.max < 0 ? [] : at(c.max))),
    };
  };
  let { data, low, high } = read(message.columns, message.rows, zoomable);

  const positionsOf = (series: typeof data) => series.map(points => points.flatMap((point, index) => {
    const x = Array.isArray(point) ? point[0] : index;
    const y = Array.isArray(point) ? point[1] : point;
    return y != null && Number.isFinite(y) ? [x] : [];
  }).sort((a, b) => a - b));
  let positions = positionsOf(data);
  // Bucket means are not stored values, so a reduced view never offers exact hover.
  let detailShown = !zoomable && positions.reduce((n, xs) => n + xs.length, 0) <= DETAIL_POINT_LIMIT;

  // Which y axis each series is on is settled by the whole series, so zooming never moves one across.
  const ySpan = (i: number) => finiteExtent([data, low, high].flatMap((part) =>
    part[i].map((point) => (Array.isArray(point) ? point[1] : point))));
  const spans = message.yColumns.map((_, i) => ySpan(i));
  const sides = axisSides(spans);
  const dual = sides.includes(1);
  const names = message.yColumns.map((name, i) => (dual ? `${name} (${sides[i] ? 'RHS' : 'LHS'})` : name));
  const palette = seriesPalette(message.yColumns.length);
  const band = (id: string, name: string, points: unknown[], forMode: ChartMode, colour: string) => {
    // The band stays solid: it is a shade behind the line, not a line of its own.
    const shape = seriesShape(forMode, colour) as { lineStyle?: object; itemStyle?: object };
    return {
      id, name, yAxisIndex: sides[names.indexOf(name)], data: points, ...shape, ...detailStyle(forMode, false), silent: true,
      lineStyle: { ...shape.lineStyle, opacity: 0.35 }, itemStyle: { ...shape.itemStyle, opacity: 0.35 },
    };
  };
  buildSeries = (forMode: ChartMode) =>
    names.flatMap((name, i) => [
      {
        id: `data-${i}`,
        name,
        yAxisIndex: sides[i],
        data: data[i],
        ...seriesShape(forMode, palette[i], seriesLineType(i)),
        // Dense scatter views use canvas batching; detail uses individual
        // symbols for hover. Keep every observation without sampling.
        ...detailStyle(forMode, detailShown),
      },
      // Same name, so the legend shows and toggles a series and its band together.
      ...(low[i].length ? [band(`min-${i}`, name, low[i], forMode, palette[i]), band(`max-${i}`, name, high[i], forMode, palette[i])] : []),
    ]);

  // A new plot is a new question, so the mark goes back to the line the R
  // scripts draw rather than inheriting the last chart's toggle.
  mode = 'line';
  syncModeButton();
  const series = buildSeries(mode);

  const drawn = data.reduce((n, points) => n + points.length, 0);
  if (drawn === 0) {
    showMessage('Nothing to chart -- no row had both an x value and a number.');
    return;
  }

  canvasEl.textContent = '';
  readoutEl.hidden = true;
  // `count` is the points drawn, or for a reduced view the buckets drawn.
  const setHeading = (count: number, problem?: string) => {
    const points = reducedFrom !== undefined
      ? `${reducedFrom.toLocaleString()} points, reduced to ${count.toLocaleString()} x buckets (min, max and mean); zoom in for exact values`
      : `${count.toLocaleString()} point${count === 1 ? '' : 's'}${zoomable ? ' in view' : ''}`;
    const notes = [message.note, problem].filter(Boolean).join('; ');
    titleEl.textContent = message.yColumns.length <= 2 ? message.yColumns.join(' and ') : `${message.yColumns.length} series`;
    const subtitleEl = document.createElement('span');
    subtitleEl.className = 'chart-subtitle';
    subtitleEl.textContent = `by ${message.xColumn} — ${points}${notes ? ` (${notes})` : ''}`;
    titleEl.appendChild(subtitleEl);
    const hintEl = document.createElement('span');
    hintEl.className = 'chart-hint';
    hintEl.textContent = 'drag or scroll to zoom · slider to move · double-click to reset';
    titleEl.appendChild(hintEl);
  };
  setHeading(zoomable ? message.rows.length : drawn);
  toolsEl.hidden = false;

  chart?.dispose();
  chart = echarts.init(canvasEl, undefined, { renderer: 'canvas' });

  // Axis ranges and ticks are the R helpers' numbers, not ECharts' defaults:
  // padded either side, and the y ticks placed from the UNPADDED extent so the
  // outermost ones sit just inside the ends of the axis.
  // From `data`, not from the series: the extents are a property of the points,
  // and toggling the mark must not move an axis.
  // The band too: a reduced view's axis must reach the spikes, not only the means.
  const yExtents = (dual ? [0, 1] : [0]).map((side) =>
    finiteExtent(spans.flatMap((span, i) => (span && sides[i] === side ? [span.lo, span.hi] : []))));
  const yLabels = (extent: Extent | undefined) => {
    const breaks = extent && evenBreaks(extent.lo, extent.hi, Y_TICKS);
    const digits = tickDigits(breaks ?? []);
    // Zero but for rounding noise (2e-14 on an axis to 25) reads 0, not sixteen decimals.
    const noise = extent ? (extent.hi - extent.lo) * 1e-9 : 0;
    const formatter = (value: number) =>
      (Math.abs(value) < noise ? 0 : value).toLocaleString(undefined, { maximumSignificantDigits: digits });
    const width = Math.max(0, ...(breaks ?? []).map((value) =>
      echarts.format.getTextRect(formatter(value), `${AXIS_FONT_SIZE}px ${CHART_FONT}`).width));
    return { breaks, formatter, width };
  };
  // Room for the widest labels so far, so the plot's left edge holds still while the numbers change.
  const labelRoom = yExtents.map(() => echarts.format.getTextRect('-0.0000', `${AXIS_FONT_SIZE}px ${CHART_FONT}`).width);
  const yScale = (extent: Extent | undefined, side: number) => {
    const { breaks, formatter, width } = yLabels(extent);
    labelRoom[side] = Math.max(labelRoom[side], width);
    return {
      ...(extent && padValueRange(extent)),
      // customValues pins ticks, labels and gridlines to the computed breaks
      // instead of letting ECharts choose its own round numbers, which is how
      // the same series ends up with a different number of gridlines here than
      // it has in R.
      axisLabel: {
        ...axis.axisLabel, customValues: breaks,
        formatter, margin: 8 + labelRoom[side] - width,
      },
      axisTick: { ...axis.axisTick, customValues: breaks },
      // Gridlines from the left axis only, as base_echarts_yaxis(is_secondary) draws them.
      splitLine: { ...axis.splitLine, show: side === 0, customValues: breaks },
    };
  };
  const xExtent = isCategory
    ? undefined
    : finiteExtent(data.flat().map((point) => (Array.isArray(point) ? point[0] : null)));
  const xRange = xExtent ? (isValue ? padValueRange(xExtent) : padTimeRange(xExtent)) : undefined;
  // Shared by both axes.
  const axis = {
    axisLabel: { color: INK, fontFamily: CHART_FONT, fontSize: AXIS_FONT_SIZE },
    axisLine: { show: false }, // the grid's border is the frame, one even rule all round
    axisTick: { show: true, length: 4, lineStyle: { color: AXIS_LINE } },
    splitLine: { show: true, lineStyle: { color: SPLIT_LINE, width: 0.5 } },
  };
  // One legend row takes 34px, and long names need more rows, so the legend never covers the x labels.
  const nameWidths = names.map((name) => echarts.format.getTextRect(name, `${LEGEND_FONT_SIZE}px ${CHART_FONT}`).width);
  const bottomRoom = () => {
    if (names.length < 2) return 10;
    const room = chart!.getWidth() - 10; // the legend's own 5px padding either side
    let rows = 1, x = 0;
    for (const text of nameWidths) {
      const width = LEGEND_ITEM_WIDTH + 5 + text;
      if (x > 0 && x + width > room) { rows += 1; x = 0; }
      x += width + LEGEND_GAP;
    }
    return 34 + (rows - 1) * LEGEND_ROW;
  };
  fitLegend = () => chart?.setOption({ grid: { bottom: bottomRoom() } });
  chart.setOption({
    animation: false,
    // Painted, not left transparent: the canvas is what a screenshot or an
    // ECharts image export captures, and a transparent one picks up whatever
    // is behind it.
    backgroundColor: '#ffffff',
    textStyle: { color: INK, fontFamily: CHART_FONT },
    // containLabel, so the left margin follows the width of the numbers
    // actually on the axis instead of a guess that clips six-figure ones.
    grid: {
      show: true, // the frame
      borderColor: AXIS_LINE,
      borderWidth: 1,
      left: 10,
      right: 10,
      top: 10,
      bottom: bottomRoom(),
      containLabel: true,
    },
    // A single series has nothing to be told apart from, so its legend would
    // be a caption in the wrong place.
    legend:
      message.yColumns.length > 1
        ? {
            bottom: 0, ...LEGEND_KEY.line, itemWidth: LEGEND_ITEM_WIDTH, itemGap: LEGEND_GAP,
            textStyle: { color: INK, fontFamily: CHART_FONT, fontSize: LEGEND_FONT_SIZE },
          }
        : undefined,
    axisPointer: { triggerEmphasis: detailShown },
    tooltip: {
      // Keep the crosshair active even when the data popup is hidden. In
      // dense views it follows the cursor instead of snapping to a data row.
      show: true,
      showContent: detailShown,
      trigger: detailShown ? 'axis' : 'none',
      // R's tooltip block: no move transition on the box.
      transitionDuration: 0,
      formatter: (params: unknown) => {
        const parts = tipParts(params as TooltipParam[], isCategory, frequency, isValue);
        showReadout(parts);
        return formatTooltip(parts);
      },
      backgroundColor: '#ffffff',
      borderColor: '#d0d0d0',
      borderWidth: 1,
      padding: [6, 10],
      extraCssText: 'border-radius:4px;box-shadow:0 2px 10px rgba(0,0,0,0.12)',
      textStyle: { color: INK, fontFamily: CHART_FONT, fontSize: 12 },
      // Crosshair rather than a vertical rule alone: reading a level off the y
      // axis is half of what a hover is for.
      axisPointer: {
        type: 'cross',
        animation: false,
        // R snaps the crosshair to the nearest real row. Only while the detail
        // popup is on: a dense view deliberately leaves it following the cursor.
        snap: detailShown,
        // Both crosshair lines in ECharts' own thin dashed grey (its default for the vertical one):
        // a solid black horizontal read as a heavy rule across the plot.
        lineStyle: { color: '#b7b9be', width: 1, type: 'dashed' },
        crossStyle: { color: '#b7b9be', width: 1, type: 'dashed' },
        label: { show: false },
      },
    },
    xAxis: isCategory
      ? {
          type: 'category',
          // Labels exactly as stored. A category axis says nothing about the
          // spacing between its ticks, which is the honest thing to say about
          // strings we could not parse into dates.
          data: labels,
          ...axis,
        }
      : isValue
        ? {
            type: 'value',
            ...axis,
            min: xRange?.min,
            max: xRange?.max,
            axisLabel: { ...axis.axisLabel, formatter: formatAxisNumber, hideOverlap: true },
            axisLine: { ...axis.axisLine, onZero: false },
          }
      : {
          type: 'time',
          ...axis,
          min: xRange?.min,
          max: xRange?.max,
          // Tick PLACEMENT stays ECharts' own, deliberately: the R script pins
          // six of them, which reads well on a fixed view and empties the axis
          // as soon as you drag-zoom inside them. Only the wording comes from
          // the frequency, so a zoomed-in view still labels itself.
          axisLabel: {
            ...axis.axisLabel,
            formatter: axisFrequency ? labelTick : undefined,
            // A time axis does not emit one row of ticks. ECharts' Time scale
            // builds SEVERAL levels of them -- the month boundaries are one
            // level, the regular interval another -- and draws every level,
            // giving the higher one a larger z2 so it lands on top
            // (AxisBuilder: `z2 = 10 + tick.time.level`). Nothing drops the
            // loser, so when a month boundary falls within a few pixels of an
            // interval tick the two labels are painted over each other: a five
            // month daily series ticked every ~15 days put 1 September under
            // the bold "Sep" and rendered it as "Sep1", and 2 August under
            // "Aug" as "Aug2".
            //
            // hideOverlap resolves it by dropping the loser instead of
            // stacking it, and drops the right one: it keeps the highest
            // `priority`, which IS that z2 (AxisBuilder:571), so the bold
            // month survives and the day that collided with it goes. ECharts
            // added this for exactly this case -- its own call site says "this
            // bit fixes the label overlap issue for the time chart", citing
            // apache/echarts#14266.
            //
            // Applied whether or not a frequency was found, because the
            // levels are the scale's doing rather than the wording's: with a
            // frequency the two colliding labels are formatted identically,
            // so the collision reads as one smeared label instead of two.
            hideOverlap: true,
          },
          // onZero false pins the axis to the bottom of the plot rather than
          // to y = 0 when zero happens to fall inside the range -- the same
          // correction helpers_echarts.R makes.
          axisLine: { ...axis.axisLine, onZero: false },
        },
    yAxis: yExtents.map((extent, side) => ({
      type: 'value',
      position: side ? 'right' : 'left',
      ...axis,
      ...yScale(extent, side),
      axisLine: { ...axis.axisLine, onZero: false },
    })),
    // The wheel is handled below (wheelZoom); dragging on the plot is the brush's.
    dataZoom: [{ type: 'inside', xAxisIndex: X_AXIS_INDEX, zoomOnMouseWheel: false }],
    // Drag-to-zoom is built on `brush`, not on the toolbox dataZoom feature's
    // own cursor mode: that mode is registered BY the toolbox feature, so
    // hiding its icons unregisters dragging with them, and showing them
    // desyncs their highlight from the cursor mode forced on below. `brush` is
    // a standalone component, so its cursor works with no toolbox at all.
    // `lineX` restricts a drag to an x-range, which is the only selection that
    // means anything for a time series.
    brush: {
      xAxisIndex: X_AXIS_INDEX,
      brushType: 'lineX',
      brushMode: 'single',
      throttleType: 'debounce',
      throttleDelay: 80,
      brushStyle: { borderWidth: 0, color: 'rgba(0, 0, 128, 0.10)' },
    },
    series,
  });

  syncSlider();
  chart.on('datazoom', syncSlider);
  chart.getZr().on('mousewheel', (e) => {
    const wheel = e.event as unknown as WheelEvent;
    if (!wheel.deltaY || !chart?.containPixel({ gridIndex: 0 }, [e.offsetX, e.offsetY])) return;
    wheel.preventDefault();
    const grid = chartModel().getComponent('grid').coordinateSystem.getRect();
    const [start, end] = wheelZoom(zoomWindow(), (e.offsetX - grid.x) / grid.width, wheel.deltaY, wheel.ctrlKey);
    chart.dispatchAction({ type: 'dataZoom', xAxisIndex: X_AXIS_INDEX, start, end });
  });

  // Turn the dragged range into a zoom, then clear the shape so the next drag
  // starts from a clean plot rather than on top of the last selection.
  chart.on('brushEnd', (params: unknown) => {
    const area = (params as { areas?: { range?: number[]; coordRange?: number[] }[] }).areas?.[0];
    const pixels = area?.range;
    const values = area?.coordRange;
    // `range` is in pixels and `coordRange` in axis values; the floor is
    // applied to the pixel one because it is about the gesture, not the data.
    // Always clear the shape, so an ignored click leaves no band behind.
    if (!values || values.length < 2 || values[0] === values[1]) {
      chart?.dispatchAction({ type: 'brush', areas: [] });
      return;
    }
    if (pixels && pixels.length >= 2 && Math.abs(pixels[1] - pixels[0]) < MIN_DRAG_PX) {
      chart?.dispatchAction({ type: 'brush', areas: [] });
      return;
    }
    chart?.dispatchAction({
      type: 'dataZoom',
      xAxisIndex: X_AXIS_INDEX,
      startValue: values[0],
      endValue: values[1],
    });
    chart?.dispatchAction({ type: 'brush', areas: [] });
  });

  // Read both percentage wheel events and value-based brush events. Counting
  // sorted positions also handles irregular dates without cloning chart data.
  const fullRange: [number, number] = isCategory
    ? [0, Math.max(0, labels.length - 1)]
    : [xRange?.min ?? 0, xRange?.max ?? 0];
  let visibleRange: [number, number] = fullRange;
  let selected: Record<string, boolean> = {};
  const whole = () => visibleRange[0] <= fullRange[0] && visibleRange[1] >= fullRange[1];
  // Zoomed in, the y axis spans what is on screen: the visible points of the series switched on.
  // The whole range has the axis the chart opened with. With nothing in view it stays as it is.
  const shownY = [...yExtents];
  const fitAxis = (seen: Extent | undefined, side: number) => {
    const shown = shownY[side];
    // One value has no span to fit: the axis stays while that value is on it.
    if (!seen || (seen.lo === seen.hi && shown && seen.lo >= shown.lo && seen.lo <= shown.hi)) return undefined;
    shownY[side] = seen;
    return yScale(seen, side);
  };
  const fitY = () => {
    if (!chart) return;
    const scales = yExtents.map((full, side) => {
      if (whole()) return fitAxis(full, side);
      let lo = Infinity, hi = -Infinity;
      for (const part of [data, low, high]) part.forEach((points, i) => {
        if (sides[i] !== side || selected[names[i]] === false) return;
        for (let index = 0; index < points.length; index++) {
          const point = points[index];
          const x = Array.isArray(point) ? point[0] : index;
          const y = Array.isArray(point) ? point[1] : point;
          if (y == null || !Number.isFinite(y) || x < visibleRange[0] || x > visibleRange[1]) continue;
          if (y < lo) lo = y;
          if (y > hi) hi = y;
        }
      });
      return fitAxis(finiteExtent([lo, hi]), side);
    });
    if (!scales.some(Boolean)) return;
    // Lazy: drawn once, in the same frame as the zoom that caused it, however many wheel events that frame had.
    chart.setOption({ yAxis: scales.map((scale) => scale ?? {}) }, { lazyUpdate: true });
    corner = undefined;
  };
  const pointsIn = (range: [number, number]) => positions.map((xs, i) =>
    selected[names[i]] === false ? 0 : countVisiblePoints(xs, range));
  // Two points of one series: enough for a line. One point of each of two series is a single date.
  const readable = (range: [number, number]) => pointsIn(range).some((n) => n >= 2);
  const syncDetail = () => {
    if (!chart) return;
    const visible = pointsIn(visibleRange).reduce((sum, n) => sum + n, 0);
    const want = reducedFrom === undefined && visible <= DETAIL_POINT_LIMIT;
    if (want === detailShown) return;
    detailShown = want;
    if (!want) { chart.dispatchAction({ type: 'hideTip' }); readoutEl.hidden = true; }
    chart.setOption({
      axisPointer: { triggerEmphasis: want },
      tooltip: { showContent: want, trigger: want ? 'axis' : 'none', axisPointer: { snap: want } },
      series: message.yColumns.map((_, i) => ({ id: `data-${i}`, ...detailStyle(mode, want) })),
    });
  };
  // Corner readout, in the top left or either bottom corner.
  // The corner is the one with the fewest visible points under it, and is found
  // again only after a zoom, a legend change or a resize, not on every hover.
  type Corner = 'tl' | 'bl' | 'br';
  const READOUT_PAD = 8; // .chart-canvas padding: ECharts' pixels start inside it
  let corner: { at: Corner; size: string } | undefined;
  const pickCorner = (): Corner => {
    let grid = { x: 0, y: 0, width: chart!.getWidth(), height: chart!.getHeight() };
    try {
      grid = chartModel().getComponent('grid').coordinateSystem.getRect();
    } catch { /* keeps the whole canvas: a coarser pick, never a failure */ }
    const w = Math.min(260, grid.width * 0.5);
    const h = Math.min(22 + 15 * message.yColumns.length, grid.height * 0.5);
    const boxes: Record<Corner, [number, number]> = {
      tl: [grid.x, grid.y],
      bl: [grid.x, grid.y + grid.height - h],
      br: [grid.x + grid.width - w, grid.y + grid.height - h],
    };
    const counts: Record<Corner, number> = { tl: 0, bl: 0, br: 0 };
    data.forEach((points, i) => {
      if (selected[names[i]] === false) return;
      points.forEach((point, index) => {
        const x = Array.isArray(point) ? point[0] : index;
        const y = Array.isArray(point) ? point[1] : point;
        if (y == null || !Number.isFinite(y) || x < visibleRange[0] || x > visibleRange[1]) return;
        const px = chart!.convertToPixel({ xAxisIndex: X_AXIS_INDEX, yAxisIndex: sides[i] }, [x, y]) as number[] | undefined;
        if (!px) return;
        for (const c of ['tl', 'bl', 'br'] as Corner[]) {
          if (px[0] >= boxes[c][0] && px[0] <= boxes[c][0] + w && px[1] >= boxes[c][1] && px[1] <= boxes[c][1] + h) counts[c]++;
        }
      });
    });
    return (['tl', 'bl', 'br'] as Corner[]).reduce((best, c) => (counts[c] < counts[best] ? c : best), 'tl' as Corner);
  };
  const placeReadout = (at: Corner): void => {
    const g = chartModel().getComponent('grid').coordinateSystem.getRect();
    const left = READOUT_PAD + g.x + 6;
    const bottom = plotEl.clientHeight - (READOUT_PAD + g.y + g.height) + 6;
    const right = plotEl.clientWidth - (READOUT_PAD + g.x + g.width) + 6;
    readoutEl.style.cssText = at === 'tl' ? `left:${left}px;top:${READOUT_PAD + g.y + 6}px`
      : at === 'bl' ? `left:${left}px;bottom:${bottom}px`
      : `right:${right}px;bottom:${bottom}px`;
  };
  showReadout = (parts) => {
    if (!parts || !detailShown) { readoutEl.hidden = true; return; }
    const size = `${plotEl.clientWidth}x${plotEl.clientHeight}`;
    if (corner?.size !== size) {
      corner = { at: pickCorner(), size };
      try { placeReadout(corner.at); } catch { readoutEl.style.cssText = 'left:14px;top:14px'; }
    }
    readoutEl.innerHTML = formatReadout(parts);
    readoutEl.hidden = false;
  };
  chart.getZr().on('globalout', () => { readoutEl.hidden = true; });

  // The x range the drawn points cover: all of it at first, then whatever a zoom re-read.
  const overview = { data, low, high };
  let loaded = fullRange;
  let undoing = false;
  chart.on('datazoom', (params: unknown) => {
    // A zoom onto fewer than two points is undone before it is drawn. Not when the view already had
    // fewer (series hidden, a one-row result), so there is always a way out.
    if (undoing) return; // back where it was: nothing to refit or re-read
    const next = zoomBounds(params as ZoomRange, fullRange, visibleRange, isCategory);
    if (!panning && !readable(next) && readable(visibleRange)) {
      undoing = true;
      chart?.dispatchAction({
        type: 'dataZoom', xAxisIndex: X_AXIS_INDEX,
        ...(whole() ? { start: 0, end: 100 } : { startValue: visibleRange[0], endValue: visibleRange[1] }),
      });
      undoing = false;
      return;
    }
    visibleRange = next;
    corner = undefined;
    if (next[0] < loaded[0] || next[1] > loaded[1]) {
      // Moved off the re-read points: the overview's until the new range is read.
      ({ data, low, high } = overview);
      loaded = fullRange;
      reducedFrom = message.reducedFrom;
      positions = positionsOf(data);
      chart!.setOption({ series: buildSeries!(mode) }, { replaceMerge: 'series' });
      armBrush();
      setHeading(message.rows.length);
    }
    syncDetail();
    fitY();
    if (!zoomable) return;
    // Once the gesture settles: the whole axis again after a reset, otherwise the visible range.
    clearTimeout(zoomTimer);
    const seq = ++zoomSeq;
    zoomTimer = setTimeout(() => vscode.postMessage({ command: 'chartZoom', seq, range: whole() ? null : visibleRange }), ZOOM_SETTLE_MS);
  });
  applyRange = (reply) => {
    if (reply.seq !== zoomSeq || !chart) return;
    if (reply.error || reply.truncated || !reply.columns || !reply.rows) {
      setHeading(reducedFrom !== undefined ? data[0]?.length ?? 0 : data.reduce((n, p) => n + p.length, 0),
        `zoom not re-read: ${reply.error ?? 'too many points'}`);
      return;
    }
    reducedFrom = reply.reducedFrom;
    loaded = whole() ? fullRange : visibleRange;
    ({ data, low, high } = read(reply.columns, reply.rows, reducedFrom !== undefined));
    positions = positionsOf(data);
    corner = undefined;
    // replaceMerge keeps the zoom, brush and legend selection, as the mark toggle does.
    chart.setOption({ series: buildSeries!(mode) }, { replaceMerge: 'series' });
    armBrush();
    setHeading(reducedFrom !== undefined ? reply.rows.length : data.reduce((n, p) => n + p.length, 0));
    syncDetail();
    fitY();
  };
  chart.on('legendselectchanged', (params: unknown) => {
    selected = (params as { selected: Record<string, boolean> }).selected;
    corner = undefined;
    syncDetail();
    fitY();
  });

  armBrush();
}

window.addEventListener('message', (event: MessageEvent<ChartMessage>) => {
  const message = event.data;
  if (message.command === 'chart') render(message);
  else if (message.command === 'chartRange') applyRange?.(message);
  else if (message.command === 'chartError') showMessage(message.message);
});

// ECharts sizes itself once at init and does not watch its container, so a
// split-pane drag or a window resize leaves the canvas at its old size.
window.addEventListener('resize', () => { chart?.resize(); fitLegend?.(); });

showMessage('Loading…');
// The host holds the first chart until this arrives: a webview created a
// moment ago has not run this script yet, and a postMessage sent before it
// does is dropped with no error anywhere.
vscode.postMessage({ command: 'ready' });

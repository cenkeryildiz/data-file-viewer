/**
 * G1: a query result larger than FULL_RESULT_ROWS stays in the native worker as a DuckDB temp table
 * (columnar, converted only per window) and the grid reads it a window at a time. Results at or below it are read whole, exactly as before, so every whole-result
 * feature (client sort, diff, range previews) keeps working unchanged for them.
 */

/** The previous native row cap: everything up to it keeps the full-result path. */
export const FULL_RESULT_ROWS = 100_000;
/** Maximum array length supported by JavaScript for grid indexing. */
export const WINDOWED_MAX_ROWS = 0xFFFFFFFF;
/** Rows per window: the native page maximum. */
export const WINDOW_ROWS = 1000;
/** Windows the webview keeps; the farthest from the viewport are dropped first. */
export const KEPT_WINDOWS = 12;

/** A held native result. Host-only: the webview sees just the token and the row count. */
export interface ResultWindow { handle: string; revision: string; rows: number; columns: number }

/** What the webview is told about a windowed result. */
export interface WindowedInfo { token: number; rows: number }

/** A sparse row array of the full length, with the first window filled. */
export function sparseRows(first: unknown[][], total: number): unknown[][] {
  const rows = new Array<unknown[]>(total);
  for (let i = 0; i < first.length && i < total; i++) rows[i] = first[i];
  return rows;
}

/** Window indices covering rows [start, end). */
export function windowsFor(start: number, end: number): number[] {
  const out: number[] = [];
  for (let w = Math.floor(start / WINDOW_ROWS); w * WINDOW_ROWS < end; w++) out.push(w);
  return out;
}

/** Which windows are loaded or requested for one windowed result; the rows array itself is mutated in place. */
export class WindowTracker {
  private loaded = new Set<number>();
  private pending: number | undefined;
  private failed = new Set<number>();
  constructor(readonly token: number, readonly rows: unknown[][]) {
    if (rows.length && rows[Math.min(WINDOW_ROWS, rows.length) - 1] !== undefined) this.loaded.add(0);
  }

  /** Request one visible window at a time; rapid scrolls must not queue obsolete reads. */
  request(start: number, end: number): number[] {
    if (this.pending !== undefined) return [];
    const wanted = windowsFor(start, Math.min(end, this.rows.length)).find(w => !this.loaded.has(w) && !this.failed.has(w));
    if (wanted === undefined) return [];
    this.pending = wanted;
    return [wanted];
  }

  /** Store only the outstanding window. */
  fill(offset: number, rows: unknown[][], visibleStart: number): boolean {
    const w = offset / WINDOW_ROWS;
    if (!Number.isSafeInteger(w) || this.pending !== w) return false;
    this.pending = undefined;
    if (rows.length !== Math.min(WINDOW_ROWS, this.rows.length - offset)) {
      this.failed.add(w);
      return false;
    }
    rows.forEach((row, i) => { this.rows[offset + i] = row; });
    this.loaded.add(w);
    this.evict(Math.floor(visibleStart / WINDOW_ROWS));
    return true;
  }

  fail(offset: number): boolean {
    const w = offset / WINDOW_ROWS;
    if (this.pending !== w) return false;
    this.pending = undefined;
    this.failed.add(w);
    return true;
  }

  hasFailed(start: number, end: number): boolean {
    return windowsFor(start, end).some(w => this.failed.has(w));
  }

  retryFailed(): void { this.failed.clear(); }

  private evict(near: number): void {
    if (this.loaded.size <= KEPT_WINDOWS) return;
    const far = [...this.loaded].sort((a, b) => Math.abs(b - near) - Math.abs(a - near));
    for (const w of far.slice(0, this.loaded.size - KEPT_WINDOWS)) {
      this.loaded.delete(w);
      const end = Math.min(this.rows.length, (w + 1) * WINDOW_ROWS);
      for (let i = w * WINDOW_ROWS; i < end; i++) delete this.rows[i];
    }
  }
}

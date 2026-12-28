import { QueryPolicyError, QUERY_LIMITS, validateSqlSize } from './queryPolicy';
import type { DetectedTableFilter } from './duckdbConnection';
import { WINDOWED_MAX_ROWS, WINDOW_ROWS } from './resultWindow';

const operators = new Set(['contains', 'equals', 'notEquals', 'gt', 'gte', 'lt', 'lte', 'between', 'isBlank', 'isNotBlank']);
const record = (v: unknown): v is Record<string, unknown> => !!v && typeof v === 'object' && !Array.isArray(v);
const text = (v: unknown, max = 4000): v is string => typeof v === 'string' && v.length <= max;
const series = (v: unknown) => Array.isArray(v) && v.length > 0 && v.length <= 100 && v.every((name) => text(name));
const integer = (v: unknown, min: number, max: number): v is number => Number.isSafeInteger(v) && Number(v) >= min && Number(v) <= max;
function reject(): never { throw new QueryPolicyError('Invalid or oversized query request.'); }

export function validateTableFilters(filters: unknown, sort: unknown, limit: unknown): asserts filters is DetectedTableFilter[] {
  if (!Array.isArray(filters) || filters.length > QUERY_LIMITS.filters || !integer(limit, 0, 100_000)) reject();
  for (const filter of filters) {
    if (!record(filter) || !text(filter.column) || !text(filter.operator) || !operators.has(filter.operator) ||
      (filter.value !== undefined && !text(filter.value, QUERY_LIMITS.filterChars)) ||
      (filter.valueTo !== undefined && !text(filter.valueTo, QUERY_LIMITS.filterChars))) reject();
    if (Object.keys(filter).some(key => !['column', 'operator', 'value', 'valueTo'].includes(key))) reject();
  }
  if (sort !== undefined && (!record(sort) || !text(sort.column) || !text(sort.direction) || !['asc', 'desc'].includes(sort.direction) ||
    Object.keys(sort).some(key => !['column', 'direction'].includes(key)))) reject();
}

/** Validate untrusted transport values before any native/file operation. */
export function validateQueryMessage(message: unknown): asserts message is Record<string, unknown> & { command: string } {
  if (!record(message) || !text(message.command, 80)) reject();
  let encoded: string;
  try { encoded = JSON.stringify(message); } catch { return reject(); }
  if (Buffer.byteLength(encoded) > 512 * 1024 || Object.hasOwn(message, '__proto__') || Object.hasOwn(message, 'constructor') || Object.hasOwn(message, 'prototype')) reject();
  if (message.requestId !== undefined && !integer(message.requestId, 1, Number.MAX_SAFE_INTEGER)) reject();
  if (message.generation !== undefined && !integer(message.generation, 0, Number.MAX_SAFE_INTEGER)) reject();
  switch (message.command) {
    case 'invalidateRange': return;
    case 'deriveColumn':
      if (!integer(message.token, 1, Number.MAX_SAFE_INTEGER) || !integer(message.after, 0, 16383)) reject();
      return;
    case 'resultWindow':
      // G1: a window start inside a held result; the host still checks the token is the held one.
      if (!integer(message.token, 1, Number.MAX_SAFE_INTEGER) || !integer(message.offset, 0, WINDOWED_MAX_ROWS - 1) || Number(message.offset) % WINDOW_ROWS !== 0) reject();
      return;
    case 'copyResultLatex':
      if (!integer(message.token, 1, Number.MAX_SAFE_INTEGER) || (message.range !== undefined && !text(message.range, 40))) reject();
      return;
    case 'queryRange':
      if (!text(message.range, 40) || !integer(message.token, 1, Number.MAX_SAFE_INTEGER) ||
        (message.offset !== undefined && !integer(message.offset, 0, 1048575))) reject();
      return;
    case 'useRangeAsTable':
      if (!text(message.range, 40) || !integer(message.token, 1, Number.MAX_SAFE_INTEGER) ||
        (message.headerRow !== null && !integer(message.headerRow, 1, 1048576))) reject();
      return;
    case 'ready': case 'cancelQuery': case 'diffQuery': return;
    case 'queryCatalog':
      if (message.cursor !== undefined && !integer(message.cursor, 0, 1_000_000)) reject();
      return;
    case 'queryTarget': case 'queryTargetSql':
      if (!text(message.targetId, 128) || !integer(message.generation, 0, Number.MAX_SAFE_INTEGER)) reject();
      return;
    case 'runQuery':
      validateSqlSize(message.sql);
      if (message.sheetPreview !== undefined && !text(message.sheetPreview)) reject();
      if (message.selectionSeq !== undefined && !integer(message.selectionSeq, 0, Number.MAX_SAFE_INTEGER)) reject();
      return;
    case 'saveSqlDraft':
      // Empty clears the draft; otherwise the same ceiling as any SQL.
      if (typeof message.sql !== 'string' || Buffer.byteLength(message.sql, 'utf8') > QUERY_LIMITS.sqlBytes) reject();
      return;
    case 'sortQuery':
      if (!text(message.column) || !text(message.direction) || !['asc', 'desc'].includes(message.direction)) reject();
      return;
    case 'runCombinedQuery': if (!text(message.table)) reject(); return;
    case 'retrySheetPreparation': if (!text(message.sheet)) reject(); return;
    case 'inspectFormula':
      if (!integer(message.row, 1, 1_048_576) || typeof message.column !== 'string' || !/^[A-Z]{1,3}$/.test(message.column) ||
        !integer(message.seq, 0, Number.MAX_SAFE_INTEGER)) reject();
      return;
    case 'toggleSafeMode':
      if ([message.safeMode, message.backupBeforeWrite, message.checkForChanges].some(value => typeof value !== 'boolean')) reject();
      return;
    case 'columnStats':
      if (!text(message.column) || !text(message.statsKind) || !['numeric', 'datetime', 'other'].includes(message.statsKind) ||
        (message.limit !== undefined && !integer(message.limit, 1, 1000))) reject();
      return;
    case 'toggleLiveRefresh':
      if (typeof message.enabled !== 'boolean') reject();
      if (message.intervalMs !== undefined && !integer(message.intervalMs, 250, 86_400_000)) reject();
      return;
    case 'setLiveRefreshInterval': if (!integer(message.intervalMs, 250, 86_400_000)) reject(); return;
    case 'chartQuery':
      if (!text(message.xColumn) || typeof message.xIsText !== 'boolean' ||
        (message.xIsCategory !== undefined && typeof message.xIsCategory !== 'boolean') ||
        (message.xIsRow !== undefined && typeof message.xIsRow !== 'boolean') ||
        (message.xDateColumn !== undefined && (!text(message.xDateColumn) || message.xIsRow === true)) ||
        (message.xIsValue !== undefined && typeof message.xIsValue !== 'boolean') ||
        (message.refresh !== undefined && typeof message.refresh !== 'boolean') ||
        !series(message.yColumns)) reject();
      return;
    case 'sheetTableQuery': case 'sheetTableStats': case 'sheetTableChart': case 'sheetTableSql':
      if (!text(message.table) || (message.column !== undefined && !text(message.column))) reject();
      if (message.command === 'sheetTableChart' && !series(message.yColumns)) reject();
      if ((message.xColumn !== undefined && !text(message.xColumn)) ||
        (message.refresh !== undefined && typeof message.refresh !== 'boolean') ||
        (message.xIsRow !== undefined && typeof message.xIsRow !== 'boolean') ||
        (message.xDateColumn !== undefined && (!text(message.xDateColumn) || message.xIsRow === true))) reject();
      validateTableFilters(message.filters, message.sort, message.limit);
      return;
    case 'updateCell':
      if (Object.keys(message).some(key => !['command', 'column', 'newValue', 'rowValues', 'requestId', 'generation'].includes(key))) reject();
      if (!text(message.column) || !record(message.rowValues) || Object.keys(message.rowValues).length > 10_000) reject();
      for (const value of [...Object.values(message.rowValues), message.newValue]) {
        if (value !== null && typeof value !== 'string' && typeof value !== 'boolean' && !(typeof value === 'number' && Number.isFinite(value))) reject();
      }
      return;
    default: reject();
  }
}

import { formatValue, type StatsKind } from './gridFormat';

/** Render the captured grid values; refuse partial or oversized results. No SQL is re-executed. */
export function resultToLatex(columns: string[], rows: unknown[][], kinds: StatsKind[], truncated = false): string {
  const narrow = 'Enter a smaller Result range, or narrow the query with LIMIT or fewer columns.';
  if (truncated) throw new RangeError(`This result was capped at ${rows.length} rows × ${columns.length} columns. ${narrow}`);
  if (rows.length > 500 || columns.length > 30) throw new RangeError(`This result has ${rows.length} rows × ${columns.length} columns; the copy limit is 500 rows × 30 columns. ${narrow}`);
  if (!columns.length || columns.length !== kinds.length || rows.some(row => row.length !== columns.length))
    throw new RangeError('This result has incomplete column metadata. Run the query again.');
  const escapes: Record<string, string> = { '\\': '\\textbackslash{}', '&': '\\&', '%': '\\%', '$': '\\$', '#': '\\#',
    '_': '\\_', '{': '\\{', '}': '\\}', '~': '\\textasciitilde{}', '^': '\\textasciicircum{}' };
  const escape = (text: string) => text.replace(/\r\n|[\r\n\u2028\u2029]/g, ' ')
    .replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, ' ')
    .replace(/[\\&%$#_{}~^]/g, c => escapes[c]);
  const line = (cells: string[]) => `${cells.map(escape).join(' & ')} \\\\`;
  return ['\\begin{table}', '\\centering', `\\begin{tabular}{${kinds.map(k => k === 'numeric' ? 'r' : 'l').join('')}}`,
    '\\hline', line(columns), '\\hline', ...rows.map(row => line(row.map((cell, i) => formatValue(cell, kinds[i])))),
    '\\hline', '\\end{tabular}', '\\end{table}', ''].join('\n');
}

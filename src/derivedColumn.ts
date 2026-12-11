import { quoteIdent } from './backend/sql';
import { QueryPolicyError, validateSqlSize } from './queryPolicy';
import { destructiveReason, hasMultipleStatements, stripCommentsAndLiterals } from './sqlSafety';

/** Add a calculated result column; execution still uses the normal read-only query path. */
export function derivedColumnSql(sql: string, columns: string[], after: number, name: string, expression: string): string {
  name = name.trim(); expression = expression.trim();
  if (!Number.isSafeInteger(after) || after < 0 || after >= columns.length)
    throw new QueryPolicyError('Choose a column in the current result.');
  const folded = columns.map(c => c.toLowerCase());
  if (new Set(folded).size !== columns.length) throw new QueryPolicyError('Give duplicate result columns distinct SQL aliases first.');
  if (!name || name.length > 128 || /[\u0000-\u001f]/.test(name) || folded.includes(name.toLowerCase()))
    throw new QueryPolicyError('Choose a unique column name of 1–128 characters.');
  if (!expression || stripCommentsAndLiterals(expression).includes(';') || destructiveReason(`SELECT ${expression}`))
    throw new QueryPolicyError('Enter one read-only SQL expression, such as price * quantity.');
  let source = sql.trim();
  if (hasMultipleStatements(source) || destructiveReason(source)) throw new QueryPolicyError('Run one read-only result query first.');
  if (source.endsWith(';')) source = source.slice(0, -1);
  else if (stripCommentsAndLiterals(source).includes(';')) throw new QueryPolicyError('Remove comments after the final semicolon before adding a column.');
  const fields = columns.map(quoteIdent);
  fields.splice(after + 1, 0, `(\n${expression}\n) AS ${quoteIdent(name)}`);
  const result = `SELECT\n  ${fields.join(',\n  ')}\nFROM (\n${source}\n) AS "__dfv_source";`;
  validateSqlSize(result);
  return result;
}

/** The table a bare `SELECT * FROM t` reads: only then are the result's rows the file's rows, 1:1 and in order. */
export function wholeTableOf(sql: string): string | undefined {
  const match = /^select\s+\*\s+from\s+("(?:[^"]|"")+"|[a-zA-Z_][a-zA-Z0-9_]*)\s*;?$/i.exec(sql.trim());
  return match ? (match[1].startsWith('"') ? match[1].slice(1, -1).replace(/""/g, '"') : match[1]) : undefined;
}

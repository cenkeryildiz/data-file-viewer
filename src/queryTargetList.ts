import type { QueryTarget } from './queryCatalog';

export interface QueryTargetGroup {
  label: string;
  options: { id: string; label: string }[];
}

/**
 * The Query table picker's contents.
 *
 * With a worksheet open, only that sheet is listed: its raw grid under
 * "Worksheet", its detected tables under "Tables". A table on another sheet
 * cannot be outlined on the grid in front of you, so listing it only invites a
 * choice that shows nothing. In a database file (.duckdb, .sqlite…) the table
 * chosen on the left is the only one listed too: the sidebar is where you switch.
 * Nothing chosen yet, or a choice the loaded catalog page lacks (a synthesized
 * `_combined` view): every table, grouped by catalog.schema.
 */
export function groupQueryTargets(targets: Iterable<QueryTarget>, openSheet?: string): QueryTargetGroup[] {
  const all = [...targets];
  const raw = openSheet === undefined ? undefined : all.find((t) => t.rawWorksheet && t.name === openSheet);
  if (openSheet !== undefined && all.some((t) => t.rawWorksheet || t.worksheet !== undefined)) {
    const prefix = `${openSheet} · `;
    const tables = all
      .filter((t) => !t.rawWorksheet && t.worksheet === openSheet)
      .map((t) => {
        const name = t.name.startsWith(prefix) ? t.name.slice(prefix.length) : t.name;
        return { id: t.id, label: `${name}${t.range ? ` — ${t.range}` : ''}` };
      });
    const groups: QueryTargetGroup[] = raw ? [
      { label: 'Worksheet', options: [{ id: raw.id, label: `${raw.name} — whole sheet (A, B, C…)` }] },
    ] : [];
    if (tables.length > 0) groups.push({ label: 'Tables', options: tables });
    return groups;
  }

  const chosen = openSheet === undefined ? [] : all.filter((t) => t.name === openSheet);
  const groups = new Map<string, QueryTargetGroup>();
  for (const target of chosen.length > 0 ? chosen : all) {
    const groupName = target.worksheet ?? `${target.catalog}.${target.schema}`;
    let group = groups.get(groupName);
    if (!group) {
      group = { label: groupName, options: [] };
      groups.set(groupName, group);
    }
    const label = target.rawWorksheet
      ? `${target.name} — Raw worksheet (A, B, C…)${target.prepared ? '' : ' — not prepared'}`
      : `${target.name}${target.range ? ` — ${target.range}` : ''}`;
    group.options.push({ id: target.id, label });
  }
  return [...groups.values()];
}

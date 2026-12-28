import type { QueryColumn, QueryTarget } from '../../queryCatalog';
import { groupQueryTargets, type QueryTargetGroup } from '../../queryTargetList';

/** How many queries the viewer wrote itself Undo goes back through; the user's own are never dropped. */
export const MAX_GENERATED_UNDO = 20;

/**
 * The Query table picker's data for one document's view (EX-03), without DOM.
 *
 * Owns the catalog page cache, the chosen target, its columns for completion,
 * the catalog generation every reply is checked against, and the queries Undo
 * goes back to. The view renders from it; nothing here is
 * shared between documents.
 */
export class QueryPicker {
  readonly targets = new Map<string, QueryTarget>();
  readonly columns = new Map<string, QueryColumn[]>();
  private readonly drafts: { sql: string; own: boolean }[] = [];
  selected: QueryTarget | undefined;
  nextCursor: number | undefined;
  /** The query catalog generation this picker currently describes. */
  generation = 0;
  private catalogRequestId = 0;
  private targetRequestId: number | undefined;
  /** A→B→A is a new choice even when the target's worksheet name matches again. */
  private targetSelectionSeq: number | undefined;
  /** The last query the viewer itself put in the editor; anything else there is the user's work. */
  generatedSql = '';

  /** Remember which outgoing request a reply must answer to be accepted. */
  noteRequest(command: unknown, requestId: number, selectionSeq: number): void {
    if (['queryTarget', 'queryTargetSql', 'sheetTableSql'].includes(String(command))) {
      this.targetRequestId = requestId;
      this.targetSelectionSeq = selectionSeq;
    }
    if (command === 'queryCatalog') this.catalogRequestId = requestId;
  }

  /**
   * Apply a catalog page. `ignored` for a reply to an older request or an older
   * generation; `reset` when the source changed and the old choice was dropped.
   */
  acceptCatalog(message: { targets: QueryTarget[]; generation: number; cursor: number; nextCursor?: number; requestId?: number }): 'ignored' | 'applied' | 'reset' {
    if (message.requestId !== this.catalogRequestId) return 'ignored';
    if (message.generation < this.generation) return 'ignored';
    let outcome: 'applied' | 'reset' = 'applied';
    if (message.generation !== this.generation) {
      this.targets.clear(); this.columns.clear(); this.selected = undefined;
      outcome = 'reset';
    }
    this.generation = message.generation;
    if (message.cursor === 0) this.targets.clear();
    for (const target of message.targets) this.targets.set(target.id, target);
    // The fresh copy, not the one selected earlier: a raw worksheet only gains
    // its used-range bounds once the sheet has been prepared.
    if (this.selected) this.selected = this.targets.get(this.selected.id);
    this.nextCursor = message.nextCursor;
    return outcome;
  }

  /** Columns for one target, as the reply to its own request. */
  acceptDetails(message: { target: QueryTarget; columns: QueryColumn[]; requestId?: number }, selectionSeq: number): boolean {
    if (message.requestId === undefined || message.requestId !== this.targetRequestId || selectionSeq !== this.targetSelectionSeq) return false;
    if (message.target.generation !== this.generation) return false;
    this.targets.set(message.target.id, message.target);
    this.columns.set(message.target.id, message.columns);
    if (!this.selected || this.selected.id === message.target.id) this.selected = message.target;
    return true;
  }

  /**
   * A generated SQL draft for a target replaces the editor text; the text it
   * replaces is kept for Undo.
   */
  acceptSqlDraft(message: { target: QueryTarget; sql?: string; requestId?: number }, editorText: string, selectionSeq: number): 'ignored' | 'accepted' {
    if (message.requestId === undefined || message.requestId !== this.targetRequestId || selectionSeq !== this.targetSelectionSeq) return 'ignored';
    if (message.target.generation !== this.generation) return 'ignored';
    this.keepDraft(editorText);
    this.generatedSql = message.sql ?? '';
    this.selected = message.target; this.targets.set(message.target.id, message.target);
    return 'accepted';
  }

  /** Remember a query about to be replaced. */
  keepDraft(sql: string): void {
    if (!sql || this.drafts.at(-1)?.sql === sql) return;
    this.drafts.push({ sql, own: sql !== this.generatedSql });
    if (this.drafts.filter(d => !d.own).length > MAX_GENERATED_UNDO) this.drafts.splice(this.drafts.findIndex(d => !d.own), 1);
  }

  /** The query before the one in the editor, if any. */
  restoreDraft(current?: string): string | undefined {
    let draft = this.drafts.pop();
    while (draft && draft.sql === current) draft = this.drafts.pop();
    if (draft && !draft.own) this.generatedSql = draft.sql;
    return draft?.sql;
  }
  get hasDrafts(): boolean { return this.drafts.length > 0; }

  select(id: string): QueryTarget | undefined {
    this.selected = this.targets.get(id);
    return this.selected;
  }

  /** A target never stays chosen once another sheet, or another database table, is selected on the left. */
  dropForeignSelection(sheet: string | undefined): void {
    const s = this.selected;
    if (s && (s.worksheet !== undefined ? s.worksheet !== sheet : sheet !== undefined && s.name !== sheet)) this.selected = undefined;
  }

  groups(openSheet: string | undefined): QueryTargetGroup[] {
    return groupQueryTargets(this.targets.values(), openSheet);
  }

  /** SQL completion schema: catalog → schema → table → columns. */
  completionSchema(): Record<string, Record<string, Record<string, { label: string; type: string; detail: string }[]>>> {
    const schema: Record<string, any> = Object.create(null);
    for (const target of this.targets.values()) {
      const catalog = schema[target.catalog] ??= Object.create(null);
      const namespace = catalog[target.schema] ??= Object.create(null);
      namespace[target.name] = (this.columns.get(target.id) ?? []).map(column => ({ label: column.name, type: 'property', detail: column.type }));
    }
    return schema;
  }
}

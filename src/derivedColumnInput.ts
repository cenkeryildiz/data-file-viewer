import * as vscode from 'vscode';
import type { QueryFunction } from './backend/types';
import { queryDiagnostic } from './queryDiagnostics';

const windowExamples: vscode.QuickPickItem[] = [
  { label: 'a / NULLIF(b, 0)', description: 'Arithmetic', detail: 'Divide two columns and return NULL for zero denominators.' },
  { label: 'LAG(a) OVER (ORDER BY date)', description: 'Window', detail: 'Previous value in date order. Use LEAD for the next value.' },
  { label: 'AVG(a) OVER (ORDER BY date ROWS BETWEEN 19 PRECEDING AND CURRENT ROW)', description: 'Window', detail: '20-row moving average.' },
  { label: 'REGR_SLOPE(a, b) OVER ()', description: 'Window', detail: 'Regression slope of a on b using complete pairs.' },
  { label: 'ROW_NUMBER() OVER (ORDER BY date)', description: 'Window', detail: 'Sequential row numbers. RANK and DENSE_RANK also support ties.' },
  { label: 'CASE WHEN a > b THEN 1 ELSE 0 END', description: 'Conditional', detail: 'Calculate a value for each row according to a condition.' },
];

/** The info picker is separate from the input; returning from it restores the exact draft. */
export async function promptDerivedExpression(loadFunctions: () => Promise<QueryFunction[]>): Promise<string | undefined> {
  let draft = '';
  while (true) {
    const input = vscode.window.createInputBox();
    const info = { iconPath: new vscode.ThemeIcon('info'), tooltip: 'Available SQL functions and examples' };
    input.title = 'New calculated column';
    input.prompt = 'SQL expression, for example price * quantity or ln(amount). Uses the current query result.';
    input.value = draft;
    input.ignoreFocusOut = true;
    input.buttons = [info];
    let action: 'accept' | 'help' | 'cancel';
    try {
      action = await new Promise<typeof action>(resolve => {
        input.onDidAccept(() => resolve('accept'));
        input.onDidHide(() => resolve('cancel'));
        input.onDidTriggerButton(button => { if (button === info) resolve('help'); });
        input.show();
      });
      draft = input.value;
    } finally { input.dispose(); }
    if (action === 'accept') return draft;
    if (action === 'cancel') return undefined;
    let functions: QueryFunction[] = [];
    try { functions = await loadFunctions(); }
    catch (error) { void vscode.window.showWarningMessage(`Couldn't load the function catalog: ${queryDiagnostic(error).message}`); }
    const items = functions.map(f => ({
      label: `${f.name}(${f.parameters.replace(/^\[|\]$/g, '')})`,
      description: f.kind,
      detail: f.kind === 'aggregate' ? `${f.description} For a calculated column, use OVER (...).`.trim() : f.description,
    }));
    await vscode.window.showQuickPick([...windowExamples, ...items], {
      title: 'Available SQL functions', placeHolder: 'Search for a function or calculation. Esc returns to your expression.',
      matchOnDescription: true, matchOnDetail: true, ignoreFocusOut: true,
    });
  }
}

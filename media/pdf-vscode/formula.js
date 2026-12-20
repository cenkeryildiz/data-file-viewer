/* Insert and edit formulas (MATH-2) from the Edit workspace. Two toolbar tools: Insert Formula (click where the formula's baseline starts) and
 * Edit Formula (click a formula this editor inserted). Both open one small source box; Apply sends formula.insert or formula.replace through the
 * host and lets the viewer's own afterEdit/refreshUndo redraw the page. A refusal keeps the box open with the engine's reason. */
(() => {
  const MAX_BYTES = 16 * 1024; // the engine's formula.rs MAX_SOURCE
  // The engine's typed refusals (ErrorBody.reason), as a short heading before its own message.
  const HEADING = { invalid_syntax: 'Syntax error', unsupported_syntax: 'Not supported', missing_glyph: 'Missing symbol',
    source_too_large: 'Too long', renderer_output_limit: 'Too large to draw' };
  const round = (v) => Math.round(v * 100) / 100;

  /* A click is sent as the displayed point (origin top-left, rotation and CropBox applied); the engine maps it through the page's view
   * matrix and returns each formula's displayed rectangle (`rect`) for hit-testing. */
  const toUser = (page, pt) => ({ x: round(pt.x), y: round(pt.y), space: 'display' });
  /* The formula under displayed point `pt`, smallest first so a formula inside another one wins. */
  function hit(formulas, page, pt, slop = 2) {
    const area = (f) => (f.rect[2] - f.rect[0]) * (f.rect[3] - f.rect[1]);
    return formulas.filter((f) => f.page === page.index && f.rect
      && pt.x >= f.rect[0] - slop && pt.x <= f.rect[2] + slop && pt.y >= f.rect[1] - slop && pt.y <= f.rect[3] + slop)
      .sort((x, y) => area(x) - area(y))[0] || null;
  }
  const refusalText = (e) => {
    const reason = e?.body?.reason ?? e?.reason;
    const detail = e?.body?.detail ?? e?.message ?? 'The formula was not applied.';
    return HEADING[reason] ? `${HEADING[reason]}: ${detail}` : detail;
  };
  globalThis.DfvFormula = { toUser, hit, refusalText };

  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool || document.getElementById('formula-insert')) return;

  const ICON = '<svg viewBox="0 0 20 20"><path d="M4.5 3h11v2.6h-1.6V4.6H7.4l4.2 5.4-4.2 5.4h6.5v-1h1.6V17h-11v-1.4L9.5 10 4.5 4.4z"/></svg>';
  const tool = (id, label, title) => {
    const b = document.createElement('button');
    b.id = id; b.type = 'button'; b.className = 'tbtn wide'; b.title = title; b.setAttribute('aria-pressed', 'false');
    b.innerHTML = `${ICON}<span>${label}</span>`;
    document.getElementById('workspace-parking').append(b);
    PDFUI.addTool(id, 'edit', 'stylegroup');
    return b;
  };
  const buttons = { insert: tool('formula-insert', 'Insert Formula', 'Insert a formula: click where it should start'),
    edit: tool('formula-edit', 'Edit Formula', 'Edit a formula: click an inserted formula or an isolated pdfTeX formula') };

  const dialog = document.createElement('dialog');
  dialog.id = 'formula-box';
  dialog.innerHTML = `<h2 id="formula-box-title"></h2>
    <label for="formula-box-source">LaTeX source</label>
    <textarea id="formula-box-source" rows="4" spellcheck="false" autocomplete="off"></textarea>
    <div id="formula-box-options"><label><input type="checkbox" id="formula-box-display"> Display style</label>
      <label>Size <input type="number" id="formula-box-size" min="1" max="400" step="0.5"> pt</label></div>
    <p id="formula-box-status" role="status"></p>
    <div><button type="button" id="formula-box-apply">Apply</button><button type="button" id="formula-box-cancel">Cancel</button></div>`;
  document.body.append(dialog);
  const $f = (id) => dialog.querySelector(`#formula-box-${id}`);
  const source = $f('source'), display = $f('display'), size = $f('size'), status = $f('status'), apply = $f('apply');

  let kinds = [];    // edit kinds the host allows (get_capabilities)
  let mode = null;   // 'insert' | 'edit' while a tool waits for a click
  let draft = null;  // the open box: { kind, base, busy, attempted }
  let swallow = false;

  const bytes = () => new TextEncoder().encode(source.value).length;
  const sizeOk = () => size.value !== '' && size.checkValidity();
  function sync() {
    const n = bytes();
    apply.disabled = !draft || draft.busy || draft.attempted || !source.value.trim() || n > MAX_BYTES || !sizeOk();
    source.disabled = display.disabled = size.disabled = !!draft?.busy;
    if (draft && !draft.busy && !draft.attempted && !source.getAttribute('aria-invalid')) status.textContent = `${n.toLocaleString()} / ${MAX_BYTES.toLocaleString()} bytes`;
  }
  const say = (text, invalid = false) => { status.textContent = text; if (invalid) source.setAttribute('aria-invalid', 'true'); else source.removeAttribute('aria-invalid'); };
  function setMode(next) {
    mode = mode === next ? null : next;
    for (const [k, b] of Object.entries(buttons)) { b.classList.toggle('on', mode === k); b.setAttribute('aria-pressed', String(mode === k)); }
    if (mode) { formulaMode(false); setActiveMarkup(null); }
    document.getElementById('pages')?.classList.toggle('boxing', !!mode);
    if (mode) toast(mode === 'insert' ? 'Click where the formula should start.' : 'Click the formula to edit.', 'ok');
  }
  function open(kind, base, text, opts) {
    draft = { kind, base, busy: false, attempted: false };
    $f('title').textContent = kind === 'formula.insert' ? 'Insert formula' : kind === 'formula.replace_pdftex' ? 'Replace pdfTeX formula' : 'Edit formula';
    source.value = text; display.checked = opts.display; size.value = String(opts.size);
    say(''); sync();
    if (kind === 'formula.replace_pdftex') say('Type the replacement LaTeX. The original LaTeX is not stored in this PDF; unsupported source structures are refused.');
    dialog.showModal(); source.focus();
  }
  function close() {
    draft = null; dialog.close(); setMode(mode); // one-shot: the tool is released with the box
    document.getElementById('stage')?.focus({ preventScroll: true });
  }

  async function onPoint(pt) {
    const page = S.doc.pages.find((p) => p.index === pt.index);
    if (!page || undoBlocked()) return toast(page ? `Not now: ${undoBlocked()}.` : 'No such page.', 'warn');
    const base = { doc: S.doc.doc, expected_revision: S.revision };
    if (mode === 'insert') return open('formula.insert', { ...base, page: pt.index, ...toUser(page, pt) }, '', { display: false, size: 12 });
    let list;
    try { list = await request('list_formulas', {}); } catch (e) { return toast(refusalText(e), 'err'); }
    const f = list.doc === S.doc.doc && hit(list.formulas, page, pt);
    if (!f && !kinds.includes('formula.replace_pdftex')) return toast('Editing a formula typeset by LaTeX is not available in this version. Formulas inserted with this editor can be edited.', 'warn');
    if (!f) return open('formula.replace_pdftex', { ...base, page: pt.index, ...toUser(page, pt) }, '', { display: false, size: 12 });
    open('formula.replace', { doc: list.doc, expected_revision: list.revision, xref: f.xref }, f.source, { display: f.display, size: f.size });
  }

  async function send() {
    if (apply.disabled) return;
    const d = draft, why = undoBlocked();
    if (why) return say(`Not now: ${why}.`);
    d.busy = true; sync(); say('Applying and verifying…');
    try {
      const r = await request(d.kind, { ...d.base, source: source.value, display: display.checked, size: Number(size.value) });
      await afterEdit(r); refreshNotes(r); refreshUndo();
      toast(r.reason || 'Formula saved.', 'ok');
      return close();
    } catch (e) {
      d.busy = false;
      if (e?.refused) {
        // Refused: nothing changed, the source stays so it can be corrected and applied again.
        if (e.status === 409) { await staleGeometry(); d.base.doc = S.doc.doc; d.base.expected_revision = S.revision; }
        say(refusalText(e), true);
      } else {
        // No answer: the edit may have landed. It is not sent again; the page is re-read instead.
        d.attempted = true; try { await resync(); } catch { /* the next read reports it */ }
        say('The result could not be confirmed. Check the page and Undo before trying again; this is not sent again.', true);
      }
      sync();
    }
  }

  buttons.insert.addEventListener('click', () => setMode('insert'));
  buttons.edit.addEventListener('click', () => setMode('edit'));
  source.addEventListener('input', () => { source.removeAttribute('aria-invalid'); sync(); });
  for (const el of [display, size]) el.addEventListener('input', sync);
  apply.addEventListener('click', () => void send());
  $f('cancel').addEventListener('click', () => { if (!draft?.busy) close(); });
  dialog.addEventListener('cancel', (ev) => { ev.preventDefault(); if (!draft?.busy) close(); });
  dialog.addEventListener('keydown', (ev) => ev.stopPropagation());
  // This event comes late: the box may already be open again with a new draft.
  dialog.addEventListener('close', () => { if (!dialog.open) draft = null; });

  // Capture phase, like the viewer's own formula boxing: a press on a page while a tool is armed is the tool's, not a text edit's.
  document.addEventListener('pointerdown', (ev) => {
    if (!mode || !S.doc || ev.button !== 0 || !ev.target.closest?.('#stage') || ev.target.closest('#editor')) return;
    const pt = pagePoint(ev);
    if (!pt) return;
    ev.stopPropagation(); ev.preventDefault(); swallow = true;
    void onPoint(pt);
  }, true);
  document.addEventListener('click', (ev) => { if (swallow) { swallow = false; ev.stopPropagation(); ev.preventDefault(); } }, true);
  document.addEventListener('keydown', (ev) => { if (mode && ev.key === 'Escape' && !dialog.open) setMode(mode); }, true);
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function (next, ...rest) { leaving?.call(this, next, ...rest); if (next !== 'edit' && mode) setMode(mode); };

  // Controls the engine cannot honour say why, the way the host layer blocks the other tools (data-unsupported).
  request('get_capabilities', {}).then((c) => {
    kinds = c.edit_kinds || [];
    if ((c.edit_kinds || []).includes('formula.insert') && (c.operations ?? c.methods ?? []).includes('list_formulas')) return;
    for (const b of Object.values(buttons)) { b.dataset.unsupported = 'Not supported by this PDF engine: formula editing.'; b.title = b.dataset.unsupported; }
  }, () => {});
})();

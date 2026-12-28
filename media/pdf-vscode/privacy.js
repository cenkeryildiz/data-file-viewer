/* Redact the selected text, or whatever lies in a box dragged on the page; clear the details stored in the document. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  Object.assign(CHANGE_LABEL, { 'privacy.metadata': 'Clear document details', 'privacy.remove_hidden': 'Remove hidden information', 'privacy.redact': 'Redact' });
  let kinds = new Set(), busy = false, armed = false, box = null, swallow = false;
  const tool = (id, text, title, workspace) => {
    const b = document.createElement('button'); b.id = id; b.type = 'button'; b.className = 'tbtn wide'; b.textContent = text; b.title = title; b.disabled = true;
    document.getElementById('workspace-parking').append(b); PDFUI.addTool(id, workspace); return b;
  };
  const redact = tool('redact-tool', 'Redact', 'Remove the selected text for good and cover it in black. With nothing selected, drag a box over what should go.', 'edit');
  const details = tool('clear-details', 'Clear document details', 'Remove the title, author, keywords and other details stored in the file', 'organize');
  function sync() {
    redact.disabled = busy || !kinds.has('privacy.redact'); details.disabled = busy || !kinds.has('privacy.metadata');
    redact.classList.toggle('on', armed); redact.setAttribute('aria-pressed', String(armed));
  }
  function arm(on) {
    if (armed === on) return;
    armed = on; box?.mark.remove(); box = null; document.getElementById('pages')?.classList.toggle('boxing', on); sync();
  }
  async function send(op, body, done) {
    // Double-clicking a word in Edit opens its text editor; an untouched one closes here, a changed one asks first.
    if (S.doc && !busy && editorOpen() && !(await requestEditorTransition('redact'))) return;
    const why = !S.doc || busy ? 'another change is being made' : undoBlocked();
    if (why) return toast(`Not now: ${why}.`, 'warn');
    busy = true; sync();
    try {
      const result = await request(op, { doc: S.doc.doc, layout: S.doc.layout, expected_revision: S.revision, ...body });
      await afterEdit(result); refreshUndo(); toast(typeof done === 'function' ? done(result) : done, 'ok');
    } catch (error) {
      // Refused means nothing was changed; without an answer the page is read again and nothing is sent twice.
      if (!error?.refused || error.status === 409) { try { await resync(); } catch { /* the next read reports it */ } }
      toast(error?.refused ? error.body?.detail ?? error.message : 'The result could not be confirmed. Check the page and Undo before trying again.', 'err');
    } finally { busy = false; sync(); }
  }
  const cover = regions => send('privacy.redact', { regions }, result => (result.privacy_report?.images_cleared ? 'Redacted. Part of a picture was blacked out: check that everything private is covered. ' : 'Redacted. ') + 'Export to save it; Undo brings it back.');

  // Line boxes overlap the lines above and below; their middle is enough to take every selected letter, and only those.
  // The engine takes a letter once a point of it is covered, so tight lines are trimmed further, to a third at most.
  function middle([x0, y0, x1, y1], chars, [a, b]) {
    const h = y1 - y0, mid = (y0 + y1) / 2; let top = y0 + h * 0.15, bottom = y1 - h * 0.15;
    chars.forEach((c, i) => {
      if ((i >= a && i <= b) || c.x1 <= x0 || c.x0 >= x1 || (c.y0 < mid && c.y1 > mid)) return;
      if (c.y1 <= mid) top = Math.max(top, Math.min(c.y1 - 0.5, y0 + h / 3)); else bottom = Math.min(bottom, Math.max(c.y0 + 0.5, y1 - h / 3));
    });
    return [x0, top, x1, bottom];
  }

  redact.onclick = () => {
    if (armed) return arm(false);
    if (SEL.page === null || !SEL.range) { formulaMode(false); setActiveMarkup(null); arm(true); toast('Drag a box over what should go.', 'ok'); return; }
    const page = SEL.page, lines = selectionRects(SEL.chars, SEL.range), chars = SEL.chars, range = SEL.range;
    clearSelection(); void cover(lines.map(line => ({ page, rect: middle(line, chars, range), line })));
  };
  details.onclick = () => void send('privacy.metadata', { fields: Object.fromEntries(['Title', 'Author', 'Subject', 'Keywords', 'Creator', 'Producer'].map(key => [key, ''])) }, 'Document details cleared. Export to save it.');

  // Capture phase, like the formula tools: while the tool is armed a drag on a page is its own.
  document.addEventListener('pointerdown', ev => {
    if (!armed || ev.button !== 0 || !S.doc || !ev.target.closest?.('#stage') || ev.target.closest('#editor')) return;
    const from = pagePoint(ev); if (!from) return;
    ev.stopImmediatePropagation(); ev.preventDefault(); swallow = true;
    const mark = document.createElement('div'); mark.id = 'redact-box'; document.body.append(mark);
    box = { id: ev.pointerId, from, x: ev.clientX, y: ev.clientY, mark };
  }, true);
  document.addEventListener('pointermove', ev => {
    if (box?.id !== ev.pointerId) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    Object.assign(box.mark.style, { left: `${Math.min(box.x, ev.clientX)}px`, top: `${Math.min(box.y, ev.clientY)}px`, width: `${Math.abs(ev.clientX - box.x)}px`, height: `${Math.abs(ev.clientY - box.y)}px` });
  }, true);
  document.addEventListener('pointerup', ev => {
    if (swallow) setTimeout(() => { swallow = false; }, 0);
    if (box?.id !== ev.pointerId) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    const { from } = box, to = pagePoint(ev, from.index); arm(false);
    const rect = to && [Math.min(from.x, to.x), Math.min(from.y, to.y), Math.max(from.x, to.x), Math.max(from.y, to.y)];
    if (rect && rect[2] - rect[0] > 2 && rect[3] - rect[1] > 2) void cover([{ page: from.index, rect }]);
  }, true);
  document.addEventListener('pointercancel', ev => { if (box?.id === ev.pointerId) { swallow = false; arm(false); } }, true);
  document.addEventListener('click', ev => { if (swallow) { swallow = false; ev.stopImmediatePropagation(); ev.preventDefault(); } }, true);
  document.addEventListener('keydown', ev => { if (armed && ev.key === 'Escape') arm(false); }, true);
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function (next, ...rest) { leaving?.call(this, next, ...rest); if (next !== 'edit') arm(false); };
  request('get_capabilities', {}).then(c => { kinds = new Set(c.edit_kinds ?? []); sync(); }, () => {});
})();

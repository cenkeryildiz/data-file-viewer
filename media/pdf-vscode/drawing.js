/* Annotate tools over the native annotation/history boundary. The page is never edited in the DOM. */
(() => {
  const round = n => Math.round(n * 100) / 100;
  function geometry(shape, points, page) {
    if (!points.length) throw Error('Choose a location on the page.');
    const first = points[0], last = points.at(-1);
    const a = [round(first.x), round(first.y)], b = [round(last.x), round(last.y)];
    if (shape === 'ink') {
      if (points.length < 2 || !points.some(p => Math.hypot(p.x - first.x, p.y - first.y) >= .25)) throw Error('Drag on the page to draw a stroke.');
      return { strokes: [points.map(p => [round(p.x), round(p.y)])] };
    }
    if (Math.hypot(a[0] - b[0], a[1] - b[1]) < 2) {
      b[0] = Math.min(page.width, a[0] + 100); b[1] = Math.min(page.height, a[1] + 45);
    }
    if (shape === 'line' || shape === 'arrow') return { from: a, to: b };
    return { rect: [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[0], b[0]), Math.max(a[1], b[1])] };
  }
  function hit(annots, page, point) {
    return annots.filter(a => a.page === page && a.xref > 0 && a.rect?.length === 4
      && point.x >= a.rect[0] - 3 && point.x <= a.rect[2] + 3 && point.y >= a.rect[1] - 3 && point.y <= a.rect[3] + 3)
      .sort((a, b) => (a.rect[2] - a.rect[0]) * (a.rect[3] - a.rect[1]) - (b.rect[2] - b.rect[0]) * (b.rect[3] - b.rect[1]))[0] ?? null;
  }
  globalThis.DfvDrawing = { geometry, hit };
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool || typeof document === 'undefined') return;
  if (typeof CHANGE_LABEL !== 'undefined') Object.assign(CHANGE_LABEL, { 'annot.draw': 'Draw comment', 'annot.move': 'Move comment', 'annot.resize': 'Resize comment',
    'annot.style': 'Restyle comment', 'annot.reply': 'Reply to comment', 'annot.review': 'Review comment' });
  const group = document.createElement('div'); group.id = 'drawing-tools'; group.className = 'tgroup';
  group.innerHTML = `<label class="drawing-shape-label">Drawing <select id="drawing-shape" aria-label="Drawing type">
    <option value="box">Box</option><option value="ellipse">Ellipse</option><option value="line">Line</option><option value="arrow">Arrow</option>
    <option value="ink">Ink</option><option value="text">Text box</option><option value="callout">Callout</option><option value="stamp">Stamp</option></select></label>
    <button id="drawing-create" type="button" class="tbtn wide" aria-pressed="false">Draw comment</button>
    <button id="drawing-edit" type="button" class="tbtn wide" aria-pressed="false">Comment tools</button>`;
  document.getElementById('workspace-parking').append(group); PDFUI.addTool(group.id, 'annotate');
  const shape = group.querySelector('#drawing-shape'), create = group.querySelector('#drawing-create'), edit = group.querySelector('#drawing-edit');
  const dialog = document.createElement('dialog'); dialog.id = 'drawing-dialog'; dialog.setAttribute('aria-labelledby', 'drawing-title');
  dialog.innerHTML = `<h2 id="drawing-title">Drawing comment</h2>
    <label id="drawing-action-label">Action <select id="drawing-action"><option value="move">Move</option><option value="resize">Resize</option>
      <option value="style">Restyle</option><option value="reply">Reply</option><option value="review">Review state</option></select></label>
    <div id="drawing-coordinates" class="dfv-tool-fields"><label>Start / left X <input id="drawing-x0" type="number" step="any"></label>
      <label>Start / top Y <input id="drawing-y0" type="number" step="any"></label><label>End / right X <input id="drawing-x1" type="number" step="any"></label>
      <label>End / bottom Y <input id="drawing-y1" type="number" step="any"></label></div>
    <div id="drawing-delta" class="dfv-tool-fields"><label>Move right (pt) <input id="drawing-dx" type="number" step="any" value="0"></label>
      <label>Move down (pt) <input id="drawing-dy" type="number" step="any" value="0"></label></div>
    <div id="drawing-style" class="dfv-tool-fields"><label>Colour <input id="drawing-color" type="color" value="#2670c9"></label>
      <label>Opacity <input id="drawing-opacity" type="number" min="0" max="1" step="0.05" value="1"></label>
      <label>Line width (pt) <input id="drawing-width" type="number" min="0" max="100" step="0.5" value="1"></label>
      <label id="drawing-font-label">Text size (pt) <input id="drawing-font" type="number" min="1" max="400" value="12"></label></div>
    <label id="drawing-fill-label"><input id="drawing-fill" type="checkbox"> Fill with the chosen colour</label>
    <label id="drawing-stamp-label">Stamp <select id="drawing-stamp"><option>Draft</option><option>Approved</option><option>Confidential</option><option>Final</option></select></label>
    <label id="drawing-text-label">Comment text <textarea id="drawing-text" rows="4" maxlength="65536" spellcheck="true"></textarea></label>
    <label id="drawing-state-label">Review state <select id="drawing-state"><option>None</option><option>Accepted</option><option>Rejected</option><option>Cancelled</option><option>Completed</option></select></label>
    <p id="drawing-help">Coordinates use displayed PDF points. Text boxes and callouts support ASCII text and ordinary PDF units. Callouts require an unrotated page.</p>
    <p id="drawing-status" role="status"></p><div class="drawing-actions"><button id="drawing-apply" type="button">Apply</button><button id="drawing-cancel" type="button">Cancel</button></div>`;
  document.body.append(dialog);
  const field = id => dialog.querySelector('#drawing-' + id), action = field('action'), status = field('status'), apply = field('apply');
  let mode = null, draft = null, gesture = null, swallow = false, selecting = false, kinds = new Set();
  function setMode(next) {
    mode = next;
    create.setAttribute('aria-pressed', String(mode === 'create')); edit.setAttribute('aria-pressed', String(mode === 'edit'));
    create.classList.toggle('on', mode === 'create'); edit.classList.toggle('on', mode === 'edit');
    document.getElementById('pages')?.classList.toggle('boxing', !!mode);
    if (mode) { formulaMode(false); setActiveMarkup(null); toast(mode === 'create' ? 'Drag on a page to draw, or click to place a box.' : 'Click a comment, or use Tools in the comment list.', 'ok'); }
  }
  function sync() {
    if (!draft) return;
    const a = draft.create ? 'create' : action.value, drawing = draft.shape;
    for (const [id, show] of Object.entries({ 'action-label': !draft.create, coordinates: (a === 'create' && drawing !== 'ink') || a === 'resize',
      delta: a === 'move', style: a === 'create' || a === 'style', 'font-label': draft.create && ['text', 'callout'].includes(drawing),
      'fill-label': draft.create && ['box', 'ellipse', 'text', 'callout'].includes(drawing), 'stamp-label': draft.create && drawing === 'stamp',
      'text-label': a === 'create' || a === 'reply', 'state-label': a === 'review' })) field(id).hidden = !show;
    const kind = draft.create ? 'annot.draw' : 'annot.' + a;
    const textRequired = a === 'reply' || (draft.create && ['text', 'callout'].includes(drawing));
    const invalid = [...dialog.querySelectorAll('input[type=number]')].some(el => !el.closest('[hidden]') && (el.value === '' || !el.checkValidity()));
    apply.disabled = draft.busy || draft.attempted || !kinds.has(kind) || invalid || (textRequired && !field('text').value.trim())
      || new TextEncoder().encode(field('text').value).length > 65536;
    for (const el of dialog.querySelectorAll('input,select,textarea')) el.disabled = draft.busy;
    field('cancel').disabled = draft.busy;
  }
  function open(data) {
    if (draft) return toast('Apply or cancel the current drawing draft first.', 'warn');
    if (undoBlocked() || !S.doc || data.base.doc !== S.doc.doc) return toast('The document changed. Select the comment again.', 'warn');
    draft = { ...data, busy: false, attempted: false }; setMode(null);
    field('title').textContent = data.create ? 'Draw ' + data.shape : 'Comment tools'; action.value = 'move';
    field('text').value = ''; field('dx').value = field('dy').value = '0';
    const rect = data.geometry?.rect ?? (data.geometry?.from ? [...data.geometry.from, ...data.geometry.to] : data.annotation?.edit_rect ?? data.annotation?.rect ?? [0, 0, 0, 0]);
    ['x0', 'y0', 'x1', 'y1'].forEach((id, i) => { field(id).value = String(round(rect[i])); });
    const color = data.annotation?.color;
    field('color').value = color?.length === 3 ? '#' + color.map(v => Math.round(Math.min(1, Math.max(0, v)) * 255).toString(16).padStart(2, '0')).join('') : '#2670c9';
    field('opacity').value = '1'; field('width').value = '1'; field('font').value = '12'; field('fill').checked = false;
    status.textContent = ''; sync(); dialog.showModal(); (data.create && ['text', 'callout'].includes(data.shape) ? field('text') : apply).focus();
  }
  function close() {
    if (draft?.busy) return;
    if (field('text').value && !confirm('Discard the unapplied comment text?')) return;
    draft = null; dialog.close(); document.getElementById('stage')?.focus({ preventScroll: true });
  }
  async function send() {
    if (apply.disabled || !draft) return;
    const why = undoBlocked(); if (why) { status.textContent = 'Not now: ' + why; return; }
    const d = draft, a = d.create ? 'draw' : action.value, value = id => Number(field(id).value);
    const body = { ...d.base }, rect = ['x0', 'y0', 'x1', 'y1'].map(value);
    if (d.create) {
      body.shape = d.shape; body.contents = field('text').value;
      if (d.shape === 'ink') body.strokes = d.geometry.strokes;
      else if (['line', 'arrow'].includes(d.shape)) { body.from = rect.slice(0, 2); body.to = rect.slice(2); }
      else body.rect = rect;
      if (d.shape === 'callout') { body.knee = [Math.max(0, rect[0] - 10), (rect[1] + rect[3]) / 2]; body.point = [Math.max(0, rect[0] - 30), Math.min(d.page.height, (rect[1] + rect[3]) / 2 + 30)]; }
      if (d.shape === 'stamp') body.stamp = field('stamp').value;
      body.font_size = value('font');
    } else if (a === 'move') body.delta = [value('dx'), value('dy')];
    else if (a === 'resize') body.rect = rect;
    else if (a === 'reply') body.contents = field('text').value;
    else if (a === 'review') body.state = field('state').value;
    if (d.create || a === 'style') {
      body.color = field('color').value.slice(1).match(/../g).map(v => parseInt(v, 16) / 255);
      body.opacity = value('opacity'); body.width = value('width');
      if (d.create && field('fill').checked) body.fill = body.color;
    }
    d.busy = true; sync(); status.textContent = 'Applying and verifying…';
    try {
      const result = await request('annot.' + a, body);
      await afterEdit(result); await refreshNotes(result); refreshUndo(); toast(result.reason || 'Comment saved.', 'ok');
      field('text').value = ''; d.busy = false; close();
    } catch (error) {
      d.busy = false;
      if (error?.refused) {
        status.textContent = error.body?.detail ?? error.message ?? 'The comment was refused; the draft is retained.';
        if (error.status === 409) { d.attempted = true; status.textContent += ' Select the comment again after checking the current page.'; await staleGeometry(); }
      } else {
        d.attempted = true; try { await resync(); } catch { /* retain the draft and the unknown outcome */ }
        status.textContent = 'The result could not be confirmed. Check the page and Undo; this edit will not be sent again.';
      }
      sync();
    }
  }
  async function select(point, xref) {
    if (selecting || draft) return;
    selecting = true;
    const doc = S.doc?.doc, revision = S.revision;
    try {
      const data = await request('list_annotations', { pages: [point.index] });
      if (S.doc?.doc !== doc || S.revision !== revision || data.doc !== doc) throw Error('The document changed. Select again.');
      if (data.truncated) throw Error('This page has too many comments for a complete selection.');
      const annotation = xref ? data.annots?.find(a => a.xref === xref) : hit(data.annots ?? [], point.index, point);
      if (!annotation) throw Error('No comment at that point.');
      open({ create: false, annotation, base: { doc, expected_revision: revision, xref: annotation.xref } });
    } catch (error) { toast(error.message, 'warn'); }
    finally { selecting = false; }
  }
  function clearGesture() { gesture?.preview.remove(); gesture = null; }
  create.onclick = ev => {
    if (!kinds.has('annot.draw')) return;
    if (ev.detail === 0 && S.doc) {
      const page = S.doc.pages.find(p => p.index === S.currentPage) ?? S.doc.pages[0];
      if (!page) return;
      const points = [{ x: page.width / 3, y: page.height / 3 }, { x: page.width * 2 / 3, y: page.height / 2 }];
      open({ create: true, shape: shape.value, geometry: geometry(shape.value, points, page), page,
        base: { doc: S.doc.doc, expected_revision: S.revision, page: page.index, geo: page.geo } });
    } else setMode(mode === 'create' ? null : 'create');
  };
  edit.onclick = () => { if (kinds.has('annot.move')) setMode(mode === 'edit' ? null : 'edit'); };
  document.addEventListener('pointerdown', ev => {
    if (!mode || dialog.open || !S.doc || ev.button !== 0 || !ev.target.closest?.('#stage') || ev.target.closest('#editor')) return;
    const point = pagePoint(ev); if (!point || undoBlocked()) return;
    ev.stopImmediatePropagation(); ev.preventDefault(); swallow = true;
    if (mode === 'edit') { void select(point); return; }
    const preview = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); preview.id = 'drawing-preview';
    const stroke = document.createElementNS(preview.namespaceURI, 'polyline'); preview.append(stroke); document.body.append(preview);
    const page = S.doc.pages.find(p => p.index === point.index);
    gesture = { id: ev.pointerId, points: [point], screen: [[ev.clientX, ev.clientY]], page, preview, stroke, shape: shape.value,
      base: { doc: S.doc.doc, expected_revision: S.revision, page: point.index, geo: page.geo } };
  }, true);
  document.addEventListener('pointermove', ev => {
    if (!gesture || ev.pointerId !== gesture.id) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    if (gesture.points.length >= 10000) { clearGesture(); setMode(null); toast('The drawing has too many points.', 'warn'); return; }
    const point = pagePoint(ev, gesture.page.index); if (!point) { clearGesture(); return; }
    if (gesture.shape === 'ink') { gesture.points.push(point); gesture.screen.push([ev.clientX, ev.clientY]); }
    else { gesture.points[1] = point; gesture.screen[1] = [ev.clientX, ev.clientY]; }
    let screen = gesture.screen;
    if (!['ink', 'line', 'arrow'].includes(gesture.shape)) {
      const [a, b] = screen; screen = [a, [b[0], a[1]], b, [a[0], b[1]], a];
    }
    gesture.stroke.setAttribute('points', screen.map(p => p.join(',')).join(' '));
  }, true);
  document.addEventListener('pointerup', ev => {
    if (swallow) setTimeout(() => { swallow = false; }, 0);
    if (!gesture || ev.pointerId !== gesture.id) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    const g = gesture, point = pagePoint(ev, g.page.index); clearGesture();
    if (!point) return;
    if (g.shape === 'ink' && g.points.length < 10000) g.points.push(point); else g.points[g.shape === 'ink' ? g.points.length - 1 : 1] = point;
    try { open({ create: true, shape: g.shape, geometry: geometry(g.shape, g.points, g.page), page: g.page, base: g.base }); }
    catch (error) { toast(error.message, 'warn'); }
  }, true);
  document.addEventListener('pointercancel', ev => { if (gesture?.id === ev.pointerId) { clearGesture(); swallow = false; } }, true);
  document.addEventListener('click', ev => { if (swallow) { swallow = false; ev.stopImmediatePropagation(); ev.preventDefault(); } }, true);
  document.addEventListener('keydown', ev => { if (mode && ev.key === 'Escape' && !dialog.open) { clearGesture(); setMode(null); } }, true);
  dialog.addEventListener('input', sync); dialog.addEventListener('change', sync); dialog.addEventListener('keydown', ev => ev.stopPropagation());
  dialog.addEventListener('cancel', ev => { ev.preventDefault(); close(); }); field('cancel').onclick = close; apply.onclick = () => void send();
  window.addEventListener('beforeunload', ev => { if (draft && (draft.busy || draft.attempted || field('text').value)) { ev.preventDefault(); ev.returnValue = ''; } });
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function(next, ...rest) { leaving?.call(this, next, ...rest); if (next !== 'annotate') { clearGesture(); setMode(null); } };
  const rendered = PDFUI.notesRendered;
  PDFUI.notesRendered = function(panel, ...rest) {
    rendered?.call(this, panel, ...rest);
    for (const row of panel.querySelectorAll('.note[data-xref]')) {
      if (row.querySelector('[data-drawing-tools]')) continue;
      const button = document.createElement('button'); button.type = 'button'; button.className = 'nact'; button.dataset.drawingTools = 'true'; button.textContent = 'Tools';
      button.disabled = !kinds.has('annot.move');
      button.onclick = ev => { ev.stopPropagation(); const annotation = NOTES.byXref.get(Number(row.dataset.xref)); if (annotation && NOTES.doc === S.doc?.doc) void select({ index: annotation.page }, annotation.xref); };
      row.querySelector('.nacts')?.append(button);
    }
  };
  create.disabled = edit.disabled = true;
  request('get_capabilities', {}).then(c => {
    kinds = new Set(c.edit_kinds ?? []); create.disabled = !kinds.has('annot.draw'); edit.disabled = !kinds.has('annot.move');
    create.title = create.disabled ? 'This PDF engine does not support drawing comments.' : 'Drag on a page, or use the keyboard to place a drawing at the page centre.';
    edit.title = edit.disabled ? 'This PDF engine does not support comment tools.' : 'Select a comment to move, resize, restyle, reply or review.';
    for (const button of document.querySelectorAll('[data-drawing-tools]')) button.disabled = edit.disabled;
  }, () => {});
})();

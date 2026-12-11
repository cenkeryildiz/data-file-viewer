/* Link properties use native history/export. Destinations are displayed as data and never opened here. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  Object.assign(CHANGE_LABEL, { 'link.add': 'Add link', 'link.set': 'Edit link', 'link.delete': 'Delete link' });
  const button = document.createElement('button'); button.id = 'link-tools'; button.type = 'button'; button.className = 'tbtn wide'; button.textContent = 'Edit links'; button.disabled = true;
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'edit');
  const dialog = document.createElement('dialog'); dialog.id = 'link-dialog'; dialog.className = 'dfv-tool-dialog'; dialog.setAttribute('aria-labelledby', 'link-title');
  dialog.innerHTML = `<h2 id="link-title">PDF links</h2>
    <label>Page <input id="link-page" type="number" min="1" step="1"></label><button id="link-read" type="button">Read page links</button>
    <label>Action <select id="link-action"><option value="add">Add link</option><option value="set">Edit properties</option><option value="delete">Delete link</option></select></label>
    <label id="link-selected-label">Link <select id="link-selected"></select></label>
    <label id="link-area-choice"><input id="link-area" type="checkbox"> Change area</label>
    <div id="link-rect" class="dfv-tool-fields">${['Left X', 'Top Y', 'Right X', 'Bottom Y'].map((label, i) => `<label>${label} (pt) <input id="link-r${i}" type="number" min="0" step="0.1"></label>`).join('')}</div>
    <label id="link-destination-choice"><input id="link-destination" type="checkbox"> Change destination</label>
    <div id="link-target"><label>Destination <select id="link-target-kind"><option value="page">Page in this PDF</option><option value="uri">Web or email address</option></select></label>
      <label id="link-target-page-label">Destination page <input id="link-target-page" type="number" min="1" step="1"></label>
      <label id="link-uri-label">Address <input id="link-uri" type="text" maxlength="4096" placeholder="https://example.com"></label></div>
    <label id="link-style-choice"><input id="link-style" type="checkbox"> Change appearance</label>
    <div id="link-appearance"><label><input id="link-visible" type="checkbox"> Visible border</label>
      <div class="dfv-tool-fields"><label>Colour <input id="link-color" type="color" value="#0000ff"></label><label>Width (pt) <input id="link-width" type="number" min="0.1" max="100" step="0.1" value="1"></label></div>
      <label><input id="link-dashed" type="checkbox"> Dashed</label><label><input id="link-underline" type="checkbox"> Underline</label>
      <label>Click highlight <select id="link-highlight"><option value="invert">Invert</option><option value="none">None</option><option value="outline">Outline</option><option value="inset">Inset</option></select></label></div>
    <p>Coordinates use displayed PDF points. Existing actions and appearance stay unchanged unless selected above. Addresses are never opened here.</p>
    <p id="link-status" role="status"></p><div class="drawing-actions"><button id="link-apply" type="button">Apply</button><button id="link-close" type="button">Close</button></div>`;
  document.body.append(dialog);
  const field = id => dialog.querySelector('#link-' + id), action = field('action'), selected = field('selected'), status = field('status'), apply = field('apply');
  let state = null, kinds = new Set();
  const item = () => state?.links[Number(selected.value)];
  function sync() {
    if (!state) return;
    const add = action.value === 'add', remove = action.value === 'delete', blocked = state.busy || state.attempted;
    for (const [id, show] of Object.entries({ 'selected-label': !add, 'area-choice': !add && !remove, rect: !remove && (add || field('area').checked),
      'destination-choice': !add && !remove, target: !remove && (add || field('destination').checked), 'style-choice': !remove,
      appearance: !remove && field('style').checked, 'target-page-label': field('target-kind').value === 'page', 'uri-label': field('target-kind').value === 'uri' })) field(id).hidden = !show;
    for (const el of dialog.querySelectorAll('input,select,button')) el.disabled = blocked;
    field('close').disabled = state.busy;
    apply.disabled = blocked || !state.base || !kinds.has('link.' + action.value) || (!add && !item()?.xref)
      || (!add && !remove && !['area', 'destination', 'style'].some(id => field(id).checked))
      || Number(field('page').value) !== state.base.page + 1;
  }
  function choose() {
    const link = item(); if (!link) return;
    link.rect.forEach((v, i) => { field('r' + i).value = String(v); });
    if (link.dest?.kind === 'uri') { field('target-kind').value = 'uri'; field('uri').value = link.dest.uri ?? ''; }
    else { field('target-kind').value = 'page'; field('target-page').value = String((link.dest?.page ?? state.base.page) + 1); }
    for (const id of ['area', 'destination', 'style']) field(id).checked = false;
    state.dirty = false; sync();
  }
  async function read() {
    if (!state || state.busy || state.attempted) return;
    if (state.dirty && !confirm('Discard the unapplied link properties and read this page?')) return;
    const page = Number(field('page').value) - 1;
    if (!Number.isInteger(page) || page < 0 || page >= S.doc.pages.length) { status.textContent = 'Choose a page in this document.'; return; }
    const doc = S.doc.doc, revision = S.revision; state.busy = true; state.base = null; sync();
    try {
      const answer = await request('get_page_links', { page });
      if (S.doc?.doc !== doc || S.revision !== revision || answer.layout !== S.doc.layout) throw Error('The document changed. Close and reopen this dialog.');
      if (answer.truncated) throw Error('This page has too many links to edit completely.');
      state.links = answer.links; state.base = { doc, layout: answer.layout, page, expected_revision: revision };
      selected.replaceChildren();
      state.links.forEach((link, i) => selected.append(new Option(`${i + 1} · ${link.dest?.kind === 'uri' ? link.dest.uri : link.dest?.page != null ? 'Page ' + (link.dest.page + 1) : 'Other destination'}${link.xref ? '' : ' (read only)'}`, String(i))));
      const p = S.doc.pages[page]; [30, 30, Math.min(p.width - 1, 180), Math.min(p.height - 1, 60)].forEach((v, i) => { field('r' + i).value = String(v); });
      field('target-page').value = String(page + 1); state.dirty = false; if (action.value !== 'add') choose();
      status.textContent = `${state.links.length} links on page ${page + 1}.`;
    } catch (error) { status.textContent = error.message; }
    finally { state.busy = false; sync(); }
  }
  async function send() {
    if (apply.disabled || undoBlocked()) return;
    const a = action.value, body = { ...state.base };
    if (a !== 'add') body.xref = item().xref;
    if (a !== 'delete') {
      if (a === 'add' || field('area').checked) {
        body.rect = [0, 1, 2, 3].map(i => Number(field('r' + i).value));
        if ([0, 1, 2, 3].some(i => field('r' + i).value === '') || body.rect.some(v => !Number.isFinite(v)) || body.rect[2] <= body.rect[0] || body.rect[3] <= body.rect[1]) { status.textContent = 'Enter an area with positive width and height.'; return; }
      }
      if (a === 'add' || field('destination').checked) body.destination = field('target-kind').value === 'page'
        ? { kind: 'page', page: Number(field('target-page').value) - 1 } : { kind: 'uri', uri: field('uri').value };
      if (field('style').checked) { const color = field('color').value;
        body.style = { visible: field('visible').checked, color: [1, 3, 5].map(i => parseInt(color.slice(i, i + 2), 16) / 255), width: Number(field('width').value), dashed: field('dashed').checked, underline: field('underline').checked, highlight: field('highlight').value };
      }
    }
    if (a === 'delete' && !confirm('Delete this link? Undo remains available.')) return;
    state.busy = true; sync(); status.textContent = 'Saving link…'; let committed = false;
    try { const answer = await request('link.' + a, body); committed = true; await afterEdit(answer); refreshUndo(); state.dirty = false; dialog.close(); state = null; }
    catch (error) {
      if (committed || !error.refused || error.status === 409) { state.attempted = true; status.textContent = committed ? 'The link was saved. Close this dialog and check the document and Undo.' : 'The outcome may have changed the document. Close this dialog and check Undo before another edit.'; if (!committed) { try { await resync(); } catch {} } }
      else status.textContent = error.body?.detail ?? error.message ?? 'Link editing was refused; your properties are retained.';
    } finally { if (state) { state.busy = false; sync(); } }
  }
  function close() { if (state?.busy || state?.dirty && !confirm('Discard the unapplied link properties?')) return; dialog.close(); state = null; }
  button.onclick = async () => { if (state || !S.doc || undoBlocked()) return; state = { links: [], base: null, dirty: false, busy: false, attempted: false }; field('page').value = String((S.currentPage ?? 0) + 1); field('page').max = field('target-page').max = String(S.doc.pages.length); action.value = 'add'; for (const id of ['area', 'destination', 'style']) field(id).checked = false; dialog.showModal(); await read(); };
  field('read').onclick = () => void read(); apply.onclick = () => void send(); field('close').onclick = close;
  selected.onchange = () => { if (state?.dirty && !confirm('Discard the unapplied properties?')) { selected.value = state.selection; return; } choose(); state.selection = selected.value; };
  action.onchange = () => { if (state?.dirty && !confirm('Discard the unapplied properties?')) { action.value = state.action ?? 'add'; return; } state.action = action.value; state.dirty = false; if (action.value !== 'add') choose(); sync(); };
  dialog.addEventListener('input', ev => { if (state && ev.target.id !== 'link-page') state.dirty = true; sync(); });
  dialog.addEventListener('change', sync); dialog.addEventListener('keydown', ev => ev.stopPropagation()); dialog.addEventListener('cancel', ev => { ev.preventDefault(); close(); });
  window.addEventListener('beforeunload', ev => { if (state && (state.dirty || state.busy || state.attempted)) { ev.preventDefault(); ev.returnValue = ''; } });
  request('get_capabilities', {}).then(c => { kinds = new Set(c.edit_kinds ?? []); button.disabled = !kinds.has('link.add'); }, () => {});
})();

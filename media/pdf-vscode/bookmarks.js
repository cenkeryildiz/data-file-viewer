/* Bookmark management uses pinned native tree edits; inferred headings stay read-only until confirmed. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  if (typeof CHANGE_LABEL !== 'undefined') Object.assign(CHANGE_LABEL, { 'bookmark.add': 'Add bookmark', 'bookmark.rename': 'Rename bookmark', 'bookmark.target': 'Change bookmark destination',
    'bookmark.move': 'Move bookmark', 'bookmark.delete': 'Delete bookmark branch', 'bookmark.open': 'Change bookmark expansion', 'bookmark.promote': 'Add heading bookmarks' });
  const button = document.createElement('button'); button.id = 'bookmark-tools'; button.type = 'button'; button.className = 'tbtn wide'; button.textContent = 'Edit bookmarks'; button.disabled = true;
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'edit');
  const dialog = document.createElement('dialog'); dialog.id = 'bookmark-dialog'; dialog.className = 'dfv-tool-dialog'; dialog.setAttribute('aria-labelledby', 'bookmark-title');
  dialog.innerHTML = `<h2 id="bookmark-title">Edit PDF bookmarks</h2>
    <label>Action <select id="bookmark-action"><option value="add">Add</option><option value="rename">Rename</option><option value="target">Set destination page</option>
      <option value="move">Move</option><option value="delete">Delete branch</option><option value="open">Expand or collapse</option><option value="promote">Add detected headings</option></select></label>
    <label id="bookmark-selected-label">Bookmark <select id="bookmark-selected" aria-label="Bookmark to edit"></select></label>
    <label id="bookmark-name-label">Title <textarea id="bookmark-name" rows="2" maxlength="8192"></textarea></label>
    <label id="bookmark-parent-label">Parent <select id="bookmark-parent" aria-label="Parent bookmark"></select></label>
    <div class="dfv-tool-fields"><label id="bookmark-page-label">Destination page <input id="bookmark-page" type="number" min="1" step="1"></label>
      <label id="bookmark-position-label">Position in parent (1 = first) <input id="bookmark-position" type="number" min="1" max="10001" step="1" placeholder="Append"></label></div>
    <label id="bookmark-open-label"><input id="bookmark-expanded" type="checkbox"> Expanded</label>
    <div id="bookmark-headings"><p>Detection does not change the PDF. Select the headings to add as page bookmarks.</p>
      <button id="bookmark-detect" type="button">Detect headings</button><button id="bookmark-stop" type="button" disabled>Stop detection</button>
      <div id="bookmark-candidates" role="group" aria-label="Detected headings to promote"></div></div>
    <p id="bookmark-status" role="status"></p><div class="drawing-actions"><button id="bookmark-apply" type="button" data-primary>Apply</button><button id="bookmark-close" type="button">Close</button></div>`;
  document.body.append(dialog);
  const field = id => dialog.querySelector('#bookmark-' + id), action = field('action'), selected = field('selected'), status = field('status'), apply = field('apply');
  let state = null, kinds = new Set(), epoch = 0, timer = null;
  const pathOf = value => value ? value.split('.').map(Number) : [];
  const chosen = () => state?.items.find(item => item.path.join('.') === selected.value);
  function sync() {
    if (!state) return;
    const a = action.value, pending = state.busy || state.attempted;
    for (const [id, show] of Object.entries({ 'selected-label': !['add', 'promote'].includes(a), 'name-label': ['add', 'rename', 'promote'].includes(a),
      'parent-label': ['add', 'move'].includes(a), 'page-label': ['add', 'target'].includes(a), 'position-label': ['add', 'move'].includes(a),
      'open-label': a === 'open', headings: a === 'promote' })) field(id).hidden = !show;
    const titleBad = ['add', 'rename', 'promote'].includes(a) && (!field('name').value.trim() || new TextEncoder().encode(field('name').value).length > 8192);
    const invalid = [...dialog.querySelectorAll('input[type=number]')].some(el => !el.closest('[hidden]') && (el.id === 'bookmark-page' && el.value === '' || el.value !== '' && !el.checkValidity()));
    const missing = !['add', 'promote'].includes(a) && !chosen();
    apply.disabled = pending || state.detecting || !kinds.has('bookmark.' + a) || titleBad || invalid || missing
      || (a === 'promote' && !field('candidates').querySelector('input:checked'));
    for (const el of dialog.querySelectorAll('input,select,textarea')) el.disabled = pending;
    field('detect').disabled = pending || state.detecting;
    field('stop').disabled = pending || !state.detecting;
    field('close').disabled = state.busy;
  }
  function select() {
    const item = chosen();
    if (item) { field('name').value = item.title; field('page').value = String((item.dest?.page ?? S.currentPage ?? 0) + 1); field('expanded').checked = item.open; }
    if (state) state.selection = selected.value;
    sync();
  }
  async function refresh(preferred) {
    const doc = S.doc?.doc, revision = S.revision;
    const nav = await request('get_navigation', {});
    if (!state || S.doc?.doc !== doc || S.revision !== revision || nav.layout !== S.doc.layout) throw Error('The document changed. Close this manager and reopen it.');
    if (nav.truncated || !Array.isArray(nav.outline) || nav.outline.length > 10000 || nav.outline.some(i => !Array.isArray(i.path) || !i.path.length)) throw Error('The bookmark tree cannot be edited completely by this engine.');
    state.items = nav.outline; state.base = { doc, layout: nav.layout, expected_revision: revision };
    selected.replaceChildren(); field('parent').replaceChildren(new Option('Top level', ''));
    for (const item of state.items) {
      const key = item.path.join('.'), label = `${item.path.map(i => i + 1).join('.')} · ${String(item.title).slice(0, 160)}`;
      selected.append(new Option(label, key)); field('parent').append(new Option(label, key));
    }
    if (preferred && state.items.some(i => i.path.join('.') === preferred.join('.'))) selected.value = preferred.join('.');
    field('page').max = String(S.doc.pages.length);
    state.dirty = false; state.attempted = false;
    if (!['add', 'promote'].includes(action.value)) select(); else sync();
  }
  async function open() {
    if (state || !S.doc || undoBlocked()) return;
    state = { items: [], busy: true, attempted: false, dirty: false, detecting: false, job: null, base: null };
    action.value = 'add'; field('name').value = ''; field('page').value = String((S.currentPage ?? 0) + 1); field('position').value = ''; field('candidates').replaceChildren();
    dialog.showModal(); status.textContent = 'Reading bookmarks…'; sync();
    try { await refresh(); status.textContent = `${state.items.length} PDF bookmarks. Existing titles, actions and styles are preserved unless changed here.`; }
    catch (error) { status.textContent = error.message; state.attempted = true; }
    finally { if (state) { state.busy = false; sync(); } }
  }
  function close() {
    if (state?.busy) return;
    if (state?.dirty && !confirm('Discard the unapplied bookmark title?')) return;
    epoch++; clearTimeout(timer); timer = null; state = null; dialog.close(); button.focus();
  }
  function showCandidates(items) {
    const list = field('candidates'); list.replaceChildren();
    for (const item of items) {
      if (!Number.isInteger(item.dest?.page) || item.dest.page < 0 || item.dest.page >= S.doc.pages.length || !Number.isInteger(item.level) || item.level < 1 || item.level > 31) continue;
      const label = document.createElement('label'), check = document.createElement('input'); check.type = 'checkbox';
      check.dataset.heading = String(state.headings.length); state.headings.push(item); label.append(check, document.createTextNode(`${item.title} · page ${item.dest.page + 1}${item.confidence === 'uncertain' ? ' · uncertain' : ''}`)); list.append(label);
    }
    sync();
  }
  async function poll(token) {
    if (!state?.detecting || token !== epoch || !dialog.open) return;
    try {
      let cursor = 0, generation, items = [], answer;
      do {
        answer = await request('read_outline_analysis', { analysis_id: state.job, cursor, limit: 200, ...(generation === undefined ? {} : { generation }) });
        if (!state || token !== epoch) return;
        if (answer.revision !== state.base.expected_revision || answer.layout !== state.base.layout || S.revision !== state.base.expected_revision || S.doc?.doc !== state.base.doc) throw Error('The document changed during heading detection. Reopen the manager.');
        generation = answer.generation; items.push(...answer.items);
        if (items.length > 10000 || answer.next_cursor != null && answer.next_cursor <= cursor) throw Error('The heading result exceeds its bounds.');
        cursor = answer.next_cursor;
      } while (cursor != null);
      status.textContent = `Heading detection: ${answer.pages_scanned} / ${answer.pages_total} pages.`;
      if (answer.status === 'running') { timer = setTimeout(() => void poll(token), 250); return; }
      state.detecting = false;
      if (answer.status !== 'complete' || answer.truncated) throw Error('Heading detection did not finish completely. No bookmarks were added.');
      state.headings = []; showCandidates(items); status.textContent = `${state.headings.length} headings. Select the ones to add; nothing has been written.`;
    } catch (error) {
      if (!state || token !== epoch) return;
      if ([error.reason, error.body?.reason, error.details?.reason].includes('generation_changed')) { timer = setTimeout(() => void poll(token), 250); return; }
      state.detecting = false; status.textContent = error.message;
    } finally { sync(); }
  }
  async function detect() {
    if (!state || state.busy || state.detecting || !state.base) return;
    const token = ++epoch; state.detecting = true; field('candidates').replaceChildren(); status.textContent = 'Detecting headings; no bookmarks are being written.'; sync();
    try {
      const result = await request('start_outline_analysis', { expected_revision: state.base.expected_revision });
      if (!state || token !== epoch) return;
      state.job = result.analysis_id; await poll(token);
    } catch (error) { if (state && token === epoch) { state.detecting = false; status.textContent = error.message; sync(); } }
  }
  async function send() {
    if (apply.disabled || !state?.base || undoBlocked()) return;
    const a = action.value, item = chosen(), body = { ...state.base };
    if (['add', 'rename', 'promote'].includes(a)) body.title = a === 'rename' && !state.dirty ? item.title : field('name').value;
    if (['add', 'target'].includes(a)) body.page = Number(field('page').value) - 1;
    if (['add', 'move'].includes(a)) { body.parent = pathOf(field('parent').value); if (field('position').value) body.index = Number(field('position').value) - 1; }
    if (!['add', 'promote'].includes(a)) body.path = item.path;
    if (a === 'open') body.open = field('expanded').checked;
    if (a === 'delete' && !confirm('Delete this bookmark and all bookmarks under it? Undo remains available.')) return;
    if (a === 'promote') {
      body.entries = [...field('candidates').querySelectorAll('input:checked')].map(check => state.headings[Number(check.dataset.heading)])
        .map(item => ({ level: item.level, title: item.title, page: item.dest.page }));
      if (!body.entries.length || !confirm(`Add ${body.entries.length} selected headings as page bookmarks? Existing bookmarks will be kept.`)) return;
    }
    state.busy = true; sync(); status.textContent = 'Applying and verifying…';
    let committed = false;
    try {
      const result = await request('bookmark.' + a, body);
      committed = true;
      await afterEdit(result); refreshUndo();
      state.dirty = false; state.headings = []; field('candidates').replaceChildren();
      await refresh(result.bookmark_path); status.textContent = result.reason || 'Bookmarks updated.';
    } catch (error) {
      if (!state) return;
      if (committed) { state.attempted = true; status.textContent = 'The bookmark edit was saved, but the refreshed list is unavailable. Reopen the manager and check Undo.'; return; }
      status.textContent = error.body?.detail ?? error.message ?? 'The bookmark change failed; the title is retained.';
      if (!error.refused || error.status === 409) { state.attempted = true; if (!error.refused) { try { await resync(); } catch {} } status.textContent += ' Check the current document and Undo; reopen the manager before trying another edit.'; }
    } finally { if (state) { state.busy = false; sync(); } }
  }
  button.onclick = () => void open(); apply.onclick = () => void send(); field('close').onclick = close;
  action.onchange = () => {
    if (state?.dirty && !confirm('Discard the unapplied bookmark title?')) { action.value = state.action ?? 'add'; return; }
    if (state) { state.dirty = false; state.action = action.value; }
    if (action.value === 'promote') field('name').value = 'Detected headings'; else if (action.value !== 'add') select(); sync();
  };
  selected.onchange = () => {
    if (state?.dirty && !confirm('Discard the unapplied bookmark title?')) { selected.value = state.selection; return; }
    if (state) state.dirty = false; select();
  };
  field('detect').onclick = () => void detect();
  field('stop').onclick = async () => {
    if (!state?.job) return; epoch++; clearTimeout(timer);
    try { await request('cancel_outline_analysis', { analysis_id: state.job }); if (state) status.textContent = 'Detection stopped. No bookmarks were added.'; }
    catch (error) { if (state) status.textContent = 'Stopping detection could not be confirmed. No bookmarks were added.'; }
    finally { if (state) { state.detecting = false; sync(); } }
  };
  field('name').oninput = () => { if (state) state.dirty = true; sync(); };
  dialog.addEventListener('input', sync); dialog.addEventListener('change', sync); dialog.addEventListener('keydown', ev => ev.stopPropagation());
  dialog.addEventListener('cancel', ev => { ev.preventDefault(); close(); });
  window.addEventListener('beforeunload', ev => { if (state && (state.dirty || state.busy || state.attempted)) { ev.preventDefault(); ev.returnValue = ''; } });
  request('get_capabilities', {}).then(c => { kinds = new Set(c.edit_kinds ?? []); button.disabled = !kinds.has('bookmark.add'); button.title = button.disabled ? 'This PDF engine does not support bookmark editing.' : 'Add, edit and organize PDF bookmarks.'; }, () => {});
})();

/* Sidebar tabs "Layers" and "Reading order", each present only when the open file has layers or a tag tree.
 * Engine calls: list_layers, get_structure (reads); layer.set, tag.update, tag.move, tag.make, tag.artifact (changes, one
 * per control action).
 * The tabs join the viewer's own PANEL_TABS list, so selection, arrow-key tab movement and panel hiding are the viewer's. */
(() => {
  const request = globalThis.dfvRequest;
  const tabs = document.getElementById('sidebar-tabs'), sidebar = document.getElementById('sidebar');
  if (!request || !globalThis.PDFUI || !tabs || !sidebar || typeof PANEL_TABS === 'undefined' || typeof selectSidebarTab !== 'function') return;
  const ORDER = ['pages', 'outline', 'layers', 'reading'], PAGE = 100;
  const make = (tag, cls, attrs = {}) => Object.assign(document.createElement(tag), { className: cls }, attrs);
  const say = e => typeof explain === 'function' ? explain(e) : e.message;
  const caps = new Set();
  const drafts = new Map(); // unapplied tag-editor typing by element id, kept across rebuilds on new revisions
  let ready = false, busy = false, seq = 0, timer = 0, layers = null, tree = null, sel = null, more = null;

  function addTab(id, label) {
    const button = make('button', '', { type: 'button', id: `sidebar-tab-${id}`, textContent: label, hidden: true, tabIndex: -1 });
    button.setAttribute('role', 'tab'); button.setAttribute('aria-controls', `${id}-panel`); button.setAttribute('aria-selected', 'false');
    const panel = make('div', 'st-panel', { id: `${id}-panel`, hidden: true });
    panel.setAttribute('role', 'tabpanel'); panel.setAttribute('aria-labelledby', button.id);
    button.onclick = () => selectSidebarTab(id);
    tabs.append(button); sidebar.append(panel);
    return { id, button, panel, on: false };
  }
  const layersTab = addTab('layers', 'Layers'), readingTab = addTab('reading', 'Reading order');
  // The viewer reads its saved tab before these two exist, so it is read again when one appears.
  const savedTab = () => { try { return JSON.parse(localStorage.getItem(PANEL_PREFS_KEY))?.panels?.left?.tab; } catch { return null; } };
  function show(t, on) {
    if (t.on === on) return;
    t.on = on; t.button.hidden = !on;
    const i = PANEL_TABS.indexOf(t.id);
    if (on && i < 0) { PANEL_TABS.push(t.id); PANEL_TABS.sort((a, b) => ORDER.indexOf(a) - ORDER.indexOf(b)); }
    if (on && PANELS.left.tab === 'pages' && savedTab() === t.id) { PANELS.left.tab = t.id; applyPanels(); }
    if (!on && i >= 0) {
      PANEL_TABS.splice(i, 1); t.panel.hidden = true;
      // Not saved: a tab that leaves with its document stays the reader's choice.
      if (PANELS.left.tab === t.id) { PANELS.left.tab = 'pages'; applyPanels(); }
    }
  }

  // One change at a time, sent like the other extension-layer edits: raw request, then the viewer's own redraw and undo bookkeeping.
  async function change(op, params, done) {
    const why = undoBlocked();
    if (why) { toast(`Not now: ${why}.`, 'warn'); return null; }
    if (busy) return null;
    busy = true;
    try {
      const r = await request(op, params);
      await afterEdit(r); refreshNotes(r); refreshUndo();
      toast(done, 'ok'); return r;
    } catch (e) {
      if (e.status === 409 || (!e.refused && !e.body)) await resync().catch(() => {});
      refreshUndo(); toast(say(e), 'err'); return null;
    } finally { busy = false; }
  }
  const frame = d => ({ doc: d.doc, layout: d.layout, expected_revision: d.revision });
  // Keep the keyboard where it was across a redraw.
  const focusKey = p => p.contains(document.activeElement) ? document.activeElement.dataset?.key : null;
  const refocus = (p, key) => { if (key) p.querySelector(`[data-key="${CSS.escape(key)}"]`)?.focus({ preventScroll: false }); };

  // ---- Layers ----
  function drawLayers() {
    const p = layersTab.panel, key = focusKey(p);
    if (!layers) return p.replaceChildren();
    const list = make('ul', 'st-list'); list.setAttribute('aria-label', 'Layers');
    const items = [...layers.layers].sort((a, b) => (a.order ?? 1e9) - (b.order ?? 1e9));
    for (const L of items) {
      const li = make('li', 'st-row'), name = make('span', 'st-name', { textContent: L.name || '(unnamed layer)', title: L.locked ? 'Locked layer' : 'Double-click to rename' });
      if (L.locked) {
        li.append(make('span', 'st-lock', { textContent: '🔒', title: 'Locked' }), name, make('span', 'st-dim', { textContent: L.visible ? 'Shown · locked' : 'Hidden · locked' }));
      } else {
        const box = make('input', '', { type: 'checkbox', checked: L.visible, title: 'Shown when the file opens' });
        box.dataset.key = `v${L.id}`; box.setAttribute('aria-label', `Shown when the file opens: ${L.name}`);
        box.onchange = async () => { if (!await change('layer.set', { id: L.id, visible: box.checked, ...frame(layers) }, 'Layer visibility saved.')) drawLayers(); };
        const rename = make('button', '', { type: 'button', textContent: 'Rename', title: `Rename layer ${L.name}` });
        rename.dataset.key = `r${L.id}`; rename.setAttribute('aria-label', `Rename layer ${L.name}`);
        const start = () => renameLayer(L, name);
        rename.onclick = start; name.ondblclick = start;
        li.append(box, name, rename);
      }
      list.append(li);
    }
    const kids = [make('p', 'st-note', { textContent: 'Checked layers are shown when the file opens.' }), list];
    if (layers.truncated) kids.push(make('p', 'st-note', { textContent: 'Only the first layers are listed.' }));
    p.replaceChildren(...kids); refocus(p, key);
  }
  function renameLayer(L, name) {
    const input = make('input', 'st-input', { type: 'text', value: L.name });
    input.setAttribute('aria-label', `New name for layer ${L.name}. Enter applies, Escape cancels.`);
    name.replaceWith(input); input.focus(); input.select();
    let done = false;
    const finish = async ok => {
      if (done) return; done = true;
      const v = input.value.trim();
      if (ok && v && v !== L.name) await change('layer.set', { id: L.id, name: v, ...frame(layers) }, 'Layer renamed.');
      else if (ok && !v) toast('A layer needs a name.', 'warn');
      drawLayers(); refocus(layersTab.panel, `r${L.id}`);
    };
    input.onkeydown = e => {
      if (e.key === 'Enter') { e.preventDefault(); void finish(true); }
      else if (e.key === 'Escape') { e.preventDefault(); e.stopPropagation(); void finish(false); }
    };
    input.onblur = () => void finish(false);
  }

  // ---- Reading order ----
  const byId = id => tree?.nodes.find(n => n.id === id);
  const badge = n => n.level && n.role !== `H${n.level}` ? `${n.role} (H${n.level})` : n.role;
  const preview = n => { const t = (n.title || n.alt || n.actual_text || '').replace(/\s+/g, ' ').trim(); return t.length > 80 ? `${t.slice(0, 80)}…` : t; };
  function siblings(n) {
    const a = tree.nodes, i = a.indexOf(n);
    let prev = null, next = null;
    for (let j = i - 1; j >= 0 && a[j].depth >= n.depth; j--) if (a[j].parent === n.parent) { prev = a[j]; break; }
    for (let j = i + 1; j < a.length && a[j].depth >= n.depth; j++) if (a[j].parent === n.parent) { next = a[j]; break; }
    return { prev, next };
  }
  async function loadMore() {
    const t = tree;
    if (!t || t.next_cursor == null || more) return more;
    return more = request('get_structure', { cursor: t.next_cursor, limit: PAGE }).then(r => {
      if (tree !== t || r.revision !== t.revision || r.doc !== t.doc) return refresh();
      t.nodes.push(...r.nodes); t.next_cursor = r.next_cursor; drawTree();
    }).catch(e => toast(say(e), 'err')).finally(() => { more = null; });
  }
  async function move(n, dir) {
    let { prev, next } = siblings(n);
    while (dir > 0 && !next && tree.next_cursor != null) { await loadMore(); n = byId(n.id); if (!n) return; ({ next } = siblings(n)); }
    const anchor = dir < 0 ? prev : next;
    if (!anchor) return toast(dir < 0 ? 'This is already the first item at its level.' : 'This is already the last item at its level.', 'warn');
    await change('tag.move', { id: n.id, anchor: anchor.id, placement: dir < 0 ? 'before' : 'after', ...frame(tree) }, 'Reading order changed.');
  }
  // ---- tagging the selection, and the checks ----
  const KINDS = [['P', 'Paragraph'], ['H1', 'Heading 1'], ['H2', 'Heading 2'], ['H3', 'Heading 3'], ['H4', 'Heading 4'], ['H5', 'Heading 5'], ['H6', 'Heading 6'],
    ['Figure', 'Figure'], ['LI', 'List item'], ['TH', 'Table header cell'], ['TD', 'Table cell']];
  let role = 'P', description = '', picked = null, picking = false, asking = null, checks = null, checking = false;
  const button = (text, key, fn) => { const b = make('button', '', { type: 'button', textContent: text }); b.dataset.key = key; b.onclick = fn; return b; };
  // What the commands act on: a clicked picture, else the selected text.
  function chosen() {
    if (picked) return { page: picked.page, rects: [[picked.x - 1, picked.y - 1, picked.x + 1, picked.y + 1]] };
    if (SEL.page === null || !SEL.range) return null;
    const rects = selectionRects(SEL.chars, SEL.range);
    return rects.length ? { page: SEL.page, rects } : null;
  }
  async function tag(op, params, done) {
    const why = undoBlocked();
    if (why) return toast(`Not now: ${why}.`, 'warn');
    if (busy) return;
    busy = true; asking = null;
    try {
      const r = await request(op, params);
      picked = null; description = ''; clearSelection();
      await afterEdit(r); refreshNotes(r); refreshUndo(); toast(done, 'ok');
    } catch (e) {
      if (e.body?.reason === 'tag_confirm_needed') asking = { op, params: { ...params, confirm: true }, done, message: e.message };
      else {
        if (e.status === 409 || (!e.refused && !e.body)) await resync().catch(() => {});
        refreshUndo(); toast(say(e), 'err');
      }
    } finally { busy = false; drawTree(); }
  }
  function send(op) {
    const what = chosen(), figure = op === 'tag.make' && role === 'Figure';
    if (!what) return toast('Select text on the page first, or pick a picture.', 'warn');
    if (figure && !description.trim()) return toast('Describe the figure first.', 'warn');
    const extra = op === 'tag.make' ? { role, ...(figure ? { alt: description.trim() } : {}) } : {};
    void tag(op, { ...what, ...extra, ...frame(tree) }, op === 'tag.make' ? 'Tag added.' : 'Marked as decoration.');
  }
  function tools() {
    const box = make('div', 'st-editor'); box.setAttribute('role', 'group'); box.setAttribute('aria-label', 'Tag the selection');
    const select = make('select', 'st-input'); select.dataset.key = 'kind';
    for (const [value, text] of KINDS) select.add(new Option(text, value, false, value === role));
    select.onchange = () => { role = select.value; drawTree(); };
    const field = make('label', 'st-field'); field.append(make('span', '', { textContent: 'Tag selection as' }), select); box.append(field);
    if (role === 'Figure') {
      const input = make('input', 'st-input', { type: 'text', value: description });
      input.dataset.key = 'description'; input.oninput = () => { description = input.value; };
      const l = make('label', 'st-field'); l.append(make('span', '', { textContent: 'Description' }), input); box.append(l);
    }
    const bar = make('div', 'st-actions');
    const add = button('Tag selection', 'tag', () => send('tag.make')), deco = button('Mark as decoration', 'deco', () => send('tag.artifact'));
    add.disabled = !caps.has('tag.make'); deco.disabled = !caps.has('tag.artifact');
    // shortcut: a picture is chosen with the pointer only; add a keyboard list of pictures when asked for.
    const pick = button(picking ? 'Click a picture (Esc cancels)' : picked ? `Picture chosen on page ${picked.page + 1}` : 'Pick a picture', 'pick',
      () => { picking = !picking; picked = null; drawTree(); });
    pick.setAttribute('aria-pressed', String(picking || !!picked));
    bar.append(add, deco, pick); box.append(bar);
    if (asking) {
      const { op, params, done, message } = asking, ask = make('div', 'st-actions'); ask.setAttribute('role', 'alert');
      ask.append(make('span', 'st-note', { textContent: message }),
        button('Continue', 'yes', () => void tag(op, params, done)), button('Cancel', 'no', () => { asking = null; drawTree(); }));
      box.append(ask);
    }
    return box;
  }
  document.addEventListener('pointerdown', ev => {
    if (!picking || ev.button !== 0 || !ev.target.closest('#stage')) return;
    const pt = pagePoint(ev); if (!pt) return;
    ev.stopPropagation(); ev.preventDefault();
    picking = false; picked = { page: pt.index, x: pt.x, y: pt.y }; drawTree();
  }, true);
  document.addEventListener('keydown', ev => { if (picking && ev.key === 'Escape') { ev.stopPropagation(); picking = false; drawTree(); } }, true);

  function mark(page, box) {
    document.querySelectorAll('.st-mark').forEach(el => el.remove());
    const wrap = document.getElementById(`page-${page}`), size = S.doc?.pages[page];
    if (!wrap || !size || !box) return;
    const el = make('div', 'st-mark');
    Object.assign(el.style, { left: `${box[0] / size.width * 100}%`, top: `${box[1] / size.height * 100}%`,
      width: `${(box[2] - box[0]) / size.width * 100}%`, height: `${(box[3] - box[1]) / size.height * 100}%` });
    wrap.append(el); setTimeout(() => el.remove(), 4000);
  }
  async function reveal(f) {
    if (Number.isInteger(f.page)) {
      if (!panelNavigate(f.page, f.box ? { y: f.box[1] } : undefined)) return toast('That page is not available.', 'warn');
      mark(f.page, f.box);
    }
    // The element's own editor holds its description and language.
    if (f.element == null) return;
    const t = tree;
    while (tree === t && !byId(f.element) && t.next_cursor != null) {
      const had = t.nodes.length;
      await loadMore();
      if (t.nodes.length === had) break;
    }
    if (tree === t && byId(f.element)) select(f.element);
  }
  async function check() {
    if (checking) return;
    const t = tree; checking = true; drawTree();
    try {
      const r = await request('get_structure', { limit: 1, checks: true });
      if (tree === t && r.revision === t.revision) checks = { items: r.findings ?? [], more: r.findings_truncated };
    } catch (e) { toast(say(e), 'err'); } finally { checking = false; drawTree(); }
  }
  function report() {
    const box = make('div', 'st-editor'), run = button(checking ? 'Checking…' : 'Check accessibility', 'check', () => void check());
    run.disabled = checking; box.append(run);
    if (!checks) return box;
    const count = make('p', 'st-note', { textContent: `${checks.items.length ? `${checks.items.length} problems found` : 'No problem found'} by the automatic checks${checks.more ? ' (more not listed)' : ''}. They do not replace a reading check.` });
    count.setAttribute('role', 'status');
    const list = make('ul', 'st-list'); list.setAttribute('aria-label', 'Accessibility problems');
    checks.items.forEach((f, i) => {
      const text = `${f.severity === 'error' ? 'Error' : 'Warning'}: ${f.message}${Number.isInteger(f.page) ? ` (p. ${f.page + 1})` : ''}${f.at_open === false ? ', new since opening' : ''}`;
      const li = make('li', 'st-row'); li.append(button(text, `c${i}`, () => void reveal(f))); list.append(li);
    });
    box.append(count, list);
    return box;
  }

  function drawTree() {
    const p = readingTab.panel, key = focusKey(p);
    if (!tree) return p.replaceChildren();
    if (sel != null && !byId(sel)) sel = null;
    const base = tree.nodes.reduce((m, n) => Math.min(m, n.depth), Infinity), kids = [];
    kids.push(tools(), report());
    kids.push(make('p', 'st-note', { textContent: tree.marked ? 'Tagged elements in reading order.' : 'Tagged elements in reading order. The file is not marked as tagged.' }));
    const list = make('div', 'st-tree'); list.setAttribute('role', 'tree'); list.setAttribute('aria-label', 'Reading order');
    const focus = sel ?? tree.nodes[0]?.id;
    for (const n of tree.nodes) {
      const row = make('div', 'st-item' + (n.id === sel ? ' st-sel' : ''), { tabIndex: n.id === focus ? 0 : -1 });
      row.dataset.id = n.id; row.dataset.key = `n${n.id}`;
      row.setAttribute('role', 'treeitem'); row.setAttribute('aria-level', String(Math.max(1, n.depth - base + 1))); row.setAttribute('aria-selected', String(n.id === sel));
      row.style.paddingLeft = `${Math.min(10, Math.max(0, n.depth - base)) * 12 + 4}px`;
      row.append(make('span', 'st-badge', { textContent: badge(n) }), make('span', 'st-text', { textContent: preview(n) }));
      if (Number.isInteger(n.page)) row.append(make('span', 'st-dim', { textContent: ` p. ${n.page + 1}` }));
      row.onclick = () => select(n.id);
      list.append(row);
    }
    kids.push(list);
    if (!tree.nodes.length) kids.push(make('p', 'st-note', { textContent: 'No tagged elements.' }));
    if (tree.next_cursor != null) {
      const b = make('button', 'st-more', { type: 'button', textContent: 'Show more' });
      b.dataset.key = 'more'; b.onclick = () => void loadMore(); kids.push(b);
    }
    const n = sel != null ? byId(sel) : null;
    if (n) kids.push(editor(n));
    p.replaceChildren(...kids); refocus(p, key);
  }
  function select(id) { sel = id; drawTree(); refocus(readingTab.panel, `n${id}`); }
  function editor(n) {
    const f = make('form', 'st-editor'), { prev, next } = siblings(n), inputs = {};
    f.setAttribute('aria-label', `Edit ${n.role} element`);
    const row = (key, label, el) => {
      const l = make('label', 'st-field'); l.append(make('span', '', { textContent: label }), el); inputs[key] = el; el.dataset.key = `f-${key}`; f.append(l);
      const kept = drafts.get(n.id); if (kept && key in kept) el.value = kept[key];
      el.addEventListener(el.tagName === 'SELECT' ? 'change' : 'input', () => { const d = drafts.get(n.id) ?? {}; d[key] = el.value; drafts.set(n.id, d); });
    };
    row('alt', 'Alt text', make('textarea', 'st-input', { rows: 2, value: n.alt ?? '' }));
    row('actual_text', 'Actual text', make('textarea', 'st-input', { rows: 2, value: n.actual_text ?? '' }));
    row('title', 'Title', make('input', 'st-input', { type: 'text', value: n.title ?? '' }));
    row('lang', 'Language', make('input', 'st-input', { type: 'text', value: n.lang ?? '', placeholder: 'for example en-US' }));
    if (/^(H[1-6]|P)$/.test(n.role)) {
      const s = make('select', 'st-input'); for (const r of ['H1', 'H2', 'H3', 'H4', 'H5', 'H6', 'P']) s.add(new Option(r, r, false, r === n.role));
      row('role', 'Role', s);
    }
    const bar = make('div', 'st-actions'), btn = (text, tip, fn, data) => {
      const b = make('button', '', { type: 'button', textContent: text, title: tip }); b.dataset.key = data; b.onclick = fn; b.setAttribute('aria-label', tip); return b;
    };
    const apply = make('button', '', { type: 'submit', textContent: 'Apply', title: 'Apply the changed fields to this element' });
    apply.dataset.key = 'apply';
    const up = btn('Move up', 'Move this element before the previous one at its level (Alt+Up)', () => move(n, -1), 'up');
    const down = btn('Move down', 'Move this element after the next one at its level (Alt+Down)', () => move(n, 1), 'down');
    up.disabled = !caps.has('tag.move') || !prev; down.disabled = !caps.has('tag.move') || (!next && tree.next_cursor == null);
    bar.append(apply, up, down);
    if (Number.isInteger(n.page)) bar.append(btn('Show', 'Show this element’s page', () => {
      if (typeof panelNavigate !== 'function' || !panelNavigate(n.page)) toast('That page is not available.', 'warn');
    }, 'show'));
    f.append(bar);
    f.onsubmit = async e => {
      e.preventDefault();
      const patch = {};
      for (const [k, el] of Object.entries(inputs)) if (el.value !== (n[k] ?? '')) patch[k] = el.value;
      if (!Object.keys(patch).length) return toast('Nothing to change.', 'warn');
      const ok = await change('tag.update', { id: n.id, ...patch, ...frame(tree) }, 'Tag changed.');
      if (ok) drafts.delete(n.id); else drawTree();
    };
    return f;
  }
  readingTab.panel.addEventListener('keydown', e => {
    const item = e.target.closest?.('[role="treeitem"]');
    if (e.altKey && (e.key === 'ArrowUp' || e.key === 'ArrowDown') && !e.target.closest?.('input,textarea,select')) {
      const n = item ? byId(Number(item.dataset.id)) : byId(sel);
      if (!n) return;
      e.preventDefault(); sel = n.id; void move(n, e.key === 'ArrowUp' ? -1 : 1); return;
    }
    if (!item) return;
    const items = [...item.parentElement.children], i = items.indexOf(item);
    const to = { ArrowDown: i + 1, ArrowUp: i - 1, Home: 0, End: items.length - 1 }[e.key];
    if (to !== undefined) {
      e.preventDefault();
      const t = items[Math.max(0, Math.min(items.length - 1, to))];
      for (const x of items) x.tabIndex = x === t ? 0 : -1;
      t.focus();
    } else if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); select(Number(item.dataset.id)); }
  });

  // ---- keeping up with the document ----
  async function refresh() {
    if (!ready || !S.doc) return;
    const token = ++seq, keep = tree?.doc === S.doc.doc ? tree.nodes.length : 0;
    const [l, s] = await Promise.all([
      caps.has('layer.set') ? request('list_layers', {}).catch(() => null) : null,
      caps.has('tag.update') ? request('get_structure', { limit: Math.min(500, Math.max(PAGE, keep)) }).catch(() => null) : null,
    ]);
    if (token !== seq) return;
    if (s?.revision !== tree?.revision || s?.doc !== tree?.doc) { checks = asking = picked = null; picking = false; }
    layers = l?.layers?.length ? l : null; tree = s?.has_tree ? s : null;
    show(layersTab, !!layers); show(readingTab, !!tree);
    drawLayers(); drawTree();
  }
  const later = () => { clearTimeout(timer); timer = setTimeout(() => void refresh(), 150); };
  const revised = PDFUI.revisionChanged;
  PDFUI.revisionChanged = function (...rest) { revised?.apply(this, rest); later(); };
  const changed = PDFUI.documentChanged;
  PDFUI.documentChanged = function (...rest) {
    changed?.apply(this, rest); seq++; layers = tree = sel = null; checks = asking = picked = null; picking = false; description = ''; drafts.clear(); show(layersTab, false); show(readingTab, false); later();
  };
  request('get_capabilities', {}).then(c => {
    for (const k of c.edit_kinds ?? []) if (['layer.set', 'tag.update', 'tag.move', 'tag.make', 'tag.artifact'].includes(k)) caps.add(k);
    if (!caps.size) return;
    Object.assign(CHANGE_LABEL, { 'layer.set': 'Change layer', 'tag.update': 'Change tag', 'tag.move': 'Change reading order', 'tag.make': 'Add tag', 'tag.artifact': 'Mark as decoration' });
    ready = true; later();
  }).catch(() => {});
})();

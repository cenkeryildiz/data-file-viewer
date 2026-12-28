/* Edit workspace: click a picture or shape to change it, click a form field to fill it, and the Add image tool.
 * Engine calls: object.edit (select, transform, crop, replace, front, back, delete, align, insert), commit_edit / cancel_edit for
 * previews (object.edit with prepare: the engine's rendering of the candidate), list_form_fields, form.fill, form.reset. Coordinates are displayed page points, y down.
 * Form authoring (Add field, field settings, move/resize) lives in forms-author.js, which this file hands its helpers to. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool || typeof document === 'undefined') return;
  const FORM_AUTHOR = ['form.create', 'form.update', 'form.bulk', 'form.duplicate', 'form.delete', 'form.tab_order', 'form.flatten'];
  const MIN = 4, MAX_FILE = 4 * 1024 * 1024, MAX_PIXELS = 4000000; // the engine takes 6 MiB of base64 and 4 million pixels
  const r2 = n => Math.round(n * 100) / 100;
  const caps = new Set();
  // Whether what stands below keeps its distance to an object that changes size, is cropped or deleted. Remembered; on at first.
  const FOLLOW_KEY = 'pdf-move-below';
  let follow = true;
  try { follow = localStorage.getItem(FOLLOW_KEY) !== 'off'; } catch { /* no storage: on */ }
  const inEdit = () => !!S.doc && PDFUI.workspace?.() === 'edit';
  const wrapOf = i => document.getElementById(`page-${i}`);
  const say = e => typeof explain === 'function' ? explain(e) : e.message;
  const inUi = el => !!el?.closest?.('.obj-sel,.obj-crop,.obj-bar,.form-pop,.form-sel,#editor');
  const onText = el => !!el?.closest?.('.tspan,.tblock'); // text runs keep their clicks: the text editor owns them
  const place = (el, r, page) => Object.assign(el.style, { left: `${r[0] / page.width * 100}%`, top: `${r[1] / page.height * 100}%`,
    width: `${(r[2] - r[0]) / page.width * 100}%`, height: `${(r[3] - r[1]) / page.height * 100}%` });
  const make = (tag, cls, attrs = {}) => Object.assign(document.createElement(tag), { className: cls }, attrs);
  const named = (b, title) => { b.title = title; b.setAttribute('aria-label', title); return b; };
  const status = make('span', 'sr-only'); status.setAttribute('role', 'status'); document.body.append(status);
  let author = null, busy = false, sel = null, pending = null, cropping = null, aligning = false, nudge = null, asked = 0, staging = null, picking = 0, armed = null, swallow = false, forms = null, loadingForms = null, pop = null;

  // ---- one change at a time, sent like Add text: raw request, then the viewer's own redraw and undo bookkeeping ----
  async function change(op, params, done) {
    const why = undoBlocked();
    if (why) { toast(`Not now: ${why}.`, 'warn'); return null; }
    if (busy) return null;
    busy = true; paint();
    try {
      const r = await request(op, params);
      await afterEdit(r); refreshNotes(r); refreshUndo();
      toast(done, 'ok'); return r;
    } catch (e) {
      if (e.status === 409 || (!e.refused && !e.body)) await resync().catch(() => {});
      refreshUndo(); toast(say(e), 'err'); return null;
    } finally { busy = false; paint(); }
  }
  const frame = page => ({ expected_revision: S.revision, page, geo: S.doc.pages[page].geo });

  // ---- selecting what is on the page ----
  async function pick(pt) {
    const ticket = ++picking, doc = S.doc.doc;
    try {
      const r = await request('object.edit', { ...frame(pt.index), action: 'select', point: [r2(pt.x), r2(pt.y)] });
      if (ticket !== picking || S.doc?.doc !== doc || !Array.isArray(r.rect)) return null;
      return { point: [r2(pt.x), r2(pt.y)], rect: r.rect, type: r.object_type };
    } catch (e) { if (e.status === 409) resync().catch(() => {}); return null; } // a refusal means nothing selectable is there
  }
  function clearSel() {
    picking++; cropping = null; aligning = false;
    cancelPending(); document.querySelectorAll('.obj-sel,.obj-crop').forEach(el => el.remove()); sel = null; status.textContent = '';
  }
  const release = token => { if (token) request('cancel_edit', { token }).catch(() => {}); };
  function cancelPending() { // the preview, the preparation still out, and any nudge not yet sent
    asked++; clearTimeout(nudge?.timer); nudge = null;
    const p = pending; pending = null; p?.img?.remove(); release(p?.token);
  }
  async function select(pt, extend) {
    const hit = await pick(pt);
    if (!hit) return;
    if (editorOpen() && !await requestEditorTransition('object')) return;
    if (extend && sel?.page === pt.index && sel.items.length === 1) sel.items.push(hit);
    else { clearSel(); sel = { page: pt.index, items: [hit] }; }
    show(); focusBox();
  }
  const focusBox = () => sel?.items.at(-1).box?.focus({ preventScroll: true });
  // object_type is "image", "rectangle" or "path"; only an image can be cropped or replaced, the others are shapes.
  const noun = it => it.type === 'image' ? 'picture' : 'shape';

  // ---- the selection: outline, handles, and the bar of actions beside it ----
  function show() {
    document.querySelectorAll('.obj-sel,.obj-crop').forEach(el => el.remove());
    const wrap = sel && wrapOf(sel.page), page = sel && S.doc?.pages[sel.page];
    if (!wrap || !page) return clearSel();
    clearSelection(); // the text selection, if any
    if (pending?.img) wrap.append(pending.img); // under the selection boxes
    const solo = sel.items.length === 1, shown = it => pending?.it === it ? nudge?.rect ?? pending.rect : (solo && nudge?.rect) || it.rect;
    for (const it of sel.items) {
      const box = it.box = make('div', 'shape-sel obj-sel', { tabIndex: 0 });
      box.setAttribute('role', 'group');
      box.setAttribute('aria-label', `Selected ${noun(it)}. Arrow keys move it, Delete removes it, Escape deselects.`);
      if (solo && !cropping) box.innerHTML = ['nw', 'ne', 'sw', 'se'].map(h => `<span class="shape-h" data-h="${h}"></span>`).join('');
      place(box, shown(it), page); wrap.append(box);
    }
    const last = sel.items.at(-1), room = (page.height - shown(last)[3]) / page.height * wrap.getBoundingClientRect().height;
    const bar = make('div', `obj-bar${room < 56 ? ' above' : ''}${shown(last)[0] + shown(last)[2] > page.width ? ' end' : ''}`);
    bar.setAttribute('role', 'toolbar'); bar.setAttribute('aria-label', solo ? `${noun(last)} actions` : 'Align');
    for (const [text, title, run, pressed] of buttons()) {
      const b = make('button', '', { type: 'button', textContent: text }); named(b, title);
      if (pressed !== undefined) b.setAttribute('aria-pressed', String(pressed));
      b.onclick = async () => { await run(); if (sel?.items.length) focusBox(); };
      bar.append(b);
    }
    for (const t of ['pointerdown', 'pointerup', 'dblclick', 'click']) bar.addEventListener(t, ev => ev.stopPropagation());
    last.box.append(bar);
    if (solo && !cropping && (!pending || pending.cmd.rect && pending.cmd.action === 'transform')) dragger(last.box, () => shown(last), [0, 0, page.width, page.height], true, (rect, shift) =>
      void stage(last, { action: 'transform', point: last.point, rect: edge(rect, page), stretch: shift }));
    if (cropping) {
      const box = make('div', 'shape-sel obj-crop', { tabIndex: 0 });
      box.innerHTML = ['nw', 'ne', 'sw', 'se'].map(h => `<span class="shape-h" data-h="${h}"></span>`).join('');
      box.setAttribute('aria-label', 'Crop area. Drag its corners, then Apply crop.');
      place(box, cropping.rect, page); wrap.append(box);
      dragger(box, () => cropping.rect, last.rect, false, rect => { cropping.rect = rect; place(box, rect, page); });
    }
    status.textContent = pending ? pending.token ? 'Preview ready. Enter applies, Escape cancels.' : 'Preparing the preview…' : cropping ? 'Crop area shown. Enter applies, Escape cancels.'
      : solo ? `${noun(last)} selected.` : 'Two objects selected. Choose an alignment.';
    paint();
  }
  const edge = (r, page) => [Math.max(0, r2(r[0])), Math.max(0, r2(r[1])), Math.min(page.width, r2(r[2])), Math.min(page.height, r2(r[3]))];
  function paint() { document.querySelectorAll('.obj-bar button').forEach(b => { b.disabled = busy || (b.textContent === 'Apply' && !pending?.token); }); document.querySelector('#object-tools button')?.toggleAttribute('disabled', busy); }

  function buttons() {
    const it = sel.items[0], image = it.type === 'image', act = (cmd, done) => () => direct(cmd, done);
    const turn = cmd => () => stage(it, { action: 'transform', point: it.point, ...cmd });
    const align = ['Align', 'Line it up with the text area of the page', () => { aligning = true; show(); }];
    const placed = !pending || pending.cmd.rect && pending.cmd.action === 'transform'; // a turn or crop is applied or cancelled first
    const edges = run => EDGES.map(([e, name]) => [name, sel.items.length > 1 ? `Align ${name.toLowerCase()} with the first object` : `Align ${name.toLowerCase()} in the text area`, () => run(e)]);
    if (pending) return [...aligning && placed ? edges(alignTo) : [], ['Apply', 'Apply this change (Enter)', applyPending], ['Cancel', 'Discard the preview (Escape)', () => { cancelPending(); show(); }],
      ...!aligning && placed && sel.items.length === 1 ? [align] : [], ...followButton()];
    if (cropping) return [['Apply crop', 'Crop the picture to this area (Enter)', applyCrop], ['Cancel', 'Leave crop (Escape)', () => { cropping = null; show(); }]];
    if (sel.items.length > 1) return edges(e => stage(sel.items[1], { action: 'align', point: sel.items[1].point, anchor: it.point, edge: e }));
    if (aligning) return [...edges(alignTo), ['Back', 'Back to the other actions', () => { aligning = false; show(); }]];
    return [
      align,
      ['Rotate', 'Rotate 90 degrees clockwise', turn({ quarters: 1 })],
      ['Flip ↔', 'Flip horizontally', turn({ flip_h: true })],
      ['Flip ↕', 'Flip vertically', turn({ flip_v: true })],
      ...image ? [['Crop', 'Crop the picture', () => { const [a, b, c, d] = it.rect, x = (c - a) / 10, y = (d - b) / 10; cropping = { rect: [a + x, b + y, c - x, d - y] }; show(); }],
        ['Replace', 'Replace the picture with a PNG or JPEG file', async () => { const img = await chooseImage(); if (img) await direct({ action: 'replace', image: img.data }, 'Picture replaced.'); }]] : [],
      ['Front', 'Bring to front', act({ action: 'front' }, 'Brought to front.')],
      ['Back', 'Send to back', act({ action: 'back' }, 'Sent to back.')],
      ['Delete', `Delete this ${noun(it)}`, remove]];
  }

  // ---- the text below: offered while a preview changes the size of the object and something below could move ----
  const resizes = p => { const a = p.rect, b = p.it.rect; return Math.abs(a[2] - a[0] - b[2] + b[0]) > .5 || Math.abs(a[3] - a[1] - b[3] + b[1]) > .5; };
  function followButton() {
    const p = pending;
    if (!p?.token || !['transform', 'crop'].includes(p.cmd.action) || !resizes(p) || follow && !p.moved) return [];
    return [['Move text below', follow ? 'What is below moves with this change. Press to leave it in place.' : 'What is below stays in place. Press to move it with this change.', () => {
      follow = !follow;
      try { localStorage.setItem(FOLLOW_KEY, follow ? 'on' : 'off'); } catch { /* this tab only */ }
      return stage(p.it, p.cmd);
    }, follow]];
  }
  function stays(why) {
    toast(`The text below stays where it is: ${why === 'below_bottom_margin' ? 'there is no room for it further down the page' : 'it cannot be moved safely here'}.`, 'warn');
  }

  // ---- one object lines up with the area the page's text fills; a page without text counts as a whole ----
  const EDGES = [['left', 'Left'], ['center', 'Centre'], ['right', 'Right'], ['top', 'Top'], ['middle', 'Middle'], ['bottom', 'Bottom']];
  async function textArea(index, page) {
    const { spans = [] } = await api('get_page_text', { page: index, v: page.geo }).catch(() => ({}));
    // Text running up the side is no column, and a page number or running head is no body text.
    const text = spans.filter(s => s.bbox && !(s.bbox[3] - s.bbox[1] > 2 * (s.bbox[2] - s.bbox[0]) && s.text?.length > 2)).map(s => s.bbox);
    const body = text.filter(b => { const y = (b[1] + b[3]) / 2 / page.height; return y > .075 && y < .925; }), use = body.length ? body : text;
    return use.length ? use.reduce((a, b) => [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])]) : [0, 0, page.width, page.height];
  }
  async function alignTo(e) {
    const it = sel.items[0], index = sel.page, page = S.doc.pages[index], revision = S.revision, area = await textArea(index, page);
    if (sel?.items[0] !== it || revision !== S.revision) return;
    const r = nudge?.rect ?? pending?.rect ?? it.rect, stretch = pending?.cmd.stretch;
    clearTimeout(nudge?.timer); nudge = null;
    const dx = { left: area[0] - r[0], center: (area[0] + area[2] - r[0] - r[2]) / 2, right: area[2] - r[2] }[e] ?? 0;
    const dy = { top: area[1] - r[1], middle: (area[1] + area[3] - r[1] - r[3]) / 2, bottom: area[3] - r[3] }[e] ?? 0;
    await stage(it, { action: 'transform', point: it.point, rect: edge(moved(r, dx, dy, [0, 0, page.width, page.height]), page), ...stretch === undefined ? {} : { stretch } });
  }

  // ---- drag to move, drag a corner to resize (aspect kept unless Shift is held) ----
  const moved = (r, dx, dy, b) => { dx = Math.max(b[0] - r[0], Math.min(b[2] - r[2], dx)); dy = Math.max(b[1] - r[1], Math.min(b[3] - r[3], dy)); return [r[0] + dx, r[1] + dy, r[2] + dx, r[3] + dy]; };
  function sized(r, h, p, b, keep) {
    const w = r[2] - r[0], t = r[3] - r[1], sx = h.includes('w') ? -1 : 1, sy = h.includes('n') ? -1 : 1, ax = sx < 0 ? r[2] : r[0], ay = sy < 0 ? r[3] : r[1];
    const room = [sx < 0 ? ax - b[0] : b[2] - ax, sy < 0 ? ay - b[1] : b[3] - ay];
    let nw = Math.min(room[0], Math.max(MIN, sx * (p.x - ax))), nh = Math.min(room[1], Math.max(MIN, sy * (p.y - ay)));
    if (keep) { const s = Math.min(Math.max(nw / w, nh / t), room[0] / w, room[1] / t); nw = w * s; nh = t * s; }
    const nx = ax + sx * nw, ny = ay + sy * nh;
    return [Math.min(ax, nx), Math.min(ay, ny), Math.max(ax, nx), Math.max(ay, ny)];
  }
  function dragger(box, get, bounds, lock, done, at = () => sel.page) {
    let d = null;
    const page = () => S.doc.pages[at()];
    box.onpointerdown = ev => {
      if (ev.button !== 0 || busy || ev.target.closest('.obj-bar')) return;
      ev.stopPropagation(); ev.preventDefault(); box.focus({ preventScroll: true }); box.setPointerCapture(ev.pointerId);
      d = { h: ev.target.dataset.h || '', from: pagePoint(ev, at()), rect: [...get()] }; d.now = d.rect;
    };
    box.onpointermove = ev => {
      if (!d) return;
      const p = pagePoint(ev, at());
      d.now = d.h ? sized(d.rect, d.h, p, bounds, lock && !ev.shiftKey) : moved(d.rect, p.x - d.from.x, p.y - d.from.y, bounds);
      place(box, d.now, page());
    };
    box.onpointerup = ev => {
      const x = d; d = null; if (!x) return; ev.stopPropagation();
      if (x.now.every((v, i) => Math.abs(v - x.rect[i]) < .5)) return place(box, x.rect, page());
      done(x.now, ev.shiftKey);
    };
    box.onpointercancel = () => { if (d) { place(box, d.rect, page()); d = null; } };
  }

  // ---- a geometry change is prepared first: the engine renders its candidate, and Apply commits that very preparation ----
  const stage = (it, cmd) => staging = prepare(it, cmd);
  async function prepare(it, cmd) {
    if (busy || undoBlocked()) return show();
    const ticket = ++asked, page = sel.page, revision = S.revision, doc = S.doc.doc, supersedes = pending?.token;
    const focused = document.activeElement?.classList.contains('obj-sel');
    pending = { img: pending?.img, rect: cmd.rect ?? it.rect, it, cmd };
    show(); if (focused) focusBox();
    try {
      const r = await request('object.edit', { ...frame(page), ...cmd, move_below: follow, prepare: true, dpi: Math.round(renderDpi()), ...(supersedes ? { supersedes } : {}) });
      if (ticket !== asked || doc !== S.doc?.doc || revision !== S.revision) return release(r.token); // asked over or out of date
      if (!r.token || !Array.isArray(r.rect) || !r.preview?.png) throw Object.assign(new Error('The engine returned no preview.'), { refused: true });
      const img = make('img', 'obj-preview', { alt: '', src: `data:image/png;base64,${r.preview.png}` }); place(img, r.preview.box, S.doc.pages[page]);
      pending.img?.remove();
      pending = { token: r.token, geo: r.geo, revision, doc, page, img, rect: r.rect, it, cmd, moved: !!r.moved_below };
      if (r.below_blocked) stays(r.below_blocked.reason);
    } catch (e) {
      if (ticket !== asked) return;
      cancelPending();
      if (e.status === 409) await resync().catch(() => {});
      toast(say(e), 'err');
    }
    const still = document.activeElement?.classList.contains('obj-sel');
    show(); if (still) focusBox();
  }
  async function applyPending() {
    if (nudge) await flushNudge(); else await staging;
    const p = pending;
    if (!p?.token) return;
    if (p.doc !== S.doc?.doc || p.revision !== S.revision) { cancelPending(); show(); return toast('The page changed. Try again.', 'warn'); }
    pending = null; p.img.remove();
    const r = await change('commit_edit', { token: p.token, geo: p.geo }, 'Updated.');
    if (r) await again(r.rect, p.page); else if (sel) show();
    return !!r;
  }
  globalThis.dfvUnsaved?.add({ open: () => !!(pending || nudge || cropping), apply: () => cropping ? false : applyPending(), why: 'Apply or cancel the change to the picture first.' });
  globalThis.dfvUnsaved?.add({ open: () => !!pop?.typed, apply: async () => { if (pop.typed !== 'value' || !pop.apply) return false; await pop.apply(); return !pop; }, why: 'Apply or close the form field first.' });
  async function applyCrop() {
    const [a, b, c, d] = cropping.rect, c2 = v => Math.ceil(v * 100) / 100, f2 = v => Math.floor(v * 100) / 100; // inward, so the crop stays inside the picture
    const it = sel.items[0];
    cropping = null;
    await stage(it, { action: 'crop', point: it.point, rect: [c2(a), c2(b), f2(c), f2(d)] });
  }
  // Changes that need no preview: the result is on the page at once, and one undo reverses it.
  async function direct(cmd, done) {
    cancelPending();
    const page = sel.page, r = await change('object.edit', { ...frame(page), point: sel.items[0].point, ...cmd }, done);
    if (r) await again(r.rect, page); else if (sel) show();
  }
  async function again(rect, page) { // select the changed object where it now is, or let go
    clearSel();
    if (rect) { const hit = await pick({ index: page, x: (rect[0] + rect[2]) / 2, y: (rect[1] + rect[3]) / 2 }); if (hit) { sel = { page, items: [hit] }; show(); focusBox(); } }
  }
  async function remove() {
    if (!sel || !await dfvConfirm('Delete', `Delete this ${noun(sel.items[0])} from the page?`)) return;
    cancelPending();
    const it = sel.items[0], page = sel.page;
    const r = await change('object.edit', { ...frame(page), point: it.point, action: 'delete', move_below: follow }, 'Deleted.');
    if (r?.below_blocked) stays(r.below_blocked.reason);
    if (r) clearSel(); else if (sel) show();
  }

  // ---- arrow keys: 1 pt (Shift 10 pt), previewed once the keys pause; Enter applies ----
  async function flushNudge() {
    const n = nudge; if (!n || !sel) return;
    clearTimeout(n.timer); nudge = null;
    await stage(sel.items[0], { action: 'transform', point: sel.items[0].point, rect: edge(n.rect, S.doc.pages[sel.page]) });
  }
  function nudgeBy(dx, dy) {
    if (pending && !(pending.cmd.rect && pending.cmd.action === 'transform')) return; // apply or cancel a turn or crop first
    const it = sel.items[0], page = S.doc.pages[sel.page];
    nudge ??= { rect: [...(pending?.rect ?? it.rect)] };
    nudge.rect = moved(nudge.rect, dx, dy, [0, 0, page.width, page.height]); place(it.box, nudge.rect, page);
    clearTimeout(nudge.timer); nudge.timer = setTimeout(() => void flushNudge(), 300);
  }

  // ---- pictures from disk: PNG or JPEG, read here and sent as base64 ----
  function size(b) {
    const v = new DataView(b.buffer, b.byteOffset, b.byteLength);
    if (b.length > 24 && b[0] === 0x89 && b[1] === 0x50 && b[2] === 0x4e && b[3] === 0x47) return [v.getUint32(16), v.getUint32(20)];
    if (b[0] === 0xff && b[1] === 0xd8) {
      for (let i = 2; i + 9 < b.length;) {
        if (b[i] !== 0xff) { i++; continue; }
        const m = b[i + 1];
        if (m >= 0xc0 && m <= 0xcf && m !== 0xc4 && m !== 0xc8 && m !== 0xcc) return [v.getUint16(i + 7), v.getUint16(i + 5)];
        i += m === 0xff ? 1 : 2 + v.getUint16(i + 2);
      }
    }
    return null;
  }
  const chooser = make('input', '', { type: 'file', accept: 'image/png,image/jpeg', hidden: true }); chooser.setAttribute('aria-label', 'Choose a PNG or JPEG picture');
  function chooseImage() {
    return new Promise(resolve => {
      chooser.value = '';
      chooser.onchange = async () => {
        const file = chooser.files?.[0]; chooser.value = '';
        if (!file) return resolve(null);
        if (file.size > MAX_FILE) { toast('Choose a picture under 4 MB.', 'warn'); return resolve(null); }
        const bytes = new Uint8Array(await file.arrayBuffer()), px = size(bytes);
        if (!px || !px[0] || !px[1]) { toast('Choose a PNG or JPEG picture.', 'warn'); return resolve(null); }
        if (px[0] * px[1] > MAX_PIXELS) { toast('That picture has more than 4 million pixels. Choose a smaller one.', 'warn'); return resolve(null); }
        let text = ''; for (let i = 0; i < bytes.length; i += 0x8000) text += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
        resolve({ data: btoa(text), w: px[0], h: px[1] });
      };
      chooser.oncancel = () => resolve(null);
      chooser.click();
    });
  }

  // ---- the one permanent tool ----
  const tools = make('div', 'tgroup', { id: 'object-tools' });
  const add = named(make('button', 'tbtn wide', { type: 'button', textContent: 'Add image' }), 'Add a PNG or JPEG picture to the page');
  add.setAttribute('aria-pressed', 'false'); tools.append(add, chooser);
  const arm = img => { armed = img; add.setAttribute('aria-pressed', String(!!img)); if (img) { clearSel(); toast('Click where the picture should go. Escape cancels.', 'ok'); } };
  add.onclick = async () => {
    if (armed) return arm(null);
    if (busy || !S.doc || (editorOpen() && !await requestEditorTransition('insert'))) return;
    arm(await chooseImage());
  };
  document.addEventListener('pointerdown', async ev => {
    if (!armed || busy || ev.button !== 0 || !ev.target.closest?.('#stage')) return;
    const pt = pagePoint(ev), img = armed;
    if (!pt || undoBlocked()) return;
    ev.preventDefault(); ev.stopImmediatePropagation(); swallow = true; arm(null);
    const page = S.doc.pages[pt.index], k = Math.min(.75, 240 / Math.max(img.w, img.h), page.width / img.w, page.height / img.h);
    const w = img.w * k, h = img.h * k, x = Math.max(0, Math.min(page.width - w, pt.x)), y = Math.max(0, Math.min(page.height - h, pt.y)), f = v => Math.floor(v * 100) / 100;
    const r = await change('object.edit', { ...frame(pt.index), action: 'insert', rect: [f(x), f(y), f(x + w), f(y + h)], image: img.data }, 'Picture added.');
    if (r) await again(r.rect, pt.index);
  }, true);

  // ---- clicks: a form field claims its click at once; a picture or shape only when the engine finds one there ----
  let down = null;
  document.addEventListener('pointerdown', ev => {
    down = ev.button === 0 ? { x: ev.clientX, y: ev.clientY } : null;
    if (!inUi(ev.target) && ev.target.closest?.('#stage') && !(ev.shiftKey && sel)) clearSel();
    if (pop && !pop.contains(ev.target) && !ev.target.closest?.('.form-sel')) closeForm();
  }, true);
  document.addEventListener('pointerup', ev => {
    if (swallow) setTimeout(() => { swallow = false; }, 0);
    const d = down; down = null;
    if (!d || !caps.has('object.edit') || !inEdit() || busy || armed || ev.button !== 0 || Math.hypot(ev.clientX - d.x, ev.clientY - d.y) > 4
      || !ev.target.closest?.('#stage') || inUi(ev.target) || onText(ev.target)) return;
    const pt = pagePoint(ev);
    if (pt && !widgetAt(pt)) void select(pt, ev.shiftKey);
  }, true);
  document.addEventListener('click', ev => {
    if (swallow) { swallow = false; ev.preventDefault(); ev.stopImmediatePropagation(); return; }
    if (!caps.has('form.fill') || !inEdit() || !ev.target.closest?.('#stage') || inUi(ev.target)) return;
    const pt = pagePoint(ev), hit = pt && widgetAt(pt);
    if (!hit) return;
    ev.preventDefault(); ev.stopImmediatePropagation(); void openField(hit, pt.index);
  }, true);
  document.addEventListener('keydown', ev => {
    if (ev.target.closest?.('input,textarea,select,dialog,[contenteditable]')) return;
    const own = ev.target.classList?.contains('obj-sel');
    if (ev.key === 'Escape' && (armed || pending || nudge || cropping || sel || pop)) {
      ev.stopPropagation(); ev.preventDefault();
      if (armed) arm(null); else if (pop) closeForm(true); else if (pending || nudge) { cancelPending(); show(); focusBox(); } else clearSel();
    } else if (ev.key === 'Enter' && (pending || nudge || cropping) && !ev.target.closest('button')) {
      ev.stopPropagation(); ev.preventDefault(); void (cropping ? applyCrop() : applyPending());
    } else if (own && sel?.items.length === 1 && !cropping && !busy) {
      const step = ev.shiftKey ? 10 : 1, d = { ArrowLeft: [-step, 0], ArrowRight: [step, 0], ArrowUp: [0, -step], ArrowDown: [0, step] }[ev.key];
      if (d) { ev.stopPropagation(); ev.preventDefault(); nudgeBy(...d); }
      else if (ev.key === 'Delete' || ev.key === 'Backspace') { ev.stopPropagation(); ev.preventDefault(); void remove(); }
    }
  }, true);

  // ---- form fields ----
  const bit = (f, n) => (f.flags >>> n & 1) === 1;
  function loadForms() {
    if (!(caps.has('form.fill') || caps.has('form.create')) || !S.doc) return Promise.resolve(null);
    if (forms?.revision === S.revision && forms.doc === S.doc.doc) return Promise.resolve(forms);
    return loadingForms ??= request('list_form_fields', {}).then(r => (forms = { doc: r.doc, layout: r.layout, revision: r.revision, fields: r.fields ?? [] }), () => (forms = null))
      .finally(() => { loadingForms = null; });
  }
  function widgetAt(pt) {
    if (!forms || forms.doc !== S.doc?.doc) return null;
    let best = null, area = Infinity;
    for (const f of forms.fields) {
      if (f.kind === 'button' && !caps.has('form.update')) continue;
      f.widgets.forEach((w, i) => {
        if (w.page !== pt.index || w.hidden) return;
        const r = Array.isArray(w.box) ? w.box : null, a = r && (r[2] - r[0]) * (r[3] - r[1]);
        if (r && pt.x >= r[0] && pt.x <= r[2] && pt.y >= r[1] && pt.y <= r[3] && a < area) { best = { name: f.name, i, r }; area = a; }
      });
    }
    return best;
  }
  function closeForm(focus = false) { const p = pop; pop = null; p?.remove(); author?.closed(); if (focus) focusBox(); }
  async function openField(hit, index) {
    closeForm(); clearSel();
    if (editorOpen() && !await requestEditorTransition('field')) return;
    const now = await loadForms(), f = now?.fields.find(x => x.name === hit.name), w = f?.widgets[hit.i], page = S.doc?.pages[index], wrap = wrapOf(index);
    if (!f || !w || !page || !wrap) return;
    const locked = f.kind === 'button' || f.read_only || f.kind === 'signature' || (f.kind === 'text' && (bit(f, 13) || bit(f, 20) || bit(f, 25))); // password, file and rich text fields are not filled here
    const short = f.name.split('.').pop().replace(/\[\d+\]$/, '') || f.name;
    pop = make('form', 'form-pop'); pop.setAttribute('role', 'dialog'); pop.setAttribute('aria-label', `Field ${short}`);
    const [x0, y0, x1, y1] = hit.r, below = page.height - y1 > 170 || y0 < 170;
    pop.style.top = below ? `calc(${y1 / page.height * 100}% + 6px)` : 'auto'; pop.style.bottom = below ? 'auto' : `calc(${(1 - y0 / page.height) * 100}% + 6px)`;
    if (x0 + x1 > page.width) { pop.style.right = `${(1 - x1 / page.width) * 100}%`; pop.style.left = 'auto'; } else pop.style.left = `${x0 / page.width * 100}%`;
    const title = make('div', 'form-title', { textContent: short, title: f.name }), values = f.values ?? [];
    const actions = make('div', 'form-actions'), button = (text, tip, fn, cls = '') => { const b = named(make('button', cls, { type: 'button', textContent: text }), tip); b.onclick = fn; return b; };
    let input, collect = () => [];
    if (locked) {
      const note = f.kind === 'button' ? 'Button actions are disabled.' : f.kind === 'signature' ? 'Signature field. Signing is not available here.' : f.read_only ? 'This field is read-only.' : 'This field is protected.';
      input = make('div', 'form-note', { textContent: bit(f, 13) ? note : `${values.join(', ') || 'No value'}. ${note}` });
    } else if (f.kind === 'checkbox') {
      input = make('label', 'form-check'); const box = make('input', '', { type: 'checkbox', checked: values.length > 0 && values[0] !== 'Off' });
      input.append(box, ` ${short}`); collect = () => box.checked ? [w.on_state] : [];
    } else if (f.kind === 'radio') {
      input = make('fieldset', 'form-radios'); input.append(make('legend', 'sr-only', { textContent: short }));
      const seen = new Set(), group = `radio-${index}-${hit.i}`;
      f.widgets.forEach(x => {
        if (!x.on_state || seen.has(x.on_state)) return; seen.add(x.on_state);
        const l = make('label'), r = make('input', '', { type: 'radio', name: group, value: x.on_state, checked: x.state === x.on_state });
        l.append(r, ` ${x.export || x.on_state}`); input.append(l);
      });
      collect = () => [...input.querySelectorAll('input:checked')].map(r => r.value);
    } else if (f.kind === 'combo' || f.kind === 'list') {
      const opts = (f.options ?? []).map(o => Array.isArray(o) ? o : [o, o]);
      if (f.kind === 'combo' && bit(f, 18)) {
        input = make('input', '', { type: 'text', value: values[0] ?? '' }); input.setAttribute('list', 'form-options'); input.setAttribute('aria-label', short);
        const list = make('datalist', '', { id: 'form-options' }); opts.forEach(([e, d]) => list.append(new Option(d, e))); pop.append(list);
      } else {
        input = make('select', ''); input.setAttribute('aria-label', short);
        if (f.kind === 'list' || bit(f, 21)) { input.multiple = bit(f, 21); input.size = Math.min(6, Math.max(2, opts.length)); }
        opts.forEach(([e, d]) => { const o = new Option(d, e); o.selected = values.includes(e) || values.includes(d); input.append(o); });
      }
      collect = () => input.tagName === 'SELECT' ? [...input.selectedOptions].map(o => o.value) : [input.value];
    } else {
      const long = bit(f, 12);
      input = make(long ? 'textarea' : 'input', '', { value: values[0] ?? '' }); if (long) input.rows = 4; else input.type = 'text';
      if (f.max_length) input.maxLength = f.max_length; input.setAttribute('aria-label', short);
      collect = () => [input.value];
    }
    const apply = async () => {
      const cmd = { expected_revision: S.revision, name: f.name, doc: now.doc, layout: now.layout };
      if (await change('form.fill', { ...cmd, values: collect() }, 'Field filled.')) closeForm(true);
    };
    pop.addEventListener('input', ev => { if (pop && pop.typed !== 'settings') pop.typed = ev.target.closest('.form-settings') ? 'settings' : 'value'; });
    if (!locked) {
      pop.apply = apply;
      actions.append(button('Apply', 'Apply this value to the field', apply, 'primary'),
        button('Reset field', 'Put the field back to its default value', async () => {
          if (await change('form.reset', { expected_revision: S.revision, name: f.name, doc: now.doc, layout: now.layout }, 'Field reset.')) closeForm(true);
        }));
    }
    actions.append(button('Close', 'Close without changing the field (Escape)', () => closeForm(true)));
    pop.append(title, input, actions);
    author?.mount({ f, w, hit, index, now, pop, actions, page, wrap, short });
    for (const t of ['pointerdown', 'pointerup', 'dblclick', 'click', 'keydown']) pop.addEventListener(t, ev => {
      ev.stopPropagation();
      if (t !== 'keydown') return;
      if (ev.key === 'Escape') { ev.preventDefault(); closeForm(true); }
      else if (ev.key === 'Enter' && !locked && ev.target.tagName !== 'BUTTON' && ev.target.tagName !== 'SELECT' && (ev.target.tagName !== 'TEXTAREA' || ev.metaKey || ev.ctrlKey) && !ev.target.closest('.form-settings')) { ev.preventDefault(); void apply(); }
    });
    pop.onsubmit = ev => ev.preventDefault();
    wrap.append(pop); (pop.querySelector('input,select,textarea,button,summary') ?? pop).focus({ preventScroll: true });
  }

  // ---- keeping up with the document ----
  const revised = PDFUI.revisionChanged;
  PDFUI.revisionChanged = function (...rest) { revised?.apply(this, rest); closeForm(); if (sel && !busy) clearSel(); if (inEdit()) void loadForms(); };
  const changed = PDFUI.documentChanged;
  PDFUI.documentChanged = function (...rest) { changed?.apply(this, rest); clearSel(); closeForm(); forms = null; if (inEdit()) void loadForms(); };
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function (next, ...rest) { leaving?.call(this, next, ...rest); if (next !== 'edit') { clearSel(); closeForm(); arm(null); } else void loadForms(); };

  request('get_capabilities', {}).then(c => {
    for (const k of c.edit_kinds ?? []) if (['object.edit', 'form.fill', 'form.reset', ...FORM_AUTHOR].includes(k)) caps.add(k);
    Object.assign(CHANGE_LABEL, { 'object.edit': 'Edit picture or shape', 'form.fill': 'Fill form field', 'form.reset': 'Reset form field',
      'form.create': 'Add form field', 'form.update': 'Change form field', 'form.bulk': 'Change form fields', 'form.duplicate': 'Duplicate form field', 'form.delete': 'Delete form field', 'form.tab_order': 'Change tab order', 'form.flatten': 'Make completed copy' });
    author = caps.has('form.create') ? globalThis.dfvFormAuthor?.({ caps, change, make, named, say, place, dragger, wrapOf, loadForms, openField, closeForm, reset: () => { clearSel(); closeForm(); },
      busy: () => busy }) ?? null : null;
    if (caps.has('object.edit')) { document.getElementById('workspace-parking').append(tools); PDFUI.addTool(tools.id, 'edit'); }
    if (inEdit()) void loadForms();
  }).catch(() => {});
})();

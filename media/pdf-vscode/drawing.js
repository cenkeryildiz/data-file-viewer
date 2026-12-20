/* Shapes, Sketch and Text box, as in Preview's Markup bar. Drawing goes through the native annotation boundary; the page is never edited in the DOM. */
(() => {
  const round = n => Math.round(n * 100) / 100;
  const TEXTUAL = ['text', 'callout'], FILLABLE = ['box', 'ellipse', 'text', 'callout'], MIN = 4;
  const SELECTABLE = ['Square', 'Circle', 'Line', 'Ink', 'FreeText', 'Polygon', 'PolyLine', 'Stamp'];
  // A drag (or a click, which gets a default size) as the engine's coordinates for `shape`, in displayed page points.
  function geometry(shape, points, page) {
    if (!points.length) throw Error('Choose a location on the page.');
    const first = points[0], last = points.at(-1);
    if (shape === 'ink') {
      if (points.length < 2 || !points.some(p => Math.hypot(p.x - first.x, p.y - first.y) >= .25)) throw Error('Drag on the page to draw a stroke.');
      return { strokes: [points.map(p => [round(p.x), round(p.y)])] };
    }
    const a = [first.x, first.y], b = [last.x, last.y];
    if (Math.hypot(a[0] - b[0], a[1] - b[1]) < 3) { // a click: a default size, kept on the page
      const w = shape === 'text' || shape === 'callout' ? 150 : 100, h = TEXTUAL.includes(shape) ? 40 : 45;
      a[0] = Math.min(a[0], page.width - w); a[1] = Math.min(a[1], page.height - h); b[0] = a[0] + w; b[1] = a[1] + h;
      if (shape === 'line' || shape === 'arrow') { a[1] += h; b[1] -= h; }
    }
    if (shape === 'line' || shape === 'arrow') return { from: a.map(round), to: b.map(round) };
    const rect = [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[0], b[0]), Math.max(a[1], b[1])].map(round);
    if (shape !== 'callout') return { rect };
    // The leader leaves below the box, or above it when the page ends there.
    const down = rect[3] + 34 <= page.height, edge = down ? rect[3] : rect[1], s = down ? 1 : -1;
    const clampX = x => Math.max(0, Math.min(page.width, x));
    return { rect, knee: [round(clampX(rect[0] + (rect[2] - rect[0]) / 4)), round(edge + 12 * s)], point: [round(clampX(rect[0] + (rect[2] - rect[0]) / 8)), round(edge + 32 * s)] };
  }
  // Whether `point` is on the shape's outline (or anywhere in a box, text or stroke shape): a click inside an empty rectangle stays a click on the text under it.
  function near(a, p) {
    const [x0, y0, x1, y1] = a.edit_rect, T = 5;
    if (p.x < x0 - T || p.x > x1 + T || p.y < y0 - T || p.y > y1 + T) return false;
    if (['Square', 'Circle', 'Polygon', 'PolyLine'].includes(a.kind)) return !(p.x > x0 + T && p.x < x1 - T && p.y > y0 + T && p.y < y1 - T);
    if (a.kind !== 'Line') return true;
    const w = x1 - x0, h = y1 - y0, len = Math.hypot(w, h) || 1; // a line lies on one diagonal of its box
    return Math.min(Math.abs((p.x - x0) * h - (p.y - y0) * w), Math.abs((p.x - x0) * h + (p.y - y1) * w)) / len <= T;
  }
  // The annotation under `point` that the tools can edit: the smallest box that holds it.
  function hit(annots, page, point) {
    return annots.filter(a => a.page === page && a.xref > 0 && SELECTABLE.includes(a.kind) && a.edit_rect?.length === 4 && near(a, point))
      .sort((a, b) => (a.edit_rect[2] - a.edit_rect[0]) * (a.edit_rect[3] - a.edit_rect[1]) - (b.edit_rect[2] - b.edit_rect[0]) * (b.edit_rect[3] - b.edit_rect[1]))[0] ?? null;
  }
  // The rectangle after dragging handle `h` ("nw", "se", ...) to (x, y), or the whole box by (dx, dy) when `h` is empty; always on the page.
  function dragged(rect, h, x, y, dx, dy, page) {
    if (!h) {
      dx = Math.max(-rect[0], Math.min(page.width - rect[2], dx)); dy = Math.max(-rect[1], Math.min(page.height - rect[3], dy));
      return [rect[0] + dx, rect[1] + dy, rect[2] + dx, rect[3] + dy];
    }
    const r = [...rect];
    if (h.includes('w')) r[0] = Math.min(x, r[2] - MIN); if (h.includes('e')) r[2] = Math.max(x, r[0] + MIN);
    if (h.includes('n')) r[1] = Math.min(y, r[3] - MIN); if (h.includes('s')) r[3] = Math.max(y, r[1] + MIN);
    return r;
  }
  globalThis.DfvDrawing = { geometry, hit, dragged };
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool || typeof document === 'undefined') return;
  if (typeof CHANGE_LABEL !== 'undefined') Object.assign(CHANGE_LABEL, { 'annot.draw': 'Draw shape', 'annot.move': 'Move shape', 'annot.resize': 'Resize shape', 'annot.style': 'Restyle shape' });

  const icon = d => `<svg viewBox="0 0 20 20" aria-hidden="true">${d}</svg>`;
  const SHAPES = [
    ['box', 'Rectangle', icon('<rect x="3.5" y="5" width="13" height="10" rx="1"/>')],
    ['ellipse', 'Oval', icon('<ellipse cx="10" cy="10" rx="7" ry="5"/>')],
    ['line', 'Line', icon('<path d="M4 16 16 4"/>')],
    ['arrow', 'Arrow', icon('<path d="M4 16 16 4M9 4h7v7"/>')],
    ['callout', 'Callout', icon('<path d="M3.5 4h13v9h-7l-4 3.5V13h-2z"/>')],
  ];
  const SKETCH = icon('<path d="M3 14c2-6 4-8 5-5s2 4 4 0 3-3 5-2"/>'), TEXTBOX = icon('<path d="M3.5 4.5h13v11h-13zM7.5 8h5M10 8v5"/>');
  const WIDTHS = [[1, 'Thin'], [2, 'Medium'], [4, 'Thick'], [8, 'Extra thick']];
  const NAMES = ['Yellow', 'Green', 'Blue', 'Pink', 'Purple'];
  const style = { color: [0, 0, 0], fill: null, width: 2 }; // the last chosen look; new shapes use it
  let mode = null, sel = null, busy = false, gesture = null, swallow = false, caps = new Set(), cache = null, text = null;

  const group = document.createElement('div'); group.id = 'shapes-tools'; group.className = 'tgroup'; group.setAttribute('role', 'group'); group.setAttribute('aria-label', 'Shapes and drawing');
  const button = (id, label, svg, extra = '') => `<button id="${id}" type="button" class="tbtn" aria-label="${label}" title="${label}" ${extra}>${svg}</button>`;
  group.innerHTML = button('shape-menu-toggle', 'Shapes', SHAPES[0][2], 'aria-haspopup="menu" aria-expanded="false" aria-pressed="false"')
    + button('shape-sketch', 'Sketch', SKETCH, 'aria-pressed="false"') + button('shape-text', 'Text box', TEXTBOX, 'aria-pressed="false"')
    + button('shape-border', 'Border colour', icon('<rect class="edge" x="3" y="3" width="14" height="14" rx="2"/><rect class="ring" x="6" y="6" width="8" height="8" rx="1" stroke-width="2.5"/>'), 'aria-haspopup="menu" aria-expanded="false"')
    + button('shape-fill', 'Fill colour', icon('<rect class="edge" x="3" y="3" width="14" height="14" rx="2"/><rect class="chip" x="5.5" y="5.5" width="9" height="9" rx="1"/><path class="none" d="M5.5 14.5 14.5 5.5"/>'), 'aria-haspopup="menu" aria-expanded="false"')
    + button('shape-width', 'Line thickness', icon(WIDTHS.map(([w], i) => `<path d="M3 ${3.5 + i * 4.3}h14" stroke-width="${[1, 2, 3.5, 5][i]}"/>`).join('')), 'aria-haspopup="menu" aria-expanded="false"');
  document.getElementById('workspace-parking').append(group); PDFUI.addTool(group.id, 'annotate');
  const $ = id => group.querySelector('#' + id);
  const pop = document.createElement('div'); pop.id = 'shape-pop'; pop.setAttribute('role', 'menu'); pop.hidden = true; document.body.append(pop);
  const status = document.createElement('span'); status.className = 'sr-only'; status.setAttribute('role', 'status'); group.append(status);

  const colours = () => [[0, 0, 0], ...markColors(), ...recentColors('shape')];
  const same = (a, b) => a && b && toHex(a) === toHex(b);
  const nameOf = (c, i) => i === 0 ? 'Black' : NAMES[i - 1] || toHex(c);
  function paint() {
    const current = SHAPES.find(([k]) => k === mode) || SHAPES.find(([k]) => k === group.dataset.shape) || SHAPES[0];
    $('shape-menu-toggle').innerHTML = current[2];
    for (const [id, on] of [['shape-menu-toggle', SHAPES.some(([k]) => k === mode)], ['shape-sketch', mode === 'ink'], ['shape-text', mode === 'text']]) {
      $(id).setAttribute('aria-pressed', String(on)); $(id).classList.toggle('on', on);
    }
    $('shape-border').querySelector('.ring').style.stroke = rgb(style.color);
    $('shape-fill').querySelector('.chip').style.fill = style.fill ? rgb(style.fill) : 'none'; $('shape-fill').querySelector('.none').style.display = style.fill ? 'none' : '';
    $('shape-width').querySelectorAll('path').forEach((p, i) => { p.style.opacity = WIDTHS[i][0] === style.width ? 1 : .35; });
    const fillLocked = !!sel && !["Square", "Circle", "Polygon"].includes(sel.kind);
    $('shape-fill').disabled = busy || fillLocked || !caps.has('annot.draw') || !S.doc;
    $('shape-fill').title = fillLocked ? 'This shape has no editable interior fill' : 'Fill colour';
    for (const id of ['shape-menu-toggle', 'shape-sketch', 'shape-text']) $(id).disabled = busy || !caps.has('annot.draw') || !S.doc;
    for (const id of ['shape-border', 'shape-width']) $(id).disabled = busy || !caps.has('annot.draw') || !S.doc;
    status.textContent = mode ? `${(SHAPES.find(([k]) => k === mode) || [, mode === 'ink' ? 'Sketch' : 'Text box'])[1]} on. Drag on the page. Esc cancels.` : '';
  }
  function setMode(next) {
    if (next === mode) next = null;
    if (next && text) { text.ta.focus(); return; }
    if (next) { setActiveMarkup(null); formulaMode(false); unselect(); }
    mode = next; if (SHAPES.some(([k]) => k === next)) group.dataset.shape = next;
    document.getElementById('pages')?.classList.toggle('boxing', !!mode); paint();
  }

  // ---- the popover: one menu element, filled for whichever button opened it ----
  let opener = null;
  const closePop = (focus = false) => { pop.hidden = true; opener?.setAttribute('aria-expanded', 'false'); if (focus) opener?.focus(); opener = null; };
  function openPop(btn, items) {
    if (opener === btn) return closePop(true);
    closePop(); opener = btn; pop.replaceChildren(...items); pop.hidden = false; btn.setAttribute('aria-expanded', 'true');
    const r = btn.getBoundingClientRect();
    pop.style.left = Math.max(8, Math.min(r.left, innerWidth - pop.offsetWidth - 8)) + 'px';
    pop.style.top = Math.max(8, Math.min(r.bottom + 4, innerHeight - pop.offsetHeight - 8)) + 'px';
    (pop.querySelector('[aria-checked="true"]') || pop.querySelector('button')).focus();
  }
  const item = (label, html, checked, act) => {
    const b = document.createElement('button'); b.type = 'button'; b.setAttribute('role', 'menuitemradio'); b.setAttribute('aria-checked', String(!!checked));
    b.setAttribute('aria-label', label); b.title = label; b.innerHTML = html; b.onclick = () => { closePop(true); act(); }; return b;
  };
  const swatch = (c, extra = '') => `<span class="mark-swatch ${extra}" style="${c ? 'background:' + rgb(c) : ''}" aria-hidden="true"></span>`;
  function colourItems(key, none) {
    const list = colours(), out = [];
    if (none) out.push(item('No fill', swatch(null, 'none-swatch'), !style[key], () => choose(key, null)));
    list.forEach((c, i) => out.push(item(nameOf(c, i), swatch(c), same(c, style[key]), () => choose(key, c))));
    const more = item('More colours…', swatch(null, 'any-color'), false, () => picker.click()); more.setAttribute('role', 'menuitem'); out.push(more);
    return out;
  }
  const picker = document.createElement('input'); picker.type = 'color'; picker.id = 'shape-color'; picker.tabIndex = -1; picker.setAttribute('aria-label', 'Colour'); picker.value = '#000000';
  group.append(picker);
  let pickKey = 'color';
  picker.onchange = () => {
    const c = fromHex(picker.value);
    if (!colours().some(x => same(x, c))) {
      RECENT_COLORS.shape = [c, ...recentColors('shape')].slice(0, 4);
      try { localStorage.setItem(RECENT_COLORS_KEY, JSON.stringify(RECENT_COLORS)); } catch {}
    }
    void choose(pickKey, c);
  };
  async function choose(key, value) {
    const previous = style[key];
    style[key] = value; paint();
    if (sel && !await run('annot.style', { ...base(), xref: sel.xref, [key]: value })) {
      style[key] = previous; paint();
    }
  }
  $('shape-menu-toggle').onclick = () => openPop($('shape-menu-toggle'), SHAPES.map(([k, name, svg]) => item(name, svg, k === mode, () => setMode(k))));
  $('shape-sketch').onclick = () => setMode('ink');
  $('shape-text').onclick = () => setMode('text');
  $('shape-border').onclick = () => { pickKey = 'color'; openPop($('shape-border'), colourItems('color', false)); };
  $('shape-fill').onclick = () => { pickKey = 'fill'; openPop($('shape-fill'), colourItems('fill', true)); };
  $('shape-width').onclick = () => openPop($('shape-width'), WIDTHS.map(([w, name]) =>
    item(name, icon(`<path d="M3 10h14" stroke-width="${Math.min(w, 8)}"/>`), w === style.width, () => void choose('width', w))));
  pop.onkeydown = ev => {
    if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); return closePop(true); }
    const items = [...pop.querySelectorAll('button')], at = items.indexOf(document.activeElement);
    const step = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 }[ev.key];
    if (!step && ev.key !== 'Home' && ev.key !== 'End') return;
    ev.preventDefault(); ev.stopPropagation();
    items[ev.key === 'Home' ? 0 : ev.key === 'End' ? items.length - 1 : (at + step + items.length) % items.length].focus();
  };
  document.addEventListener('pointerdown', ev => { if (!pop.hidden && !pop.contains(ev.target) && !opener?.contains(ev.target)) closePop(); }, true);
  window.addEventListener('resize', () => closePop());

  // ---- sending a change ----
  const base = () => ({ doc: S.doc.doc, expected_revision: S.revision });
  async function run(op, body) {
    const why = undoBlocked(); if (why) { toast(`Not now: ${why}.`, 'warn'); return null; }
    if (busy) return null;
    busy = true; paint();
    try {
      return await mutate(op, body, result => result.reason || 'Shape updated.');
    } finally { busy = false; paint(); }
  }
  async function draw(shape, geo, page, contents = '') {
    const body = { ...base(), page: page.index, geo: page.geo, shape, contents, color: style.color, width: style.width, ...geo };
    if (style.fill && FILLABLE.includes(shape)) body.fill = style.fill;
    const result = await run('annot.draw', body);
    if (result) { mode = null; document.getElementById('pages')?.classList.remove('boxing'); paint(); if (result.annotation?.xref) await select(page.index, result.annotation.xref); }
    return result;
  }

  // ---- drawing on the page ----
  const NS = 'http://www.w3.org/2000/svg';
  function previewOn(page) {
    const svg = document.createElementNS(NS, 'svg'); svg.setAttribute('class', 'shape-preview'); svg.setAttribute('viewBox', `0 0 ${page.width} ${page.height}`); svg.setAttribute('preserveAspectRatio', 'none');
    const el = document.createElementNS(NS, 'path'); el.setAttribute('stroke', rgb(style.color)); el.setAttribute('stroke-width', style.width); el.setAttribute('stroke-linejoin', 'round'); el.setAttribute('stroke-linecap', 'round');
    el.setAttribute('fill', style.fill && FILLABLE.includes(mode) ? rgb(style.fill) : 'none'); svg.append(el);
    document.getElementById(`page-${page.index}`)?.append(svg); return { svg, el };
  }
  function shapePath(shape, pts) {
    const a = pts[0], b = pts.at(-1), x0 = Math.min(a.x, b.x), y0 = Math.min(a.y, b.y), x1 = Math.max(a.x, b.x), y1 = Math.max(a.y, b.y);
    if (shape === 'ink') return 'M' + pts.map(p => `${p.x} ${p.y}`).join('L');
    if (shape === 'line') return `M${a.x} ${a.y}L${b.x} ${b.y}`;
    if (shape === 'arrow') {
      const t = Math.atan2(b.y - a.y, b.x - a.x), h = 8 + style.width * 2, q = s => `L${b.x - h * Math.cos(t + s)} ${b.y - h * Math.sin(t + s)}`;
      return `M${a.x} ${a.y}L${b.x} ${b.y}${q(.45)}M${b.x} ${b.y}${q(-.45)}`;
    }
    if (shape === 'ellipse') { const rx = (x1 - x0) / 2, ry = (y1 - y0) / 2; return `M${x0} ${y0 + ry}a${rx} ${ry} 0 1 0 ${2 * rx} 0a${rx} ${ry} 0 1 0 ${-2 * rx} 0`; }
    return `M${x0} ${y0}H${x1}V${y1}H${x0}Z`;
  }
  document.addEventListener('pointerdown', ev => {
    if (!mode || busy || text || ev.button !== 0 || !S.doc || !ev.target.closest?.('#stage') || ev.target.closest('#editor')) return;
    const point = pagePoint(ev); if (!point || undoBlocked()) return;
    ev.stopImmediatePropagation(); ev.preventDefault(); swallow = true;
    const page = S.doc.pages.find(p => p.index === point.index), shape = mode;
    gesture = { id: ev.pointerId, page, shape, points: [point], ...previewOn(page) };
    gesture.el.setAttribute('d', shapePath(shape, [point, point]));
  }, true);
  document.addEventListener('pointermove', ev => {
    if (!gesture || ev.pointerId !== gesture.id) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    const point = pagePoint(ev, gesture.page.index); if (!point) return;
    const last = gesture.points.at(-1);
    if (gesture.shape === 'ink') { if (Math.hypot(point.x - last.x, point.y - last.y) < .5) return; if (gesture.points.length >= 9000) return; gesture.points.push(point); }
    else gesture.points[1] = point;
    gesture.el.setAttribute('d', shapePath(gesture.shape, gesture.points.length > 1 ? gesture.points : [point, point]));
  }, true);
  document.addEventListener('pointerup', ev => {
    if (swallow) setTimeout(() => { swallow = false; }, 0);
    if (!gesture || ev.pointerId !== gesture.id) return;
    ev.stopImmediatePropagation(); ev.preventDefault();
    const g = gesture; gesture = null; g.svg.remove();
    const point = pagePoint(ev, g.page.index); if (!point) return;
    if (g.shape === 'ink') g.points.push(point); else g.points[1] = point;
    let geo; try { geo = geometry(g.shape, g.points, g.page); } catch (error) { return toast(error.message, 'warn'); }
    if (TEXTUAL.includes(g.shape)) openText(g.shape, geo, g.page); else void draw(g.shape, geo, g.page);
  }, true);
  document.addEventListener('pointercancel', ev => { if (gesture?.id === ev.pointerId) { gesture.svg.remove(); gesture = null; swallow = false; } }, true);
  document.addEventListener('click', ev => { if (swallow) { swallow = false; ev.stopImmediatePropagation(); ev.preventDefault(); } }, true);

  // ---- typing into a text box or callout, where it will sit ----
  function closeText() { const draft = text; text = null; draft?.ta.remove(); }
  function openText(shape, geo, page) {
    const wrap = document.getElementById(`page-${page.index}`); if (!wrap) return;
    const ta = document.createElement('textarea'); ta.className = 'shape-text'; ta.maxLength = 4000; ta.spellcheck = true;
    ta.setAttribute('aria-label', shape === 'callout' ? 'Callout text' : 'Text box text');
    const [x0, y0, x1, y1] = geo.rect;
    Object.assign(ta.style, { left: `${x0 / page.width * 100}%`, top: `${y0 / page.height * 100}%`, width: `${(x1 - x0) / page.width * 100}%`, height: `${(y1 - y0) / page.height * 100}%`,
      fontSize: `${12 * 96 / 72 * S.zoom}px`, borderColor: rgb(style.color), borderWidth: `${style.width}px` });
    text = { ta, shape, geo, page, doc: S.doc.doc, revision: S.revision, sending: false };
    const commit = async () => {
      const t = text; if (!t || t !== text || t.sending) return;
      const value = ta.value.trim();
      if (!value || t.doc !== S.doc?.doc || t.revision !== S.revision) { if (value) toast('The page changed; the text was not placed.', 'warn'); return closeText(); }
      t.sending = true; const result = await draw(t.shape, t.geo, t.page, value); t.sending = false;
      if (result) closeText(); // a refusal keeps the text (the toast says why) so it can be fixed
    };
    ta.onkeydown = ev => {
      ev.stopPropagation();
      if (ev.key === 'Escape') { ev.preventDefault(); closeText(); setMode(null); }
      else if (ev.key === 'Enter' && (ev.metaKey || ev.ctrlKey)) { ev.preventDefault(); void commit(); }
    };
    ta.onpointerdown = ev => ev.stopPropagation();
    ta.onblur = () => void commit();
    wrap.append(ta); ta.focus();
  }

  // ---- selecting what is already on the page, then moving, resizing, restyling or deleting it ----
  async function annotsOf(index) {
    const doc = S.doc.doc, revision = S.revision;
    if (cache?.doc === doc && cache.revision === revision && cache.page === index) return cache.annots;
    const data = await api('list_annotations', { pages: [index] });
    if (S.doc?.doc !== doc || S.revision !== revision || data.doc !== doc || data.truncated) return [];
    cache = { doc, revision, page: index, annots: data.annots ?? [] }; return cache.annots;
  }
  function unselect() { if (!sel) return; sel.box?.remove(); sel = null; paint(); }
  async function select(index, xref, at) {
    const annots = await annotsOf(index), a = xref ? annots.find(x => x.xref === xref) : hit(annots, index, at);
    if (PDFUI.workspace?.() !== 'annotate' || mode) return unselect();
    if (!a || !SELECTABLE.includes(a.kind)) return unselect();
    sel?.box?.remove(); clearSelection();
    sel = { xref: a.xref, page: index, kind: a.kind, rect: a.edit_rect ?? a.rect };
    if (a.color?.length === 3) style.color = a.color;
    if (a.fill === null || a.fill?.length === 3) style.fill = a.fill;
    if (Number.isFinite(a.width)) style.width = a.width;
    showSel(); paint();
  }
  function placeBox(box, rect, page) {
    Object.assign(box.style, { left: `${rect[0] / page.width * 100}%`, top: `${rect[1] / page.height * 100}%`, width: `${(rect[2] - rect[0]) / page.width * 100}%`, height: `${(rect[3] - rect[1]) / page.height * 100}%` });
  }
  function showSel() {
    sel.box?.remove();
    const wrap = document.getElementById(`page-${sel.page}`), page = S.doc?.pages[sel.page]; if (!wrap || !page) return;
    const box = document.createElement('div'); box.className = 'shape-sel'; box.tabIndex = 0; box.setAttribute('role', 'group');
    box.setAttribute('aria-label', 'Selected shape. Delete removes it, Escape deselects.');
    box.innerHTML = ['nw', 'ne', 'sw', 'se'].map(h => `<span class="shape-h" data-h="${h}"></span>`).join('');
    placeBox(box, sel.rect, page); wrap.append(box); sel.box = box;
    let drag = null;
    box.onpointerdown = ev => {
      if (ev.button !== 0 || busy || mode) return;
      ev.stopPropagation(); ev.preventDefault(); box.focus({ preventScroll: true });
      const from = pagePoint(ev, sel.page); box.setPointerCapture(ev.pointerId);
      drag = { h: ev.target.dataset.h || '', from, rect: [...sel.rect], now: [...sel.rect] };
    };
    box.onpointermove = ev => {
      if (!drag) return;
      const p = pagePoint(ev, sel.page);
      drag.now = dragged(drag.rect, drag.h, p.x, p.y, p.x - drag.from.x, p.y - drag.from.y, page); placeBox(box, drag.now, page);
    };
    box.onpointerup = async ev => {
      if (!drag) return; const d = drag; drag = null; ev.stopPropagation();
      const [dx, dy] = [d.now[0] - d.rect[0], d.now[1] - d.rect[1]], resized = d.h && d.now.some((v, i) => Math.abs(v - d.rect[i]) >= .5);
      if (!resized && Math.hypot(dx, dy) < .5) return placeBox(box, sel.rect, page);
      const result = await run(d.h ? 'annot.resize' : 'annot.move', { ...base(), xref: sel.xref, ...(d.h ? { rect: d.now.map(round) } : { delta: [round(dx), round(dy)] }) });
      if (!result && sel) placeBox(sel.box, sel.rect, page);
    };
    box.onpointercancel = () => { drag = null; placeBox(box, sel.rect, page); };
    box.onclick = ev => ev.stopPropagation();
  }
  // After any change, undo and redo included: find the shape again where it now is, or let it go.
  async function reselect() {
    if (!sel) return; const keep = sel;
    try { cache = null; await select(keep.page, keep.xref); } catch { unselect(); }
  }
  let down = null;
  document.addEventListener('pointerdown', ev => { down = ev.button === 0 ? { x: ev.clientX, y: ev.clientY } : null; }, true);
  document.addEventListener('pointerup', ev => {
    const d = down; down = null;
    if (!d || !S.doc || busy || PDFUI.workspace?.() !== 'annotate' || document.getElementById('pages')?.classList.contains('boxing')
      || Math.hypot(ev.clientX - d.x, ev.clientY - d.y) > 4 || !ev.target.closest?.('#stage') || ev.target.closest('.shape-sel,.shape-text,#editor')) return;
    const point = pagePoint(ev); if (!point) return unselect();
    select(point.index, 0, point).catch(() => unselect());
  }, true);
  document.addEventListener('keydown', ev => {
    if (ev.target.closest?.('input,textarea,select,dialog,[contenteditable]')) return;
    if (ev.key === 'Escape') {
      if (gesture) { gesture.svg.remove(); gesture = null; swallow = false; }
      if (mode) setMode(null); else if (sel) unselect(); else return;
      ev.stopPropagation(); return;
    }
    if (sel && (ev.key === 'Delete' || ev.key === 'Backspace') && !busy) {
      ev.preventDefault(); ev.stopImmediatePropagation();
      void mutate('annot.delete', { xref: sel.xref, doc: S.doc.doc }, () => 'Shape deleted.');
    }
  }, true);

  const revised = PDFUI.revisionChanged; PDFUI.revisionChanged = function (...rest) { revised?.apply(this, rest); cache = null; void reselect(); };
  const changed = PDFUI.documentChanged; PDFUI.documentChanged = function (...rest) { changed?.apply(this, rest); cache = null; sel = null; closeText(); paint(); };
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function (next, ...rest) { leaving?.call(this, next, ...rest); if (next !== 'annotate') { closePop(); if (!text?.ta.value.trim()) closeText(); unselect(); if (mode) setMode(null); } };
  paint();
  request('get_capabilities', {}).then(c => { caps = new Set(c.edit_kinds ?? []); paint(); }, () => {});
})();

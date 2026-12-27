/* Form authoring in the Edit workspace: the Add field tool, the Field settings section of the field popover, moving and resizing a field,
 * tab order, delete, and "Make a completed copy". This file loads before objects.js, which calls dfvFormAuthor(api) with its helpers.
 * Engine calls (each with doc and layout from list_form_fields): form.create, form.update, form.bulk, form.duplicate, form.delete, form.tab_order, form.flatten.
 * Rectangles are sent as `box` in displayed page points (y down), the same space list_form_fields returns; the engine converts them. */
(() => {
  if (typeof document === 'undefined') return;
  const TYPES = [['text', 'Text'], ['multiline', 'Multi-line text'], ['date', 'Date'], ['checkbox', 'Checkbox'], ['radio', 'Radio'], ['combo', 'Dropdown'], ['list', 'List'], ['button', 'Button']];
  const SIZE = { text: [120, 20], multiline: [160, 60], date: [90, 20], checkbox: [14, 14], radio: [14, 14], combo: [120, 20], list: [120, 60], button: [80, 24] }; // a click's default size, pt
  const FORMATS = [['No format', null], ['Number, 2 decimals', { type: 'number', decimals: 2 }], ['Whole number', { type: 'number', decimals: 0 }],
    ['Percent, 2 decimals', { type: 'percent', decimals: 2 }], ['Percent, whole', { type: 'percent', decimals: 0 }],
    ['Date m/d/yy', { type: 'date', pattern: 'm/d/yy' }], ['Date mm/dd/yy', { type: 'date', pattern: 'mm/dd/yy' }], ['Date d-mmm-yy', { type: 'date', pattern: 'd-mmm-yy' }],
    ['Date yy-mm-dd', { type: 'date', pattern: 'yy-mm-dd' }], ['Date mmm d, yyyy', { type: 'date', pattern: 'mmm d, yyyy' }], ['Time HH:MM', { type: 'time', pattern: 'HH:MM' }]];
  const CALC = [['sum', 'Sum'], ['product', 'Product'], ['average', 'Average'], ['min', 'Smallest'], ['max', 'Largest']];
  const HANDLES = ['nw', 'ne', 'sw', 'se'].map(h => `<span class="shape-h" data-h="${h}"></span>`).join('');
  let api = null, mode = null, drag = null, eat = false, menu = null, tool = null, outlined = null, lastRadio = null;
  const pageOf = i => S.doc.pages[i];
  const norm = r => [Math.min(r[0], r[2]), Math.min(r[1], r[3]), Math.max(r[0], r[2]), Math.max(r[1], r[3])];
  const make = (...a) => api.make(...a);

  const rounded = r => r.map(v => Math.round(v * 100) / 100);

  // ---- the Add field tool: a type menu, then one drag on the page (a plain click gets a default size) ----
  function closeMenu(focus = false) { menu?.remove(); menu = null; tool?.setAttribute('aria-expanded', 'false'); if (focus) tool?.focus(); }
  function disarm() { mode = null; drag?.ghost.remove(); drag = null; tool?.setAttribute('aria-pressed', 'false'); }
  function openMenu() {
    if (api.busy() || !S.doc) return;
    const r = tool.getBoundingClientRect();
    menu = make('div', 'field-menu'); menu.setAttribute('role', 'menu'); menu.setAttribute('aria-label', 'Field type');
    Object.assign(menu.style, { left: `${r.left}px`, top: `${r.bottom + 2}px` });
    for (const [type, label] of TYPES) { const b = make('button', '', { type: 'button', textContent: label }); b.setAttribute('role', 'menuitem'); b.onclick = () => void choose(type, label); menu.append(b); }
    menu.onkeydown = ev => {
      const items = [...menu.children], at = items.indexOf(document.activeElement), step = { ArrowDown: 1, ArrowUp: -1 }[ev.key];
      if (step) { ev.preventDefault(); items[(at + step + items.length) % items.length].focus(); }
      else if (ev.key === 'Escape') { ev.preventDefault(); ev.stopPropagation(); closeMenu(true); }
      else if (ev.key === 'Tab') closeMenu();
    };
    document.body.append(menu); tool.setAttribute('aria-expanded', 'true'); menu.firstElementChild.focus();
  }
  async function choose(type, label) {
    closeMenu();
    if (api.busy() || !S.doc || (editorOpen() && !await requestEditorTransition('insert'))) return tool.focus();
    api.reset(); mode = type; tool.setAttribute('aria-pressed', 'true');
    toast(`Drag a box on the page for the ${label.toLowerCase()} field. Escape cancels.`, 'ok');
  }
  // Registered at load, ahead of objects.js, so an armed drag never reaches its select / form-popover handlers.
  document.addEventListener('pointerdown', ev => {
    if (menu && !menu.contains(ev.target) && ev.target !== tool) closeMenu();
    if (!mode || ev.button !== 0 || !ev.target.closest?.('#stage') || api.busy()) return;
    const at = pagePoint(ev), wrap = at && document.getElementById(`page-${at.index}`);
    if (!wrap) return;
    ev.preventDefault(); ev.stopImmediatePropagation();
    const p = pagePoint(ev, at.index), ghost = make('div', 'obj-ghost'); wrap.append(ghost);
    drag = { p, ghost, rect: null };
  }, true);
  document.addEventListener('pointermove', ev => {
    if (!drag) return;
    const q = pagePoint(ev, drag.p.index); drag.rect = norm([drag.p.x, drag.p.y, q.x, q.y]); api.place(drag.ghost, drag.rect, pageOf(drag.p.index));
  }, true);
  document.addEventListener('pointerup', ev => {
    if (!drag || ev.button !== 0) return;
    const d = drag, type = mode, pg = pageOf(d.p.index); disarm(); eat = true; setTimeout(() => { eat = false; }, 100);
    let [x0, y0, x1, y1] = d.rect ?? [d.p.x, d.p.y, d.p.x, d.p.y];
    if (x1 - x0 < 6 || y1 - y0 < 6) { // a click, not a drag
      const [w, h] = SIZE[type]; x0 = Math.max(0, Math.min(pg.width - w, d.p.x)); y0 = Math.max(0, Math.min(pg.height - h, d.p.y)); x1 = x0 + w; y1 = y0 + h;
    }
    void create(type, d.p.index, [x0, y0, x1, y1]);
  }, true);
  document.addEventListener('pointercancel', () => { if (drag) { drag.ghost.remove(); drag = null; } }, true);
  document.addEventListener('click', ev => { if (eat) { ev.preventDefault(); ev.stopImmediatePropagation(); } }, true);
  document.addEventListener('keydown', ev => {
    if (ev.key === 'Escape' && mode && !ev.target.closest?.('input,textarea,select,dialog')) { ev.stopImmediatePropagation(); ev.preventDefault(); disarm(); }
  }, true);

  // The settings form.bulk accepts for several fields at once.
  const SHARED = new Set(['required', 'read_only', 'tooltip', 'font', 'font_size', 'text_color', 'border_color', 'fill_color', 'border_width', 'align', 'check_style']);
  async function create(type, index, d) {
    const now = await api.loadForms();
    if (!now || !S.doc) return;
    const cmd = { expected_revision: now.revision, page: index, box: rounded(d), type, doc: now.doc, layout: now.layout };
    if (type === 'combo' || type === 'list') cmd.options = ['Option 1', 'Option 2'];
    if (type === 'button') cmd.caption = 'Button';
    if (type === 'radio') { // buttons join the last radio group opened or made; the first one starts a group
      const g = lastRadio?.doc === now.doc ? now.fields.find(f => f.name === lastRadio.name && f.kind === 'radio') : undefined;
      let n = g ? g.widgets.length + 1 : 1;
      while (g?.widgets.some(w => w.export === `Choice${n}` || w.on_state === `Choice${n}`)) n++;
      cmd.export = `Choice${n}`;
      if (g) cmd.group = g.name; else { let n = 1; while (now.fields.some(f => f.name === `Radio group ${n}`)) n++; cmd.name = `Radio group ${n}`; }
    }
    const r = await api.change('form.create', cmd, 'Field added.');
    if (!r) return;
    const after = await api.loadForms(), f = after?.fields.find(x => x.name === r.name) ?? after?.fields.find(x => !now.fields.some(o => o.name === x.name));
    const i = f ? (type === 'radio' ? f.widgets.length - 1 : 0) : -1, w = f?.widgets[i];
    if (!w?.box) return;
    if (type === 'radio') lastRadio = { doc: after.doc, name: f.name };
    await api.openField({ name: f.name, i, r: w.box }, index);
  }
  async function reopen(name, i, index) {
    const now = await api.loadForms(), f = now?.fields.find(x => x.name === name), b = f?.widgets[i]?.box;
    if (b) await api.openField({ name, i, r: b }, index); else api.closeForm();
  }
  async function update(ctx, props, done) {
    const { f, now } = ctx;
    return api.change('form.update', { expected_revision: now.revision, name: f.name, props, doc: now.doc, layout: now.layout }, done);
  }

  // ---- the field popover: Field settings, the widget outline, and the footer action ----
  function outline(ctx) {
    const { hit, index } = ctx, pg = pageOf(index), box = make('div', 'shape-sel form-sel', { tabIndex: 0, innerHTML: HANDLES });
    box.setAttribute('role', 'group'); box.setAttribute('aria-label', 'Field outline. Drag it to move the field, or a corner to resize it.');
    api.place(box, hit.r, pg); ctx.wrap.append(box); outlined = box;
    api.dragger(box, () => hit.r, [0, 0, pg.width, pg.height], false, async rect => {
      await update(ctx, { box: rounded(rect), widget: hit.i }, 'Field moved.');
      await reopen(ctx.f.name, hit.i, index); // back on its new place, or where it was if the engine refused
    }, () => index);
  }

  function settings(ctx) {
    const { f, now, hit, index, short } = ctx, textual = f.kind === 'text' || f.kind === 'combo', choice = f.kind === 'combo' || f.kind === 'list';
    const det = make('details', 'form-settings'), parts = [], dirty = new Set(), touch = k => dirty.add(k);
    det.append(make('summary', '', { textContent: 'Field settings' }));
    const row = (text, control) => { const l = make('label', 'form-row'); l.append(make('span', '', { textContent: text }), control); return l; };
    const input = (v, hint = '') => make('input', '', { type: 'text', value: v ?? '', placeholder: hint });
    const select = (items, first = 'Leave as is') => { const s = make('select'); s.append(new Option(first, '')); items.forEach(([v, t]) => s.append(new Option(t, v))); return s; };
    const add = (key, node, read) => { parts.push([key, read]); for (const t of ['input', 'change']) node.addEventListener(t, () => touch(key)); det.append(node); };
    const check = (key, text, on) => { const l = make('label', 'form-check'), c = make('input', '', { type: 'checkbox', checked: !!on }); l.append(c, ` ${text}`); add(key, l, () => c.checked); };

    if (!f.name.includes('.')) { const i = input(f.name); i.setAttribute('aria-label', 'Field name'); add('name', row('Name', i), () => i.value.trim()); }
    const properties = f.properties ?? {};
    if (properties.unsupported_actions) det.append(make('p', 'form-note', { textContent: 'This field contains unsupported actions. Form changes are disabled.' }));
    const dependants = now.fields.filter(g => g.properties?.calculate?.fields?.some(n => f.name === n || f.name.startsWith(n + '.')));
    if (dependants.length) det.append(make('p', 'form-note', { textContent: 'Used in calculations for ' + dependants.map(g => g.name).join(', ') }));
    const tip = input(properties.tooltip, 'Shown when the pointer rests on the field'); add('tooltip', row('Tooltip', tip), () => tip.value);
    check('required', 'Required', f.required); check('read_only', 'Read-only', f.read_only);
    if (textual || choice) { const d = input(f.defaults?.[0]); add('default', row('Default value', d), () => d.value === '' ? null : d.value); }

    if (choice) { // [export, display] pairs; renaming a row that has no separate export renames both
      const set = make('fieldset', 'form-choices'), list = make('div'), rows = (f.options ?? []).map(o => Array.isArray(o) ? [...o] : [o, o]);
      const more = api.named(make('button', '', { type: 'button', textContent: 'Add choice' }), 'Add a choice');
      set.append(make('legend', '', { textContent: 'Choices' }), list, more);
      const draw = () => {
        list.replaceChildren();
        rows.forEach((o, i) => {
          const line = make('div', 'form-choice'), inp = input(o[1]), del = api.named(make('button', '', { type: 'button', textContent: 'Remove' }), `Remove choice ${i + 1}`);
          inp.setAttribute('aria-label', `Display text for choice ${i + 1}`); inp.title = 'Display text';
          del.onclick = () => { rows.splice(i, 1); touch('options'); draw(); (list.children[Math.min(i, rows.length - 1)]?.querySelector('input') ?? more).focus(); };
          const exp = input(o[0]); exp.setAttribute('aria-label', `Export value ${i + 1}`); exp.title = 'Export value';
          exp.oninput = () => { o[0] = exp.value; touch('options'); };
          inp.oninput = () => { if (o[0] === o[1]) exp.value = o[0] = inp.value; o[1] = inp.value; touch('options'); };
          line.append(inp, exp, del); list.append(line);
        });
      };
      more.onclick = () => { let n = rows.length + 1; while (rows.some(o => o[0] === `Option ${n}`)) n++; rows.push([`Option ${n}`, `Option ${n}`]); touch('options'); draw(); list.lastElementChild.querySelector('input').focus(); };
      draw(); parts.push(['options', () => rows.map(([e, d]) => e === d ? e : [e, d])]); det.append(set);
    } else if (f.kind === 'radio') {
      const group = make('fieldset', 'form-choices');
      group.append(make('legend', '', { textContent: 'Radio choices' }));
      const inputs = f.widgets.map((w, i) => { const v = input(w.export); group.append(row(`Export for choice ${i+1}`, v)); return v; });
      add('radio_exports', group, () => inputs.map(v => v.value.trim()));
      det.append(make('div', 'form-note', { textContent: 'Choose Add field, then Radio to add a button to this group.' }));
    }

    if (textual) {
      const fmt = select(FORMATS.map(([t], i) => [String(i), t])); fmt.setAttribute('aria-label', 'Format');
      if (f.properties) {
        const rule = properties.format;
        const preset = FORMATS.findIndex(([,v]) => !rule ? v === null : v?.type === rule.type && v.decimals === rule.decimals && v.pattern === rule.pattern && !rule.currency && !rule.separator && !rule.negative);
        if (preset >= 0) fmt.value = String(preset);
        else { fmt.options[0].text = 'Current ' + Object.values(rule).filter(v => v !== '').join(' '); }
      }
      add('format', row('Format', fmt), () => fmt.value === '' ? undefined : FORMATS[+fmt.value][1]);
      const lo = input(properties.validate?.min, 'Smallest'), hi = input(properties.validate?.max, 'Largest'), range = make('div', 'form-range');
      lo.setAttribute('aria-label', 'Smallest allowed value'); hi.setAttribute('aria-label', 'Largest allowed value'); range.append(lo, hi);
      add('validate', row('Allowed values', range), () => {
        const v = [lo.value.trim(), hi.value.trim()]; if (!v[0] && !v[1]) return null;
        const n = v.map(s => s === '' ? undefined : Number(s));
        if (n.some(x => x !== undefined && !Number.isFinite(x))) throw new Error('Enter the smallest and largest values as numbers.');
        return { ...n[0] !== undefined && { min: n[0] }, ...n[1] !== undefined && { max: n[1] } };
      });
      const op = select([['none', 'Not calculated'], ...CALC.map(([v, t]) => [v, `${t} of the fields chosen below`])]), others = make('select', '', { multiple: true, size: 4 });
      const names = now.fields.filter(x => x.name !== f.name && (x.kind === 'text' || x.kind === 'combo'));
      names.forEach(x => others.append(new Option(x.name.split('.').pop(), x.name))); others.disabled = !names.length;
      op.setAttribute('aria-label', 'Calculate as'); others.setAttribute('aria-label', 'Fields to calculate from');
      if (f.properties) {
        const rule = properties.calculate;
        if (rule?.op === 'notation') op.options[0].text = 'Field notation';
        else op.value = rule?.op ?? 'none';
        for (const n of rule?.fields ?? []) {
          let option = [...others.options].find(o => o.value === n);
          if (!option) { option = new Option(n,n); others.append(option); }
          option.selected = true;
        }
      }
      const calc = make('div'); calc.append(row('Calculate as', op), others);
      add('calculate', calc, () => {
        if (!op.value) return undefined;
        if (op.value === 'none') return null;
        const fields = [...others.selectedOptions].map(o => o.value);
        if (!fields.length) throw new Error('Choose at least one field to calculate from.');
        return { op: op.value, fields };
      });
    }
    if (textual || f.kind === 'list' || f.kind === 'button') { // font, size and the viewer's quick text colours
      const font = select([['helvetica', 'Helvetica'], ['times', 'Times'], ['courier', 'Courier']]), size = select([[0, 'Automatic'], ...[8, 9, 10, 11, 12, 14, 18, 24].map(n => [n, `${n} pt`])]);
      font.setAttribute('aria-label', 'Font'); size.setAttribute('aria-label', 'Font size');
      if (properties.font) font.value = properties.font === 'times roman' ? 'times' : properties.font;
      if (Number.isFinite(properties.font_size)) {
        if (![...size.options].some(o => o.value === String(properties.font_size))) size.append(new Option(`${properties.font_size} pt`, String(properties.font_size)));
        size.value = String(properties.font_size);
      }
      add('font', row('Font', font), () => font.value || undefined); add('font_size', row('Size', size), () => size.value === '' ? undefined : Number(size.value));
      const sw = make('div', 'form-swatches'); let colour;
      sw.setAttribute('role', 'group'); sw.setAttribute('aria-label', 'Text colour');
      for (const [c, name] of typeof TEXT_COLORS === 'undefined' ? [] : TEXT_COLORS) {
        const b = api.named(make('button', 'form-swatch', { type: 'button' }), `Text colour ${name}`); b.style.background = `rgb(${c.map(v => Math.round(v * 255))})`; b.setAttribute('aria-pressed', String(c.every((v,i) => Math.abs(v - properties.text_color?.[i]) < 0.001)));
        b.onclick = () => { colour = c; touch('text_color'); sw.querySelectorAll('button').forEach(x => x.setAttribute('aria-pressed', String(x === b))); };
        sw.append(b);
      }
      parts.push(['text_color', () => colour]); det.append(row('Text colour', sw));
    }

    const bar = make('div', 'form-actions'), btn = (text, tip, fn, cls = '') => { const b = api.named(make('button', cls, { type: 'button', textContent: text }), tip); b.onclick = fn; return b; };
    const peers = make('select', '', { multiple: true, size: 3 });
    const align = select([['left','Left edges'],['right','Right edges'],['top','Top edges'],['bottom','Bottom edges']], 'Keep positions');
    if (api.caps.has('form.bulk')) {
      for (const g of now.fields.filter(g => g.kind === f.kind && g.name !== f.name)) peers.append(new Option(g.name, g.name));
      if (peers.options.length) {
        det.append(row('Also apply to', peers), row('Align to this field', align));
      }
    }
    const base = () => ({ expected_revision: now.revision, name: f.name, doc: now.doc, layout: now.layout });
    const apply = async () => {
      const props = {};
      try { for (const [k, read] of parts) if (dirty.has(k)) { const v = read(); if (v !== undefined) props[k] = v; } } catch (e) { return toast(e.message, 'warn'); }
      const others = [...peers.selectedOptions].map(o => o.value);
      if (others.length) {
        if (!Object.keys(props).length && !align.value) return toast('Choose a setting or alignment.', 'warn');
        if (Object.keys(props).some(k => !SHARED.has(k))) return toast('Name, choices, default value, format, range and calculation belong to one field. Clear “Also apply to” to change them.', 'warn');
        const { name, ...shared } = base();
        if (await api.change('form.bulk', { ...shared, names: [name, ...others], props, ...(align.value && { alignment: align.value }) }, 'Fields updated.')) await reopen(f.name, hit.i, index);
        return;
      }
      if (!Object.keys(props).length) return toast('Nothing to change.', 'warn');
      if (props.options?.some(o => !(Array.isArray(o) ? o[0] : o)) || props.options?.length === 0) return toast('A choice list needs at least one choice, and each choice needs a name.', 'warn');
      if (await update(ctx, props, 'Field updated.')) await reopen(props.name ?? f.name, hit.i, index);
    };
    det.append(bar); bar.append(btn('Apply settings', 'Apply the changed settings to this field', apply, 'primary'));
    if (api.caps.has('form.duplicate')) bar.append(btn('Duplicate', 'Duplicate this field with an independent name and value', async () => {
      const r = await api.change('form.duplicate', base(), 'Field duplicated.');
      if (r?.name) await reopen(r.name, hit.i, index);
    }));
    if (api.caps.has('form.tab_order')) {
      const order = select([['annotations','Annotation order'],['row','By row'],['column','By column'],['structure','By structure']]);
      order.value = ctx.w.tab_order ?? '';
      det.append(row('Page tab order', order));
      order.onchange = async () => {
        if (order.value && await api.change('form.tab_order', { expected_revision: now.revision, doc: now.doc, layout: now.layout, pages:[index], order:order.value }, 'Page tab order changed.')) await reopen(f.name,hit.i,index);
      };
      det.append(make('div', 'form-note', {textContent:`Tab position on this page: ${ctx.w.tab + 1}`}));

      const tab = earlier => async () => { if (await api.change('form.tab_order', { ...base(), pages: [index], earlier }, `Moved ${earlier ? 'earlier' : 'later'} in the tab order.`)) api.closeForm(true); };
      bar.append(btn('Earlier', `Move ${short} one place earlier in the tab order`, tab(true)), btn('Later', `Move ${short} one place later in the tab order`, tab(false)));
    }
    if (api.caps.has('form.delete')) bar.append(btn('Delete field', `Delete the field ${short}`, async () => {
      if (await dfvConfirm('Delete', `Delete the field "${short}" from the form?`) && await api.change('form.delete', base(), 'Field deleted.')) api.closeForm(true);
    }));
    det.onkeydown = ev => { if (ev.key === 'Enter' && ev.target.type === 'text') { ev.preventDefault(); void apply(); } };
    return det;
  }

  globalThis.dfvFormAuthor = a => {
    api = a;
    const group = make('div', 'tgroup', { id: 'field-tools' });
    tool = api.named(make('button', 'tbtn wide', { type: 'button', textContent: 'Add field' }), 'Add a form field: choose its type, then drag a box on the page');
    tool.setAttribute('aria-haspopup', 'menu'); tool.setAttribute('aria-expanded', 'false'); tool.setAttribute('aria-pressed', 'false');
    tool.onclick = () => mode ? disarm() : menu ? closeMenu() : openMenu();
    group.append(tool); document.getElementById('workspace-parking').append(group); PDFUI.addTool(group.id, 'edit');
    const left = PDFUI.workspaceChanged, changed = PDFUI.documentChanged;
    PDFUI.workspaceChanged = function (next, ...rest) { left?.call(this, next, ...rest); if (next !== 'edit') { disarm(); closeMenu(); } };
    PDFUI.documentChanged = function (...rest) { changed?.apply(this, rest); disarm(); closeMenu(); };
    return {
      mount(ctx) {
        if (ctx.f.kind === 'radio') lastRadio = { doc: ctx.now.doc, name: ctx.f.name };
        if (api.caps.has('form.update')) { ctx.actions.before(settings(ctx)); outline(ctx); }
        if (api.caps.has('form.flatten')) {
          const b = api.named(make('button', '', { type: 'button', textContent: 'Make a completed copy' }), 'Turn every field in the document into fixed page content. You can undo this.');
          b.onclick = async () => {
            if (!await dfvConfirm('Make copy', 'Every field in this document becomes fixed page content and can no longer be filled or changed. You can undo this with Undo.')) return;
            if (await api.change('form.flatten', { expected_revision: ctx.now.revision, doc: ctx.now.doc, layout: ctx.now.layout }, 'The fields are now part of the page.')) api.closeForm(true);
          };
          ctx.actions.lastElementChild.before(b);
        }
      },
      closed() { outlined?.remove(); outlined = null; },
    };
  };
})();

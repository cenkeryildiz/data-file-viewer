/* Native text edits in the fixed Edit toolbar. */
(() => {
  const request = globalThis.dfvRequest;
  const styles = document.getElementById('stylegroup');
  if (!request || !styles || !globalThis.PDFUI) return;
  const center = ([left, top, right, bottom]) => ({ x: (left + right) / 2, y: (top + bottom) / 2 });
  const pointOf = c => center([c.x0, c.y0, c.x1, c.y1]);
  const label = (button, name) => {
    button.title = name;
    button.setAttribute('aria-label', name);
  };
  const advanced = document.createElement('span');
  advanced.className = 'tgroup';
  let formatting = false;
  async function format(key, value) {
    if (formatting || !SEL.range || !S.doc) return;
    const range = SEL.range, chars = SEL.chars, page = SEL.page;
    const doc = S.doc.doc, base = { expected_revision: S.revision, page, geo: chars.geo }; // doc is not a command field: the engine refuses it
    formatting = true;
    try {
      if (editorOpen() && !await requestEditorTransition('style')) return;
      const rects = selectionRects(chars, range);
      const at = pointOf(chars[range[0]]);
      const character = key === 'size' || key === 'underline';
      const probe = await ask('probe_text', { page, geo: base.geo, ...at, ...character && { rects } });
      if (SEL.range !== range || SEL.chars !== chars || S.doc?.doc !== doc || S.revision !== base.expected_revision) return;
      if (character) {
        const s = probe.char_style;
        if (!s || (key === 'size' && !Number.isFinite(s.size))) return toast('Select text with one font size.', 'warn');
        await mutate('text.style', { ...base, rects, [key]: key === 'size' ? s.size + value : !s.underline }, r => r.reason);
      } else {
        const p = probe.paragraph, box = p?.box;
        if (!box || rects.some(([x,y,r,b]) => x < box[0]-1 || y < box[1]-1 || r > box[2]+1 || b > box[3]+1))
          return toast('Select text within one editable paragraph.', 'warn');
        const format = key === 'align' ? { align: value } : { list: { kind: p.format?.list?.kind === value ? 'none' : value } };
        await mutate('text.reflow', { ...base, ...at, new_text: p.text, allow_growth: true, format }, r => r.reason);
      }
    } catch (e) { toast(e.message, 'err'); }
    finally { formatting = false; }
  }
  for (const [name, title, key, value] of [
    ['U','Underline','underline'], ['A−','Decrease size','size',-1], ['A+','Increase size','size',1],
    ['Left','Align left','align','left'], ['Centre','Align centre','align','center'], ['Right','Align right','align','right'],
    ['Justify','Justify','align','justify'], ['•','Bulleted list','list','bullet'], ['1.','Numbered list','list','number']
  ]) {
    const b = document.createElement('button');
    b.type = 'button'; b.className = 'tbtn'; b.textContent = name; label(b,title);
    b.onclick = () => format(key,value);
    advanced.append(b);
  }
  const insert = document.createElement('div');
  insert.id = 'native-text-tools'; insert.className = 'tgroup';
  insert.innerHTML = '<button type="button" class="tbtn wide" aria-pressed="false">Add text</button><span hidden><select aria-label="Font"></select> <input type="number" aria-label="Font size in points" min="4" max="200" value="12" style="width:4em"> <textarea rows="1" aria-label="Text to insert"></textarea> <button type="button">Apply</button> <button type="button">Cancel</button></span>';
  const [add,apply,cancel] = insert.querySelectorAll('button');
  const fields = insert.querySelector('span'), font = fields.querySelector('select'), size = fields.querySelector('input'), text = fields.querySelector('textarea');
  let armed = false, draft = null, busy = false, suppressClick = false;
  function arm(on) {
    armed = on;
    add.setAttribute('aria-pressed',String(on));
    if (on) toast('Click where the text should start.', 'ok');
  }
  function finish() {
    draft = null; fields.hidden = true; text.value = ''; arm(false);
  }
  add.onclick = async () => {
    if (busy || !S.doc) return;
    if (editorOpen() && !await requestEditorTransition('insert')) return;
    arm(!armed);
  };
  cancel.onclick = finish;
  document.addEventListener('keydown', e => { if (armed && e.key === 'Escape') arm(false); });
  document.addEventListener('pointerdown', async e => {
    if (!armed || busy || e.button !== 0 || !e.target.closest?.('#stage')) return;
    const pt = pagePoint(e);
    if (!pt || undoBlocked()) return;
    e.preventDefault(); e.stopImmediatePropagation(); suppressClick = true; arm(false);
    const page = pt.index, geo = S.doc.pages[page].geo;
    const d = draft = { page, geo, x: pt.x, y: pt.y, doc: S.doc.doc, expected_revision: S.revision };
    font.replaceChildren(new Option('Automatic page font',''));
    for (const [family,name] of [['sans','Sans serif'],['serif','Serif'],['mono','Monospace']]) {
      const choice = new Option(name+' fallback',family); choice.dataset.family = family; font.add(choice);
    }
    fields.hidden = false; font.focus();
    try {
      const overlay = await api('get_page_text', { page, v: geo });
      if (draft !== d) return;
      const seen = new Set();
      for (const span of overlay.spans || []) {
        if (!span.font || !span.bbox || seen.has(span.font)) continue;
        seen.add(span.font);
        const option = new Option(span.font,span.font);
        option.point = center(span.bbox);
        font.add(option);
      }
    } catch { /* Automatic font selection also works on empty pages. */ }
  }, true);
  document.addEventListener('click', e => {
    if (!suppressClick) return;
    suppressClick = false;
    if (e.target.closest?.('#stage')) { e.preventDefault(); e.stopImmediatePropagation(); }
  }, true);
  apply.onclick = async () => {
    if (busy || !draft || !size.reportValidity() || !text.value.trim()) return;
    const d = draft;
    if (d.doc !== S.doc?.doc || d.expected_revision !== S.revision) return toast('Click Add text and choose the position again.', 'warn');
    busy = true;
    for (const el of [add,font,size,text,apply,cancel]) el.disabled = true;
    try {
      const cmd = { ...d, text: text.value, font_size: Number(size.value) }, chosen = font.selectedOptions[0];
      if (chosen.point) {
        const p = await ask('probe_text', { page: d.page, geo: d.geo, ...chosen.point });
        if (!p.font_res || p.font_name !== chosen.value) return toast('This page font could not be identified.', 'warn');
        cmd.font = p.font_res;
      }
      if (chosen.dataset.family) cmd.font_class = chosen.dataset.family;
      let result;
      try { result = await request('text.insert', cmd); }
      catch (e) {
        const offer = e.details?.fallback || e.body?.details?.fallback;
        if (!offer?.id) throw e;
        const name = offer.fonts?.[0]?.face?.name;
        if (!name || !await dfvConfirm('Use font', 'Insert the text using '+name+'?')) return;
        result = await request('text.insert', { ...cmd, accept_fallback: offer.id });
      }
      finish(); await afterEdit(result); refreshNotes(result); refreshUndo();
    } catch (e) {
      if (!e.refused && !e.body) {
        d.expected_revision = null;
        await resync().catch(() => {});
      }
      toast(e.message,'err');
    } finally { busy = false; for (const el of [add,font,size,text,apply,cancel]) el.disabled = false; }
  };
  globalThis.dfvUnsaved?.add({ open: () => !!draft && !!text.value.trim(), apply: async () => { await apply.onclick(); return !draft; }, why: 'Apply or cancel the added text first.' });
  const leaving = PDFUI.workspaceChanged;
  PDFUI.workspaceChanged = function(next,...args) {
    leaving?.call(this,next,...args); if (next !== 'edit') arm(false);
  };
  request('get_capabilities', {}).then(c => {
    if (c.edit_kinds?.includes('text.insert')) {
      CHANGE_LABEL['text.insert'] = 'Add text';
      document.getElementById('workspace-parking').append(insert); PDFUI.addTool(insert.id,'edit');
    }
    const capabilities = c.engine || c;
    if (!capabilities.char_style || !capabilities.paragraph_format) return;
    const attach = () => {
      if (!styles.querySelector('[data-style]') || advanced.parentNode === styles) return;
      styles.append(advanced); syncMarkGroup();
    };
    new MutationObserver(attach).observe(styles,{childList:true});
    attach();
  }).catch(() => {});
})();

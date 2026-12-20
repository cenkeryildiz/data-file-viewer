/* Find a tool: type what you want to do and open that tool, whichever tab it is in. Reads the live toolbar, so it lists only what this build offers. */
(() => {
  if (!globalThis.PDFUI?.setWorkspace || document.getElementById('tool-finder')) return;
  const TABS = { annotate: 'Annotate', edit: 'Edit', organize: 'Organize', document: 'Document' };
  // Clearer names and the other words people search for. Tools not listed here use their own label.
  const WORDS = {
    'markup-toggle': ['Highlight', 'mark marker colour'],
    'markup-menu-toggle': ['Marking style', 'underline strikethrough cross out highlight colour'],
    'markup-note': ['Add note', 'comment sticky'],
    'drawing-create': ['Draw comment', 'box rectangle ellipse circle line arrow ink pen text box callout stamp shape'],
    'drawing-edit': ['Comment tools', 'move resize restyle reply review drawing'],
    'text-toggle': ['Edit text', 'change rewrite word paragraph'],
    'formula-insert': ['Insert formula', 'latex math equation'],
    'formula-edit': ['Edit formula', 'latex math equation'],
    'organize-pages': [null, 'reorder rearrange'],
    'export-compact': [null, 'smaller compress reduce size'],
    'bookmark-tools': ['Bookmarks', 'outline headings contents chapters'],
    'link-tools': ['Links', 'url web address hyperlink'],
    'page-mark-tools': ['Header, footer, watermark', 'page numbers draft preprint stamp'],
    'privacy-tools': ['Redact / anonymise', 'remove hide black out metadata author hidden private'],
    'word-count-tool': ['Word count', 'number of words length'],
    'find-toggle': ['Search in this PDF', 'find text'],
    'notes-toggle': ['Show comments', 'notes highlights list'],
    'rail-toggle': ['Show pages', 'thumbnails sidebar'],
    'outline-toggle': ['Show outline', 'contents headings bookmarks sidebar'],
    'export': ['Export a copy', 'save download pdf'],
  };
  const FIXED = ['find-toggle', 'notes-toggle', 'rail-toggle', 'outline-toggle', 'export'];

  const open = document.createElement('button');
  open.id = 'tool-finder-open'; open.type = 'button'; open.className = 'tbtn wide';
  open.title = 'Find a tool by name'; open.setAttribute('aria-label', 'Find a tool'); open.setAttribute('aria-haspopup', 'dialog');
  open.innerHTML = '<svg viewBox="0 0 20 20" aria-hidden="true"><path d="M8.5 3a5.5 5.5 0 0 1 4.4 8.8l4 4-1.1 1.1-4-4A5.5 5.5 0 1 1 8.5 3zm0 1.5a4 4 0 1 0 0 8 4 4 0 0 0 0-8z"/></svg><span>Find a tool</span>';
  const toolbar = document.getElementById('toolbar');
  toolbar.insertBefore(open, document.getElementById('navigation') || toolbar.querySelector('.zoom'));

  const dialog = document.createElement('dialog');
  dialog.id = 'tool-finder'; dialog.setAttribute('aria-label', 'Find a tool');
  dialog.innerHTML = `<input id="tool-finder-query" type="text" role="combobox" aria-label="Tool name" aria-expanded="true" aria-controls="tool-finder-list" aria-autocomplete="list" autocomplete="off" spellcheck="false" placeholder="What do you want to do? For example: watermark">
    <ul id="tool-finder-list" role="listbox" aria-label="Tools"></ul><p id="tool-finder-empty" role="status"></p>`;
  document.body.append(dialog);
  const query = dialog.querySelector('input'), list = dialog.querySelector('ul'), empty = dialog.querySelector('p');
  let tools = [], shown = [], at = 0;

  function collect() {
    const found = [];
    const add = (el, tab) => {
      const [name, words = ''] = WORDS[el.id] || [];
      const label = name || (el.textContent.trim().length > 1 && el.textContent.trim()) || el.getAttribute('aria-label') || el.title;
      if (label) found.push({ el, tab, label, text: `${label} ${words} ${TABS[tab] || ''}`.toLowerCase() });
    };
    for (const unit of document.querySelectorAll('#workspace-tools [data-workspace], #workspace-parking [data-workspace]')) {
      if (!TABS[unit.dataset.workspace] || getComputedStyle(unit).display === 'none') continue; // a tool this build turns off
      for (const el of unit.matches('button') ? [unit] : unit.querySelectorAll('button:not([role]):not([data-style]):not([data-tcolor])'))
        if (getComputedStyle(el).display !== 'none') add(el, unit.dataset.workspace);
    }
    for (const id of FIXED) { const el = document.getElementById(id); if (el) add(el); }
    return found;
  }
  function choose(i) {
    at = Math.max(0, Math.min(i, shown.length - 1));
    [...list.children].forEach((li, n) => li.setAttribute('aria-selected', String(n === at)));
    const li = list.children[at];
    if (li) { query.setAttribute('aria-activedescendant', li.id); li.scrollIntoView({ block: 'nearest' }); } else query.removeAttribute('aria-activedescendant');
  }
  function render() {
    const words = query.value.toLowerCase().split(/\s+/).filter(Boolean);
    const first = t => (words.length && t.label.toLowerCase().includes(words[0]) ? 0 : 1); // a name match before a related word
    shown = tools.filter(t => words.every(w => t.text.includes(w))).sort((a, b) => first(a) - first(b));
    list.replaceChildren(...shown.map((t, i) => {
      const li = document.createElement('li'); li.id = `tool-finder-${i}`; li.setAttribute('role', 'option');
      const name = document.createElement('span'), tab = document.createElement('span');
      name.textContent = t.label; tab.textContent = TABS[t.tab] || ''; li.append(name, tab);
      li.onclick = () => void use(t);
      return li;
    }));
    empty.textContent = shown.length ? '' : 'No tool matches. Try another word.';
    choose(0);
  }
  async function use({ el, tab, label }) {
    dialog.close();
    if (tab && !(await PDFUI.setWorkspace(tab))) return; // an unfinished edit was kept
    if (el.closest('#tools-more-list')?.hidden) document.getElementById('tools-more').click();
    if (el.disabled) { toast(`${label} is not available yet. ${el.title}`.trim()); return; }
    el.focus();
    // Finding a tool opens it; it never switches off one that is already on.
    if (el.getAttribute('aria-pressed') !== 'true' && el.getAttribute('aria-expanded') !== 'true') el.click();
  }
  open.onclick = () => { tools = collect(); query.value = ''; render(); dialog.showModal(); query.focus(); };
  query.oninput = render;
  dialog.addEventListener('keydown', ev => {
    ev.stopPropagation(); // the page's own shortcuts stay out of the search box
    if (ev.isComposing) return;
    if (ev.key === 'ArrowDown' || ev.key === 'ArrowUp') { ev.preventDefault(); choose(at + (ev.key === 'ArrowDown' ? 1 : -1)); }
    else if (ev.key === 'Enter') { ev.preventDefault(); if (shown[at]) void use(shown[at]); }
  });
  dialog.addEventListener('click', ev => { if (ev.target === dialog) dialog.close(); });
})();

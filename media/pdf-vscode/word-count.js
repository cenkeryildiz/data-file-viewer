/* Word count: one click, and the button shows the number, of the selection if there is one. Counts page by page; never keeps the text. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool || typeof Intl.Segmenter !== 'function') return;
  const segmenter = new Intl.Segmenter('und', { granularity: 'word' });
  const count = text => { let words = 0; for (const part of segmenter.segment(text)) if (part.isWordLike) words++; return words; };
  const words = n => `${n.toLocaleString()} ${n === 1 ? 'word' : 'words'}`;
  const button = document.createElement('button'); button.id = 'word-count-tool'; button.type = 'button'; button.className = 'tbtn wide'; button.setAttribute('aria-live', 'polite');
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'annotate');
  let epoch = 0, running = false;
  function show(text = 'Word count') { button.textContent = text; button.title = running ? 'Stop counting' : 'Count the words of the selection, or of the whole document'; PDFUI.toolsChanged(); }
  function stop() { epoch++; running = false; show(); }
  button.onclick = async () => {
    if (running) return stop();
    if (!S.doc) return;
    if (SEL.page !== null && SEL.range) return show(`${words(count(selectionText(SEL.chars, SEL.range)))} selected`);
    const token = ++epoch, doc = S.doc.doc, revision = S.revision, pages = S.doc.pages.length; let total = 0; running = true;
    try {
      for (let page = 0; page < pages; page++) {
        if (page % 10 === 0) show(`Counting… ${page + 1} / ${pages}`);
        const answer = await request('get_page_lines', { page });
        if (token !== epoch) return;
        if (S.doc?.doc !== doc || S.revision !== revision) throw Error('The document changed; count again.');
        if (answer.truncated || !Array.isArray(answer.lines)) throw Error(`Page ${page + 1} could not be counted.`);
        const chars = flatChars(answer.lines);
        total += count(selectionText(chars, chars.length ? [0, chars.length - 1] : null));
      }
      running = false; show(words(total));
    } catch (error) { if (token === epoch) { stop(); toast(error.message, 'warn'); } }
  };
  const changed = PDFUI.documentChanged;
  PDFUI.documentChanged = function (...args) { changed?.apply(this, args); if (button.textContent !== 'Word count') stop(); };
  show();
})();

/* Count one extracted page at a time; never retain a second document-sized text copy. */
(() => {
  const request = globalThis.dfvRequest;
  if (!request || !globalThis.PDFUI?.addTool) return;
  const segmenter = typeof Intl.Segmenter === 'function' ? new Intl.Segmenter('und', { granularity: 'word' }) : null;
  const count = text => { let words = 0; for (const part of segmenter.segment(text)) if (part.isWordLike) words++; return words; };
  const button = document.createElement('button'); button.id = 'word-count-tool'; button.type = 'button'; button.className = 'tbtn wide'; button.textContent = 'Word count'; button.disabled = !segmenter;
  document.getElementById('workspace-parking').append(button); PDFUI.addTool(button.id, 'document');
  const dialog = document.createElement('dialog'); dialog.className = 'dfv-tool-dialog'; dialog.setAttribute('aria-labelledby', 'wc-title');
  dialog.innerHTML = `<h2 id="wc-title">Word count</h2><label>Scope <select id="wc-scope"><option value="document">Document</option><option value="range">Page range</option><option value="selection">Current text selection</option></select></label>
    <div id="wc-range" class="dfv-tool-fields"><label>First page <input id="wc-first" type="number" min="1" step="1" value="1"></label><label>Last page <input id="wc-last" type="number" min="1" step="1"></label></div>
    <p>Counts words using Unicode word boundaries in the PDF text layer. Images require OCR and contribute no text. Line-break hyphenation is counted as stored.</p>
    <p id="wc-result" role="status"></p><div class="drawing-actions"><button id="wc-run" type="button">Count</button><button id="wc-stop" type="button" disabled>Stop</button><button id="wc-close" type="button">Close</button></div>`;
  document.body.append(dialog);
  const f = id => dialog.querySelector('#wc-' + id); let epoch = 0, selection = '', selectionDoc = null, selectionRevision = null, busy = false;
  function sync() { f('range').hidden = f('scope').value !== 'range'; for (const id of ['scope', 'first', 'last', 'run']) f(id).disabled = busy; f('stop').disabled = !busy; }
  function stop() { epoch++; busy = false; sync(); }
  button.onclick = () => { if (!S.doc || !segmenter) return; selection = typeof SEL !== 'undefined' && SEL.range ? selectionText(SEL.chars, SEL.range) : ''; selectionDoc = S.doc.doc; selectionRevision = S.revision;
    f('last').value = String(S.doc.pages.length); f('first').max = f('last').max = String(S.doc.pages.length); f('result').textContent = ''; dialog.showModal(); sync(); };
  f('scope').onchange = sync;
  f('run').onclick = async () => {
    if (busy || !S.doc) return;
    if (f('scope').value === 'selection') { f('result').textContent = selectionDoc !== S.doc.doc || selectionRevision !== S.revision ? 'The document changed. Close this dialog and select the text again.' : selection ? `${count(selection).toLocaleString()} words in selection.` : 'Select PDF text before opening Word count.'; return; }
    const first = f('scope').value === 'document' ? 0 : Number(f('first').value) - 1, last = f('scope').value === 'document' ? S.doc.pages.length : Number(f('last').value);
    if (!Number.isInteger(first) || !Number.isInteger(last) || first < 0 || last <= first || last > S.doc.pages.length) { f('result').textContent = 'Choose a valid page range.'; return; }
    const token = ++epoch, doc = S.doc.doc, revision = S.revision; let total = 0, empty = 0; busy = true; sync();
    try {
      for (let page = first; page < last; page++) {
        f('result').textContent = `Counting page ${page + 1} of ${last}…`;
        const answer = await request('get_page_lines', { page });
        if (token !== epoch) return;
        if (S.doc?.doc !== doc || S.revision !== revision || answer.geo !== S.doc.pages[page].geo) throw Error('The document changed. Count again when editing has finished.');
        if (answer.truncated || !Array.isArray(answer.lines)) throw Error(`Page ${page + 1} could not be counted completely.`);
        const text = answer.lines.map(line => line.chars.map(c => c.c).join('')).join('\n');
        total += count(text); if (!text.trim()) empty++;
      }
      f('result').textContent = `${total.toLocaleString()} words on ${last - first} pages.${empty ? ` ${empty} pages have no extractable text.` : ''}`;
    } catch (error) { if (token === epoch) f('result').textContent = `Count incomplete: ${error.message}`; }
    finally { if (token === epoch) { busy = false; sync(); } }
  };
  f('stop').onclick = () => { stop(); f('result').textContent = 'Count stopped; no complete total is available.'; };
  f('close').onclick = () => { stop(); selection = ''; dialog.close(); };
  dialog.addEventListener('cancel', () => { stop(); selection = ''; }); dialog.addEventListener('keydown', ev => ev.stopPropagation());
})();

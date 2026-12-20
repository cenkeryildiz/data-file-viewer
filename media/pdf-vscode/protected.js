/* View-only state of a protected PDF. The engine refuses every change itself; this only removes tools that cannot work. */
(() => {
  if (!globalThis.PDFUI) return;
  const changed = PDFUI.documentChanged;
  PDFUI.documentChanged = function (...rest) {
    changed?.apply(this, rest);
    document.body.toggleAttribute('data-protected', !!S.doc?.info?.encrypted);
  };
  document.addEventListener('copy', ev => {
    if (S.doc?.info?.copy_allowed !== false || ev.target.closest?.('input,textarea')) return;
    ev.preventDefault(); ev.stopImmediatePropagation();
    toast('The author of this PDF does not allow copying its text.');
  }, true);
})();

/* Notes, as in Preview: anchored to the selected text, or placed where the page is clicked. No floating selection toolbar. */
(() => {
  const dialog=document.createElement('dialog');dialog.id='selection-note';
  dialog.setAttribute('aria-label','Add note');
  dialog.innerHTML=`<h2>Add note</h2><label for="selection-note-source">Comment</label>
    <textarea id="selection-note-source" rows="7" maxlength="65536"></textarea>
    <p id="selection-note-status" role="status"></p>
    <div><button type="button" id="selection-note-apply">Apply</button>
    <button type="button" id="selection-note-keep">Keep draft</button>
    <button type="button" id="selection-note-discard">Discard</button></div>`;
  document.body.append(dialog);
  const source=dialog.querySelector('textarea'),status=dialog.querySelector('p');
  const apply=dialog.querySelector('#selection-note-apply'),keep=dialog.querySelector('#selection-note-keep'),discard=dialog.querySelector('#selection-note-discard');
  let note=null,placing=false;
  function freshNote() {return note && note.doc===S.doc?.doc && note.revision===S.revision && note.geo===S.doc.pages[note.page]?.geo;}
  function syncNote() {
    const size=new TextEncoder().encode(source.value).length;
    apply.disabled=!note || note.busy || note.attempted || !freshNote() || !size || size>65536;
    source.disabled=keep.disabled=discard.disabled=!!note?.busy;
    if(note && !note.busy && !note.attempted) status.textContent=!freshNote()?
      'The selection changed. Keep this draft, then select the intended text again.':
      `${size.toLocaleString()} / 65,536 bytes`;
  }
  function place(on) {
    placing=on;document.getElementById('pages')?.classList.toggle('boxing',on);
    const button=document.getElementById('markup-note');
    if(button){button.setAttribute('aria-pressed',String(on));button.classList.toggle('on',on);}
    if(on)toast('Click the page where the note goes. Esc cancels.');
  }
  // `anchor` is {rects} for selected text, or {x,y} for a point of the page; the colour is the highlight colour.
  function startNote(page,geo,anchor) {
    note={doc:S.doc.doc,page,geo,revision:S.revision,...anchor,color:MARKUP.noteColor||null,
      contents:'',busy:false,attempted:false};
    globalThis.PDFNoteDraft=note;source.value='';
    PDFDraftRecovery.newNoteOpened(note);clearSelection();syncNote();dialog.showModal();source.focus();
  }
  function openNote() {
    if(note || !S.doc || MARKUP.busy || editorOpen()) return;
    if(SEL.page === null || !SEL.range) return place(!placing);
    if(!SEL.chars || SEL.chars.geo !== S.doc.pages[SEL.page]?.geo) return;
    const rects=selectionRects(SEL.chars,SEL.range);if(!rects.length)return;
    place(false);startNote(SEL.page,SEL.chars.geo,{rects});
  }
  document.addEventListener('pointerdown',ev=>{
    if(!placing || ev.button!==0 || !S.doc || !ev.target.closest('#stage')) return;
    const pt=pagePoint(ev);if(!pt)return;
    ev.stopPropagation();ev.preventDefault();place(false);
    if(!MARKUP.busy && !editorOpen()) startNote(pt.index,S.doc.pages[pt.index]?.geo,{x:pt.x,y:pt.y});
  },true);
  document.addEventListener('keydown',ev=>{if(placing && ev.key==='Escape'){ev.stopPropagation();place(false);}},true);
  function closeNote() {note=null;globalThis.PDFNoteDraft=null;dialog.close();document.getElementById('stage').focus({preventScroll:true});}
  source.addEventListener('input',()=>{if(!note)return;note.contents=source.value;PDFDraftRecovery.changed();syncNote();});
  async function retainNote() {
    if(!note || note.busy)return;
    note.busy=true;syncNote();
    let retained=false;
    try {retained=await PDFDraftRecovery.newNoteRetain(note);} catch { /* Keep source open on unexpected host failure. */ }
    if(retained) closeNote();
    else {note.busy=false;syncNote();status.textContent='Draft recovery is not confirmed. Keep this window open and copy your comment.';}
  }
  keep.onclick=()=>void retainNote();
  discard.onclick=()=>{if(!note || note.busy)return;PDFDraftRecovery.newNoteClosed(note);closeNote();};
  dialog.addEventListener('cancel',event=>{event.preventDefault();void retainNote();});
  dialog.addEventListener('keydown',event=>event.stopPropagation());
  apply.onclick=async()=>{
    if(apply.disabled || !note || note.busy || note.attempted || !freshNote()){syncNote();return;}
    const draft=note;draft.busy=true;draft.attempted=true;syncNote();status.textContent='Applying and verifying…';
    let result=null;
    try {
      await PDFDraftRecovery.flush();
      const where=draft.rects?{selection_kind:'text',rects:draft.rects}:{x:draft.x,y:draft.y};
      result=await mutate('annot.note',{page:draft.page,doc:draft.doc,geo:draft.geo,...where,color:draft.color,
        contents:draft.contents,expected_revision:draft.revision},r=>r.reason);
    } catch { /* Preserve source and do not replay an ambiguous submission. */ }
    if(result) {PDFDraftRecovery.newNoteClosed(draft);closeNote();}
    else {draft.busy=false;syncNote();status.textContent='The note was refused or its outcome could not be confirmed. Your source is retained. Keep the draft and inspect comments before selecting text again; this submission will not be retried.';}
  };
  const previous=PDFUI.revisionChanged;
  PDFUI.revisionChanged=function(...args){previous?.apply(this,args);syncNote();};
  globalThis.PDFSelectionActions={openNote,sync:syncNote};
})();

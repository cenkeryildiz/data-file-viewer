//! Tags through edits: synthetic tagged pages, the real mutations and the real verification. Written to be run with
//! the rest of the engine tests.
use super::*;
use crate::insert_text::InsertText;
use std::sync::Arc;

/// Helvetica text: a tagged paragraph and table cell, an untagged line, a tagged figure box and an untagged rule.
const CONTENT: &str = "/P <</MCID 0>> BDC BT /F1 10 Tf 20 170 Td (intro) Tj ET EMC\n\
    /TD <</MCID 1>> BDC BT /F1 10 Tf 20 140 Td (cell) Tj ET EMC\n\
    BT /F1 10 Tf 100 140 Td (loose) Tj ET\n\
    /Figure <</MCID 2>> BDC q 20 60 40 30 re f Q EMC\n\
    q 20 40 m 180 40 l S Q";

/// Objects: 5 root, 6 Document [7 P, 8 Table > 9 TR > 10 TD, 11 Figure], `parents` is the page's element array.
fn pdf(parents: &str, extra_kid: &str) -> Document {
    pdf_sized("[0 0 200 200]", parents, extra_kid)
}
fn pdf_sized(size: &str, parents: &str, extra_kid: &str) -> Document {
    let widths = "500 ".repeat(256);
    let objects: Vec<String> = vec![
        "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox {size} /StructParents 0 /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >> >> >>"),
        format!("<< /Length {} >>\nstream\n{CONTENT}\nendstream", CONTENT.len()),
        format!("<< /Type /StructTreeRoot /K 6 0 R /ParentTree << /Nums [0 [{parents}]] >> /ParentTreeNextKey 1 >>"),
        format!("<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R 8 0 R 11 0 R {extra_kid}] >>"),
        "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 >>".into(),
        "<< /Type /StructElem /S /Table /P 6 0 R /K [9 0 R] >>".into(),
        "<< /Type /StructElem /S /TR /P 8 0 R /K [10 0 R] >>".into(),
        "<< /Type /StructElem /S /TD /P 9 0 R /Pg 3 0 R /K 1 >>".into(),
        "<< /Type /StructElem /S /Figure /P 6 0 R /Pg 3 0 R /K 2 /Alt (box) >>".into(),
        "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 0 >>".into(),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![];
    for (n, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    Document::open(Arc::new(out)).unwrap()
}
fn sound() -> Document {
    pdf("7 0 R 10 0 R 11 0 R", "")
}
fn run(doc: &Document, m: &dyn Mutation) -> Result<Document, ErrorBody> {
    let mut staged = doc.clone();
    let Some(mut done) = m.apply(&mut staged, None)? else { return Ok(doc.clone()) };
    follow(doc, &mut staged, &mut done.allowed, false)?;
    let bytes = pdfcraft_cos::write_incremental(&staged, &pdfcraft_cos::SaveOptions::default()).unwrap();
    let check = |a: &Document, b: &Document| m.check(a, b);
    Ok(crate::verify::verify(doc, Arc::new(bytes), &done.allowed, Some(&check), None)?.document)
}
fn tag(doc: &Document, command: Value) -> Result<Document, ErrorBody> {
    run(doc, &Tag::parse(command.as_object().unwrap())?)
}
fn page0() -> BTreeSet<usize> {
    BTreeSet::from([0])
}
fn found(doc: &Document) -> BTreeSet<Fault> {
    faults(doc, &page0(), &owners(doc))
}
/// Roles of the Document's kids, in reading order.
fn order(doc: &Document) -> Vec<String> {
    pdfcraft_a11y::tags(doc).iter().filter(|t| t.depth == 1).map(|t| t.kind.clone()).collect()
}
const LOOSE: [f64; 4] = [98., 50., 140., 64.];
const RULE: [f64; 4] = [15., 155., 185., 165.];

#[test]
fn the_fixture_is_sound() {
    // The rule is untagged, but only untagged text counts as a fault, and the loose line is one.
    assert_eq!(found(&sound()), BTreeSet::from([(0, "untagged_text", 0)]));
}

#[test]
fn loose_text_gets_a_heading_or_a_cell_and_every_link_resolves() {
    let after = tag(&sound(), json!({"kind": "tag.make", "page": 0, "rects": [LOOSE], "role": "H2"})).unwrap();
    assert!(found(&after).is_empty());
    assert!(order(&after).contains(&"H2".to_owned()));
    let cell = tag(&sound(), json!({"kind": "tag.make", "page": 0, "rects": [LOOSE], "role": "TD"})).unwrap();
    assert!(found(&cell).is_empty());
    assert_eq!(pdfcraft_a11y::tags(&cell).iter().filter(|t| t.kind == "TD").count(), 2);
}

#[test]
fn a_rule_becomes_decoration_and_tagged_content_asks_first() {
    let marked = tag(&sound(), json!({"kind": "tag.artifact", "page": 0, "rects": [RULE]})).unwrap();
    let page = page_at(&marked, 0).unwrap();
    assert!(page_ops(&marked, &page).iter().any(|o| o.is("BMC") && o.name(0) == Some(b"Artifact")));
    let figure = [18., 108., 62., 142.];
    let ask = tag(&sound(), json!({"kind": "tag.artifact", "page": 0, "rects": [figure]})).err().unwrap();
    assert_eq!(ask.reason, "tag_confirm_needed");
    let done = tag(&sound(), json!({"kind": "tag.artifact", "page": 0, "rects": [figure], "confirm": true})).unwrap();
    assert!(!order(&done).contains(&"Figure".to_owned()));
    assert_eq!(found(&done), found(&sound()));
}

#[test]
fn inserted_text_is_a_paragraph_after_the_block_above_it() {
    let doc = sound();
    let command = json!({"kind": "text.insert", "page": 0, "x": 20, "y": 40, "text": "added", "font_size": 10});
    let insert = InsertText::parse(&doc, command.as_object().unwrap()).unwrap();
    let after = run(&doc, &insert).unwrap();
    assert_eq!(found(&after), found(&doc));
    // The new paragraph follows the first one, above the table.
    assert_eq!(order(&after), ["P", "P", "Table", "Figure"]);
}

#[test]
fn an_old_fault_does_not_block_and_a_new_second_owner_is_refused() {
    // The figure's parent entry is missing already.
    let broken = pdf("7 0 R 10 0 R null", "");
    assert!(tag(&broken, json!({"kind": "tag.make", "page": 0, "rects": [LOOSE], "role": "P"})).is_ok());
    // Object 12 claims marked content 0 as well once it is listed.
    let twice = pdf("7 0 R 10 0 R 11 0 R", "12 0 R");
    assert_eq!(kept(&sound(), &twice, &page0()).err().unwrap().reason, "tag_readback");
    assert!(kept(&twice, &twice, &page0()).is_ok());
}

#[test]
fn a_rewritten_paragraph_stays_under_its_element() {
    let doc = sound();
    // "intro" is drawn at (20, 170) of a 200-point page.
    let command = json!({"page": 0, "x": 25., "y": 27., "new_text": "intro words that are longer now", "allow_growth": true});
    let edit = crate::reflow::Rewrite::parse(&doc, command.as_object().unwrap(), None, false).unwrap();
    let after = run(&doc, &edit).unwrap();
    assert_eq!(found(&after), found(&doc));
    let paragraph = pdfcraft_a11y::tags(&after).into_iter().find(|t| t.object.num == 7).unwrap();
    let text: String = pdfcraft_a11y::tag_content(&after, paragraph.object).unwrap().into_iter().map(|i| i.text).collect();
    assert_eq!(text.split_whitespace().collect::<String>(), "introwordsthatarelongernow");
    // And once more, from the tag it was given.
    let command = json!({"page": 0, "x": 25., "y": 27., "new_text": "intro again", "allow_growth": true});
    let edit = crate::reflow::Rewrite::parse(&after, command.as_object().unwrap(), None, false).unwrap();
    assert_eq!(found(&run(&after, &edit).unwrap()), found(&doc));
}

#[test]
fn clearing_an_annotations_entry_keeps_the_element_it_named() {
    let mut doc = sound();
    let mut touched = Touched::new();
    let paragraph = Object::Ref(ObjRef::new(7, 0));
    for value in [paragraph.clone(), Object::Null] {
        let (root_ref, root) = tree(&doc).unwrap();
        put_entry(&mut doc, root_ref, root, 1, value, &mut touched).unwrap();
    }
    assert_eq!(doc.dict(&paragraph), sound().dict(&paragraph));
    assert_eq!(parent_entry(&doc, 1), Some(Object::Null));
}

#[test]
fn a_removed_link_leaves_its_element() {
    let mut doc = sound();
    let link = doc.add(Object::Dict(Dict::new()));
    let element = doc.add(Object::Dict(Dict::new()));
    let (page, group) = (page_at(&doc, 0).unwrap().obj, ObjRef::new(6, 0));
    let rect = Object::Array([20, 20, 60, 30].map(Object::Int).to_vec());
    doc.update_dict(link, |d| {
        d.set(b"Type".to_vec(), Object::name("Annot"));
        d.set(b"Subtype".to_vec(), Object::name("Link"));
        d.set(b"Rect".to_vec(), rect);
        d.set(b"StructParent".to_vec(), Object::Int(1));
    })
    .unwrap();
    let mut objr = Dict::new();
    objr.set(b"Type".to_vec(), Object::name("OBJR"));
    objr.set(b"Obj".to_vec(), Object::Ref(link));
    objr.set(b"Pg".to_vec(), Object::Ref(page));
    doc.update_dict(element, |d| {
        d.set(b"Type".to_vec(), Object::name("StructElem"));
        d.set(b"S".to_vec(), Object::name("Link"));
        d.set(b"P".to_vec(), Object::Ref(group));
        d.set(b"K".to_vec(), Object::Dict(objr));
    })
    .unwrap();
    let mut touched = Touched::new();
    insert_kid(&mut doc, Place { parent: group, anchor: None }, element, &mut touched).unwrap();
    let (root_ref, root) = tree(&doc).unwrap();
    put_entry(&mut doc, root_ref, root, 1, Object::Ref(element), &mut touched).unwrap();
    doc.update_dict(page, |d| d.set(b"Annots".to_vec(), Object::Array(vec![Object::Ref(link)]))).unwrap();
    assert_eq!(found(&doc), found(&sound()));

    let mut after = doc.clone();
    after.update_dict(page, |d| drop(d.remove(b"Annots"))).unwrap();
    assert_eq!(kept(&doc, &after, &page0()).err().unwrap().reason, "tag_readback");
    let mut allowed = AllowedChanges { pages: page0(), ..Default::default() };
    follow(&doc, &mut after, &mut allowed, true).unwrap();
    assert!(kept(&doc, &after, &page0()).is_ok());
    assert!(!order(&after).contains(&"Link".to_owned()));
}

/// Word and Acrobat close a mark inside a `q` opened within it; that is allowed anywhere on the page and must not
/// keep redrawn text from going back under its element.
#[test]
fn redrawn_text_rejoins_its_element_beside_overlapping_marks() {
    let with = |doc: &Document, intro: &str| {
        let mut doc = doc.clone();
        let page = page_at(&doc, 0).unwrap();
        let content = format!(
            "{intro}\n/TD <</MCID 1>> BDC BT /F1 10 Tf 20 140 Td (cell) Tj ET EMC\n/Figure <</MCID 2>> BDC q 20 60 40 30 re f EMC Q"
        );
        put(&mut doc, &page, vec![content.into_bytes()]).unwrap();
        doc
    };
    let before = with(&sound(), "/P <</MCID 0>> BDC BT /F1 10 Tf 20 170 Td (intro) Tj ET EMC");
    let mut after = with(&before, "/P <</MCID 0>> BDC EMC BT /F1 10 Tf 20 170 Td (other) Tj ET");
    assert_eq!(kept(&before, &after, &page0()).err().unwrap().reason, "tag_readback");
    let mut allowed = AllowedChanges { pages: page0(), ..Default::default() };
    follow(&before, &mut after, &mut allowed, true).unwrap();
    assert_eq!(kept(&before, &after, &page0()).err().map(|e| e.details), None);
}

/// Word tags an empty line as a paragraph with a space in it. A paragraph that grew over it takes the space along.
#[test]
fn redrawn_text_that_took_an_empty_lines_space_rejoins_its_own_element() {
    let with = |doc: &Document, content: &str| {
        let mut doc = doc.clone();
        let page = page_at(&doc, 0).unwrap();
        put(&mut doc, &page, vec![format!("{content}\n/Figure <</MCID 2>> BDC q 20 60 40 30 re f Q EMC").into_bytes()]).unwrap();
        doc
    };
    let own = "/P <</MCID 0>> BDC BT /F1 10 Tf 20 170 Td (intro) Tj ET EMC /TD <</MCID 1>> BDC BT /F1 10 Tf 20 140 Td";
    for (cell, rejoined) in [(" ", true), ("cell", false)] {
        let before = with(&sound(), &format!("{own} ({cell}) Tj ET EMC"));
        let mut after = with(&before, "/P <</MCID 0>> BDC EMC /TD <</MCID 1>> BDC EMC BT /F1 10 Tf 20 170 Td (other) Tj ET");
        let mut allowed = AllowedChanges { pages: page0(), ..Default::default() };
        follow(&before, &mut after, &mut allowed, true).unwrap();
        assert_eq!(kept(&before, &after, &page0()).is_ok(), rejoined, "{cell:?}");
    }
}

/// Google Docs puts an item's text directly in `LI`, and some writers list one mark of an element several times.
#[test]
fn redrawn_text_rejoins_a_bare_list_item_and_an_element_that_lists_it_twice() {
    for (role, kids) in [("LI", vec![0]), ("P", vec![0, 0, 0])] {
        let mut doc = sound();
        let element = ObjRef { num: 7, generation: 0 };
        doc.update_dict(element, |d| {
            d.set(b"S".to_vec(), Object::name(role));
            d.set(b"K".to_vec(), Object::Array(kids.into_iter().map(Object::Int).collect()));
        })
        .unwrap();
        let command = json!({"page": 0, "x": 25., "y": 27., "new_text": "intro words that are longer now", "allow_growth": true});
        let edit = crate::reflow::Rewrite::parse(&doc, command.as_object().unwrap(), None, false).unwrap();
        let after = run(&doc, &edit).unwrap();
        assert_eq!(found(&after), found(&doc), "{role}");
        let text: String = pdfcraft_a11y::tag_content(&after, element).unwrap().into_iter().map(|i| i.text).collect();
        assert!(text.split_whitespace().collect::<String>().contains("introwordsthatarelongernow"), "{role}: {text}");
    }
}

#[test]
fn a_deleted_page_takes_its_tags_and_texts_with_it() {
    // Page 2 repeats page 1's content: a paragraph of its own (21), half of the first paragraph (7), a cell beside the
    // first page's cell (22), a row of its own (23 > 24) and a named paragraph found through the ID tree (25).
    let mut doc = sound();
    let set = |doc: &mut Document, num: u32, body: &str| {
        let text = format!("%PDF-1.7\n1 0 obj\n{body}\nendobj\nxref\n0 2\n0000000000 65535 f \n0000000009 00000 n \ntrailer\n<< /Size 2 /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n", 9 + 8 + body.len() + 8);
        let d = Document::open(Arc::new(text.into_bytes())).unwrap().dict(&Object::Ref(ObjRef::new(1, 0))).unwrap();
        doc.set(ObjRef::new(num, 0), Object::Dict(d));
    };
    let mut second = doc.dict(&Object::Ref(ObjRef::new(3, 0))).unwrap();
    second.set(b"StructParents".to_vec(), Object::Int(1));
    doc.set(ObjRef::new(20, 0), Object::Dict(second));
    set(&mut doc, 2, "<< /Type /Pages /Kids [3 0 R 20 0 R] /Count 2 >>");
    set(&mut doc, 5, "<< /Type /StructTreeRoot /K 6 0 R /IDTree << /Names [(n) 25 0 R] >> /ParentTree << /Nums [0 [7 0 R 10 0 R 11 0 R] 1 [21 0 R 7 0 R 22 0 R 24 0 R 25 0 R]] >> /ParentTreeNextKey 2 >>");
    set(&mut doc, 6, "<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R 8 0 R 11 0 R 21 0 R 25 0 R] >>");
    set(&mut doc, 7, "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /ActualText (both pages) /K [0 << /Type /MCR /Pg 20 0 R /MCID 1 >>] >>");
    set(&mut doc, 8, "<< /Type /StructElem /S /Table /P 6 0 R /K [9 0 R 23 0 R] >>");
    set(&mut doc, 9, "<< /Type /StructElem /S /TR /P 8 0 R /K [10 0 R 22 0 R] >>");
    set(&mut doc, 21, "<< /Type /StructElem /S /P /P 6 0 R /Pg 20 0 R /K 0 >>");
    set(&mut doc, 22, "<< /Type /StructElem /S /TD /P 9 0 R /Pg 20 0 R /K 2 >>");
    set(&mut doc, 23, "<< /Type /StructElem /S /TR /P 8 0 R /K [24 0 R] >>");
    set(&mut doc, 24, "<< /Type /StructElem /S /TD /P 23 0 R /Pg 20 0 R /K 3 >>");
    set(&mut doc, 25, "<< /Type /StructElem /S /P /P 6 0 R /ID (n) /Alt (secret) /Pg 20 0 R /K 4 >>");
    let doc = Document::open(Arc::new(pdfcraft_cos::write_incremental(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap())).unwrap();
    let delete = crate::pages::PageMutation::parse(json!({"kind": "page.delete", "pages": [1]}).as_object().unwrap(), 2).unwrap();
    let after = run(&doc, &delete).unwrap();
    let kids = |n: u32| kid_list(&after, &after.dict(&Object::Ref(ObjRef::new(n, 0))).unwrap()).iter().map(|k| k.as_ref().map_or(0, |r| r.num)).collect::<Vec<_>>();
    assert_eq!((kids(6), kids(8), kids(9), kids(7)), (vec![7, 8, 11], vec![9], vec![10, 22], vec![0]));
    for n in [7, 21, 22, 23, 24, 25] {
        let d = after.dict(&Object::Ref(ObjRef::new(n, 0))).unwrap();
        assert!(!d.contains(b"ActualText") && !d.contains(b"Alt") && d.reference(b"Pg") != Some(ObjRef::new(20, 0)), "{n}");
    }
    assert!(parent_array(&after, 1).is_empty() && parent_array(&after, 0).len() == 3);
    assert_eq!(found(&after), found(&sound()));
}

#[test]
fn a_page_sized_in_decimals_can_be_turned() {
    let doc = pdf_sized("[0.0 0.0 200.0 200.0]", "7 0 R 10 0 R 11 0 R", "");
    let turn = crate::pages::PageMutation::parse(json!({"kind": "page.rotate", "pages": [0], "degrees": 90}).as_object().unwrap(), 1).unwrap();
    assert_eq!(pdfcraft_model::pages(&run(&doc, &turn).unwrap())[0].rotation(&doc), 90);
}

#[test]
fn a_page_can_be_deleted_from_a_document_with_many_bookmarks() {
    let mut doc = sound();
    let r = |n: u32| Object::Ref(ObjRef::new(n, 0));
    let dict = |items: Vec<(&[u8], Object)>| items.into_iter().fold(Dict::new(), |mut d, (k, v)| { d.set(k.to_vec(), v); d });
    let page = doc.dict(&r(3)).unwrap();
    doc.set(ObjRef::new(20, 0), Object::Dict(page));
    doc.update_dict(ObjRef::new(2, 0), |d| { d.set(b"Kids".to_vec(), Object::Array(vec![r(3), r(20)])); d.set(b"Count".to_vec(), Object::Int(2)); }).unwrap();
    for n in 100..300 {
        let mut item = dict(vec![(b"Title", Object::String(PdfString::literal(b"x".to_vec()))), (b"Parent", r(99)), (b"Dest", Object::Array(vec![r(3), Object::name("Fit")]))]);
        if n < 299 { item.set(b"Next".to_vec(), r(n + 1)); }
        if n > 100 { item.set(b"Prev".to_vec(), r(n - 1)); }
        doc.set(ObjRef::new(n, 0), Object::Dict(item));
    }
    doc.set(ObjRef::new(99, 0), Object::Dict(dict(vec![(b"First", r(100)), (b"Last", r(299)), (b"Count", Object::Int(200))])));
    doc.update_dict(ObjRef::new(1, 0), |d| d.set(b"Outlines".to_vec(), r(99))).unwrap();
    let doc = Document::open(Arc::new(pdfcraft_cos::write_incremental(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap())).unwrap();
    let delete = crate::pages::PageMutation::parse(json!({"kind": "page.delete", "pages": [1]}).as_object().unwrap(), 2).unwrap();
    assert_eq!(pdfcraft_model::pages(&run(&doc, &delete).unwrap()).len(), 1);
}

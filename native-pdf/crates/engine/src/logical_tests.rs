//! The page's logical text over small synthetic PDFs: what search finds, where it highlights and how the
//! lines of a selection join. Written to be run with the rest of the engine tests.
use crate::formula_tests::{Fixture, Harness, params, pdf_objects};
use crate::search_index::{Needle, PageIndex};
use crate::session::Sessions;
use pdfcraft_cos::Document;
use serde_json::{Value, json};
use std::sync::Arc;

/// One 200 × 200 page. Objects 5 and up are `extra`; `catalog` adds catalog entries.
fn pdf(catalog: &str, resources: &str, content: &str, extra: &[String]) -> Vec<u8> {
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>"),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << {resources} >> /Contents 4 0 R >>"),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
    ];
    objects.extend_from_slice(extra);
    pdf_objects(&objects)
}
fn font(more: &str) -> String {
    let widths = vec!["500"; 256].join(" ");
    format!("/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /FirstChar 0 /LastChar 255 /Widths [{widths}] {more} >> >>")
}
fn plain() -> String {
    font("/Encoding /WinAnsiEncoding")
}
fn row(x: u32, y: u32, text: &str) -> String {
    format!("BT /F1 10 Tf {x} {y} Td ({text}) Tj ET ")
}
fn index(bytes: &[u8]) -> PageIndex {
    let document = Document::open(Arc::new(bytes.to_vec())).unwrap();
    let text = crate::render::extract_text(&document, &mut None, 0, None).unwrap();
    PageIndex::build(&text, None).unwrap()
}
/// Each hit's quads.
fn hits(index: &PageIndex, query: &str, whole_word: bool) -> Vec<Vec<[[f64; 2]; 4]>> {
    index
        .find(&Needle::new(query, false, whole_word), 100, None)
        .unwrap()
        .into_iter()
        .map(|(a, b)| index.locate(a, b, None).unwrap().0)
        .collect()
}
fn count(index: &PageIndex, query: &str) -> usize {
    hits(index, query, false).len()
}
fn open(bytes: Vec<u8>) -> (Fixture, Harness) {
    let fixture = Fixture::from_bytes(bytes);
    let mut sessions = Sessions::default();
    let opened = sessions.open(&params(json!({"source_path": fixture.source}))).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    (fixture, Harness { sessions, id })
}
/// The page's rows as `(join, text)`.
fn rows(bytes: Vec<u8>) -> Vec<(String, String)> {
    let (_fixture, mut h) = open(bytes);
    let answer = h.sessions.text_read(&h.id, "get_page_lines", &params(json!({"page_no": 0})), None).unwrap();
    answer["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| {
            let text = line["chars"].as_array().unwrap().iter().filter_map(|c| c["c"].as_str()).collect();
            (line["join"].as_str().unwrap_or("").to_owned(), text)
        })
        .collect()
}

#[test]
fn columns_read_one_after_the_other() {
    // Drawn row by row across both columns.
    let content = [row(20, 150, "alpha beta"), row(120, 150, "epsilon zeta"), row(20, 138, "gamma delta"), row(120, 138, "eta theta")].concat();
    let bytes = pdf("", &plain(), &content, &[]);
    let index = index(&bytes);
    assert_eq!(count(&index, "beta gamma"), 1);
    assert_eq!(count(&index, "delta epsilon"), 1);
    assert_eq!(count(&index, "beta epsilon"), 0);
    let text: Vec<String> = rows(bytes).into_iter().map(|r| r.1).collect();
    assert_eq!(text, ["alpha beta", "gamma delta", "epsilon zeta", "eta theta"]);
}

#[test]
fn a_broken_word_is_one_word_and_a_compound_keeps_its_hyphen() {
    let content = [row(20, 150, "an exam-"), row(20, 138, "ple of a well-"), row(20, 126, "known and well known")].concat();
    let bytes = pdf("", &plain(), &content, &[]);
    let index = index(&bytes);
    let example = hits(&index, "example", true);
    assert_eq!(example.len(), 1);
    assert_eq!(example[0].len(), 2, "one quad per row");
    assert_eq!(count(&index, "exam-ple"), 1);
    assert_eq!(hits(&index, "exam", true).len(), 0);
    assert_eq!(count(&index, "well-known"), 1);
    assert_eq!(count(&index, "wellknown"), 0);
    let joins: Vec<String> = rows(bytes).into_iter().map(|r| r.0).collect();
    assert_eq!(joins, ["", "split", "tight"]);
}

#[test]
fn the_halves_of_a_broken_word_are_no_evidence_for_a_compound() {
    // "to" is a word of the page; "gether" is only the rest of this one. A space ends the first row.
    let content = [row(20, 150, "went to it to- "), row(20, 138, "gether")].concat();
    let bytes = pdf("", &plain(), &content, &[]);
    assert_eq!(count(&index(&bytes), "together"), 1);
    assert_eq!(rows(bytes)[1].0, "split");
}

#[test]
fn a_ligature_is_found_by_its_letters_once() {
    let font = font("/Encoding << /BaseEncoding /WinAnsiEncoding /Differences [1 /fi] >>");
    let index = index(&pdf("", &font, &row(20, 150, "\\001nd it"), &[]));
    let found = hits(&index, "find", false);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].len(), 1);
    assert!((found[0][0][0][0] - 20.).abs() < 0.5, "{found:?}");
}

#[test]
fn a_right_to_left_word_beside_latin_is_searched_in_logical_order() {
    let cmap = "/CIDInit /ProcSet findresource begin 12 dict begin begincmap 1 begincodespacerange <00> <FF> endcodespacerange 7 beginbfchar <61> <0061> <62> <0062> <63> <0063> <20> <0020> <78> <05D0> <79> <05D1> <7A> <05D2> endbfchar endcmap end end";
    let stream = format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len());
    // Drawn left to right as the page shows it: gimel, bet, alef.
    let bytes = pdf("", &font("/Encoding /WinAnsiEncoding /ToUnicode 5 0 R"), &row(20, 150, "abc zyx"), &[stream]);
    let index = index(&bytes);
    assert_eq!(count(&index, "abc \u{5d0}\u{5d1}\u{5d2}"), 1);
    assert_eq!(count(&index, "\u{5d2}\u{5d1}"), 0);
    // Alef is logically first and drawn last: its quad is the rightmost.
    let alef = hits(&index, "\u{5d0}", false);
    let gimel = hits(&index, "\u{5d2}", false);
    assert!(alef[0][0][0][0] > gimel[0][0][0][0], "{alef:?} {gimel:?}");
}

#[test]
fn text_on_a_hidden_layer_is_not_found_or_copied() {
    let content = format!("{}/OC /L BDC {}EMC", row(20, 150, "shown"), row(20, 120, "secret"));
    let bytes = pdf(
        "/OCProperties << /OCGs [5 0 R] /D << /OFF [5 0 R] >> >>",
        &format!("{} /Properties << /L 5 0 R >>", plain()),
        &content,
        &["<< /Type /OCG /Name (Draft) >>".to_owned()],
    );
    let index = index(&bytes);
    assert_eq!((count(&index, "shown"), count(&index, "secret")), (1, 0));
    assert_eq!(rows(bytes).into_iter().map(|r| r.1).collect::<Vec<_>>(), ["shown"]);
}

#[test]
fn hits_follow_an_edit_and_its_undo_without_drift() {
    let (_fixture, mut h) = open(pdf("", &plain(), &row(20, 180, "existing line"), &[]));
    let before = hits(&index(&h.bytes()), "line", false);
    let state: Value = h.state();
    let command = json!({"kind": "text.insert", "page": 0, "x": 20., "y": 60., "text": "added words", "font_size": 10,
        "geo": state["pages"][0]["geo"]});
    h.edit(state["revision"].as_u64().unwrap(), command).unwrap();
    let edited = index(&h.bytes());
    assert_eq!(hits(&edited, "line", false), before);
    assert_eq!(count(&edited, "added words"), 1);
    h.history("undo");
    let undone = index(&h.bytes());
    assert_eq!(hits(&undone, "line", false), before);
    assert_eq!(count(&undone, "added"), 0);
}

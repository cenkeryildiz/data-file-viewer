//! `text.insert` over the real session registry: the block is written as page text in a page font, wraps to the
//! free space, is found by probe and search, is edited through the paragraph path (growth included), survives
//! save and reopen, and undo restores the original bytes. A page without a usable font offers a face; every
//! refusal changes nothing. Synthetic pages only; written to be run with the rest of the engine tests.
use crate::formula_tests::{Fixture, Harness, params, pdf_custom};
use crate::session::Sessions;
use crate::verify::digest;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::Document;
use serde_json::{Value, json};
use std::sync::Arc;

const SENTENCE: &str = "alpha beta gamma delta epsilon zeta eta theta iota kappa";

fn font() -> String {
    let widths = vec!["500"; 256].join(" ");
    format!("<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >> >>")
}
/// A line at the top, a word at the right edge (150..175, baseline 120) and a rule across the lower part.
const PAGE: &str = "BT /F1 10 Tf 20 180 Td (existing line) Tj ET BT /F1 10 Tf 150 120 Td (RIGHT) Tj ET 0.5 w 20 60 m 180 60 l S";

fn open(bytes: Vec<u8>) -> (Fixture, Harness) {
    let fixture = Fixture::from_bytes(bytes);
    let mut sessions = Sessions::default();
    let opened = sessions.open(&params(json!({"source_path": fixture.source}))).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    (fixture, Harness { sessions, id })
}
fn page() -> (Fixture, Harness) {
    open(pdf_custom("", &font(), PAGE))
}
fn document(h: &Harness) -> Document {
    Document::open(Arc::new(h.bytes())).unwrap()
}
fn insert(h: &mut Harness, x: f64, y: f64, text: &str, extra: Value) -> Result<Value, ErrorBody> {
    let state = h.state();
    let mut command = json!({"kind": "text.insert", "page": 0, "x": x, "y": y, "text": text, "font_size": 10,
        "geo": state["pages"][0]["geo"]});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    h.edit(state["revision"].as_u64().unwrap(), command)
}
/// Every row of the page as `(text, font, size, left, right)`, top to bottom.
fn rows(document: &Document) -> Vec<(String, String, f64, f64, f64)> {
    let mut lines = crate::text_edit::source_lines(document, 0).unwrap();
    lines.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]));
    lines.iter().map(|l| (l.text.clone(), l.font.clone(), l.size, l.rect[0], l.rect[2])).collect()
}
fn inserted(document: &Document) -> Vec<(String, String, f64, f64, f64)> {
    rows(document).into_iter().filter(|r| r.0 != "existing line" && r.0 != "RIGHT").collect()
}
/// The displayed centre of the first inserted row.
fn click(document: &Document) -> (f64, f64) {
    let lines = crate::text_edit::source_lines(document, 0).unwrap();
    let top = lines.iter().filter(|l| l.text != "existing line" && l.text != "RIGHT").max_by(|a, b| a.baseline()[1].total_cmp(&b.baseline()[1])).unwrap();
    let p = &pdfcraft_model::pages(document)[0];
    let b = crate::overlay::displayed_box(p, document, top.rect).unwrap();
    ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
}
fn flat(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn inserted_text_is_page_text_searchable_editable_and_undone_exactly() {
    let (fixture, mut h) = page();
    let original = h.bytes();
    let h0 = digest(&original);
    let answer = insert(&mut h, 20., 30., SENTENCE, json!({})).unwrap();
    assert_eq!(answer["revision"], 1, "{answer}");
    assert_eq!(answer["inserted"]["rows"], 2, "{answer}");
    let after = h.bytes();
    assert!(after.starts_with(&fixture_original(&fixture)), "an incremental update keeps the original bytes");
    let d = document(&h);
    let added = inserted(&d);
    assert_eq!(added.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["alpha beta gamma delta epsilon", "zeta eta theta iota kappa"]);
    assert!(added.iter().all(|r| r.1 == "F1" && (r.2 - 10.).abs() < 0.01 && (r.3 - 20.).abs() < 0.5 && r.4 <= 182.01), "{added:?}");
    // The existing text did not move.
    assert!(rows(&d).iter().any(|r| r.0 == "existing line" && (r.3 - 20.).abs() < 0.5));

    // Probe and search find the letters.
    let (x, y) = click(&d);
    let probed = h.sessions.text_read(&h.id, "probe_text", &params(json!({"page": 0, "x": x, "y": y})), None).unwrap();
    assert_eq!(probed["found"], true, "{probed}");
    assert_eq!(probed["text"], "alpha beta gamma delta epsilon");
    let found = h.sessions.text_read(&h.id, "search_page", &params(json!({"page_no": 0, "query": "gamma"})), None).unwrap();
    assert_eq!(found["quads"].as_array().map(Vec::len), Some(1), "{found}");

    // The ordinary paragraph path reads it as one paragraph and grows it by a row.
    let offered = crate::reflow::describe(&d, 0, x, y, None).unwrap();
    assert_eq!(flat(offered["text"].as_str().unwrap()), SENTENCE);
    let longer = format!("{SENTENCE} lambda mu nu xi omicron");
    let state = h.state();
    let edit = json!({"kind": "text.reflow", "page": 0, "x": x, "y": y, "new_text": longer, "allow_growth": true,
        "geo": state["pages"][0]["geo"]});
    h.edit(state["revision"].as_u64().unwrap(), edit).unwrap();
    let d = document(&h);
    assert_eq!(inserted(&d).len(), 3, "{:?}", inserted(&d));
    assert_eq!(flat(crate::reflow::describe(&d, 0, x, y, None).unwrap()["text"].as_str().unwrap()), longer);

    // Save and reopen: the block is still ordinary text in a new session.
    let (_again, reopened) = open(h.bytes());
    let d = document(&reopened);
    let (x, y) = click(&d);
    assert_eq!(flat(crate::reflow::describe(&d, 0, x, y, None).unwrap()["text"].as_str().unwrap()), longer);

    // Undo both steps: the first state, then the original bytes exactly.
    h.history("undo");
    assert_eq!(inserted(&document(&h)).len(), 2);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), h0);
    assert_eq!(h.bytes(), original);
    h.history("redo");
    assert_eq!(inserted(&document(&h)).len(), 2);
}
fn fixture_original(fixture: &Fixture) -> Vec<u8> {
    std::fs::read(&fixture.source).unwrap()
}

#[test]
fn rows_wrap_around_a_thing_at_the_right_and_stop_at_the_page_margin() {
    let (_fixture, mut h) = page();
    // Starting at 100, the row would run into "RIGHT" at 150: the width stops short of it.
    insert(&mut h, 100., 70., "aa bb cc dd ee ff", json!({})).unwrap();
    let added = inserted(&document(&h));
    assert_eq!(added.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["aa bb cc", "dd ee ff"]);
    assert!(added.iter().all(|r| r.4 <= 145.01), "{added:?}");
    // Far from anything, a long sentence stops at the right margin (200 - 18).
    insert(&mut h, 20., 110., "aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj", json!({})).unwrap();
    let d = document(&h);
    assert!(rows(&d).iter().all(|r| r.4 <= 182.01), "{:?}", rows(&d));
    assert!(rows(&d).iter().any(|r| r.0.starts_with("aaaa bbbb")));
}

#[test]
fn a_clash_a_missing_glyph_a_missing_font_or_no_room_refuse_and_change_nothing() {
    let (_fixture, mut h) = page();
    let before = (h.state(), h.bytes());
    let cases = [
        // On top of "RIGHT" (displayed y 75 is native 125), and over the existing line.
        (json!({"x": 152, "y": 75, "text": "word"}), "insert_overlap"),
        (json!({"x": 22, "y": 15, "text": "word"}), "insert_overlap"),
        // Two rows that need the page below its bottom edge.
        (json!({"x": 20, "y": 197, "text": "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen"}), "insert_no_room"),
        // A word wider than the space.
        (json!({"x": 20, "y": 30, "text": "w".repeat(80)}), "insert_no_room"),
        // A font the page does not have, and one that cannot draw the text.
        (json!({"x": 20, "y": 30, "text": "word", "font": "F9"}), "source_font_unavailable"),
        (json!({"x": 20, "y": 30, "text": "\u{4f60}\u{597d}", "font": "F1"}), "missing_glyph"),
    ];
    for (extra, reason) in cases {
        let text = extra["text"].as_str().unwrap().to_owned();
        let e = insert(&mut h, extra["x"].as_f64().unwrap(), extra["y"].as_f64().unwrap(), &text, extra.clone()).unwrap_err();
        assert_eq!(&*e.reason, reason, "{text:.20}: {e:?}");
        assert_eq!((h.state(), h.bytes()), before, "{reason} must change nothing");
    }
    // Input checks.
    for text in ["", "   ", "tab\there"] {
        let e = insert(&mut h, 20., 30., text, json!({})).unwrap_err();
        assert_eq!(e.code, dfv_pdf_protocol::errors::INVALID_ARGUMENT, "{text:?}");
    }
    let e = insert(&mut h, 20., 30., "word", json!({"font_class": "fancy"})).unwrap_err();
    assert_eq!(e.code, dfv_pdf_protocol::errors::INVALID_ARGUMENT);
    let e = insert(&mut h, 500., 30., "word", json!({})).unwrap_err();
    assert_eq!(e.code, dfv_pdf_protocol::errors::INVALID_ARGUMENT);
    assert_eq!((h.state(), h.bytes()), before);
}

#[test]
fn a_text_with_no_page_font_that_draws_it_offers_a_face_and_writes_it_once_accepted() {
    // No fonts at all: the offer is the bundled face.
    let (_fixture, mut h) = open(pdf_custom("", "<< >>", "0.5 w 20 60 m 180 60 l S"));
    let original = h.bytes();
    let refused = insert(&mut h, 20., 40., "Hello world", json!({"font_size": 12})).unwrap_err();
    assert_eq!(&*refused.reason, "fallback_not_accepted", "{refused:?}");
    assert_eq!(h.bytes(), original);
    let id = refused.details["fallback"]["id"].as_str().unwrap().to_owned();
    let answer = insert(&mut h, 20., 40., "Hello world", json!({"font_size": 12, "accept_fallback": id})).unwrap();
    assert_eq!(answer["revision"], 1, "{answer}");
    assert_eq!(answer["fallback"]["id"], id.as_str());
    let d = document(&h);
    let lines = crate::text_edit::source_lines(&d, 0).unwrap();
    assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["Hello world"]);
    // A second block in the same face needs no new offer: the page now has a font that draws it.
    insert(&mut h, 20., 80., "Second block", json!({"font_size": 12})).unwrap();
    assert_eq!(crate::text_edit::source_lines(&document(&h), 0).unwrap().len(), 2);
    // Re-edit it as ordinary text after reopening.
    let (_again, reopened) = open(h.bytes());
    let d = document(&reopened);
    let line = crate::text_edit::source_lines(&d, 0).unwrap().into_iter().find(|l| l.text == "Hello world").unwrap();
    let b = crate::overlay::displayed_box(&pdfcraft_model::pages(&d)[0], &d, line.rect).unwrap();
    let p = crate::reflow::describe(&d, 0, (b[0] + b[2]) / 2., (b[1] + b[3]) / 2., None).unwrap();
    assert_eq!(flat(p["text"].as_str().unwrap()), "Hello world");
    h.history("undo");
    h.history("undo");
    assert_eq!(h.bytes(), original, "undo restores the original bytes");
}

#[test]
fn pages_it_cannot_place_text_on_safely_refuse() {
    // A rotated page, and content that leaves a graphics state open.
    for bytes in [
        pdf_custom("/Rotate 90", &font(), PAGE),
        pdf_custom("", &font(), "q 1 0 0 1 5 5 cm BT /F1 10 Tf 20 180 Td (open state) Tj ET"),
    ] {
        let (_fixture, mut h) = open(bytes);
        let before = (h.state(), h.bytes());
        let e = insert(&mut h, 20., 30., "word", json!({})).unwrap_err();
        assert!(e.reason.starts_with("insert_"), "{e:?}");
        assert_eq!((h.state(), h.bytes()), before);
    }
}

/// The one line of the page as `(text, left, right)`.
fn only_line(h: &Harness) -> (String, f64, f64) {
    let lines = crate::text_edit::source_lines(&document(h), 0).unwrap();
    assert_eq!(lines.len(), 1, "{:?}", lines.iter().map(|l| &l.text).collect::<Vec<_>>());
    (lines[0].text.clone(), lines[0].rect[0], lines[0].rect[2])
}
fn replace(h: &mut Harness, new_text: &str) -> Result<Value, ErrorBody> {
    let d = document(h);
    let line = crate::text_edit::source_lines(&d, 0).unwrap().remove(0);
    let b = crate::overlay::displayed_box(&pdfcraft_model::pages(&d)[0], &d, line.rect).unwrap();
    let state = h.state();
    let command = json!({"kind": "text.replace", "page": 0, "x": (b[0] + b[2]) / 2., "y": (b[1] + b[3]) / 2.,
        "new_text": new_text, "geo": state["pages"][0]["geo"]});
    h.edit(state["revision"].as_u64().unwrap(), command)
}

// Right-to-left, Devanagari and Thai end-to-end edits are not covered: no bundled face holds those scripts.
#[test]
fn shaped_text_keeps_its_logical_reading_through_reopen_and_a_second_edit() {
    let (_fixture, mut h) = open(pdf_custom("", "<< >>", "0.5 w 20 60 m 180 60 l S"));
    let original = h.bytes();
    let text = "x\u{301} office";
    let refused = insert(&mut h, 20., 40., text, json!({"font_size": 12})).unwrap_err();
    assert_eq!(&*refused.reason, "fallback_not_accepted", "{refused:?}");
    assert_eq!(h.bytes(), original);
    let id = refused.details["fallback"]["id"].as_str().unwrap().to_owned();
    insert(&mut h, 20., 40., text, json!({"font_size": 12, "accept_fallback": id})).unwrap();
    assert_eq!(only_line(&h).0, text);
    let left = only_line(&h).1;
    let found = h.sessions.text_read(&h.id, "search_page", &params(json!({"page_no": 0, "query": "office"})), None).unwrap();
    assert_eq!(found["quads"].as_array().map(Vec::len), Some(1), "{found}");

    let (_again, mut reopened) = open(h.bytes());
    let second = "q\u{323} offices";
    replace(&mut reopened, second).unwrap();
    let (read, x0, _) = only_line(&reopened);
    assert_eq!(read, second);
    assert!((x0 - left).abs() < 0.5, "a left-to-right line keeps its left edge");

    // A third edit, to plain text, on the line the second one wrote.
    let (_again, mut third) = open(reopened.bytes());
    replace(&mut third, "plain again").unwrap();
    assert_eq!(only_line(&third).0, "plain again");
}

#[test]
fn shaped_text_refusals_change_nothing() {
    let (_fixture, mut h) = page();
    let before = (h.state(), h.bytes());
    for (text, reason) in [
        ("abc\u{200f}", "text_shaping_bidi_mixed"),
        ("שלום नमस्ते", "text_shaping_bidi_mixed"),
        // Tests see no installed fonts, and no bundled face holds Hebrew.
        ("שלום", "fallback_unavailable"),
    ] {
        let e = insert(&mut h, 20., 30., text, json!({})).unwrap_err();
        assert_eq!(&*e.reason, reason, "{text}: {e:?}");
        assert_eq!((h.state(), h.bytes()), before);
    }
}

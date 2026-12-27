//! Notes like macOS Preview's: an optional RGB colour, and a note placed at a point of a page with no text
//! selection. Run over the real session registry: undo, export and reopen keep the note; bad requests change nothing.
use crate::annotations::{dict_for, entries, numbers, text};
use crate::formula_tests::{Fixture, Harness, params, pdf_custom};
use crate::session::Sessions;
use crate::verify::digest;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::Document;
use serde_json::{Value, json};
use std::sync::Arc;

const FONT: &str = "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";

fn open() -> (Fixture, Harness) {
    let pdf = pdf_custom("", FONT, "BT /F1 24 Tf 20 100 Td (Hello) Tj ET");
    let fixture = Fixture::from_bytes(pdf);
    let mut sessions = Sessions::default();
    let opened = sessions
        .open(&params(json!({"source_path": fixture.source})))
        .unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    (fixture, Harness { sessions, id })
}

fn note(h: &Harness, extra: Value) -> Value {
    let mut command = json!({"kind": "annot.note", "page": 0, "contents": "hello",
        "geo": h.state()["pages"][0]["geo"]});
    for (key, value) in extra.as_object().unwrap() {
        command[key] = value.clone();
    }
    command
}

/// (Subtype, /C, /Rect, /Contents) of every Text annotation on page 0 (each note also gets a Popup).
fn notes(bytes: &[u8]) -> Vec<(String, Vec<f64>, Vec<f64>, String)> {
    let document = Document::open(Arc::new(bytes.to_vec())).unwrap();
    let page = &pdfcraft_model::pages(&document)[0];
    entries(&document, page)
        .unwrap()
        .iter()
        .map(|o| dict_for(&document, o).unwrap())
        .filter(|d| d.name(b"Subtype") == Some(b"Text"))
        .map(|d| {
            (
                "Text".to_owned(),
                numbers(&document, &d, b"C").unwrap(),
                numbers(&document, &d, b"Rect").unwrap(),
                text(&document, &d, b"Contents").unwrap(),
            )
        })
        .collect()
}

fn refusal(h: &mut Harness, extra: Value) -> ErrorBody {
    let before = (h.state(), h.bytes());
    let error = h.edit(0, note(h, extra)).unwrap_err();
    assert_eq!((h.state(), h.bytes()), before, "a refused note changes nothing");
    error
}

#[test]
fn a_note_at_a_point_keeps_its_colour_through_undo_export_and_reopen() {
    let (fixture, mut h) = open();
    let h0 = digest(&h.bytes());
    // blank area: no text near (150, 40); display y runs down, so the icon hangs below the click
    let answer = h
        .edit(0, note(&h, json!({"x": 150, "y": 40, "color": [0.2, 0.4, 0.9]})))
        .unwrap();
    assert_eq!(answer["revision"], 1, "{answer}");
    let after = h.bytes();
    let h1 = digest(&after);
    let found = notes(&after);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].0, "Text");
    assert_eq!(found[0].1, [0.2, 0.4, 0.9]);
    assert_eq!(found[0].2, [150.0, 140.0, 170.0, 160.0], "20 pt icon, top left at the click");
    assert_eq!(found[0].3, "hello");

    h.history("undo");
    assert_eq!(digest(&h.bytes()), h0);
    assert!(notes(&h.bytes()).is_empty());
    h.history("redo");
    assert_eq!(digest(&h.bytes()), h1);

    let destination = fixture.dir.join("exported.pdf");
    let revision = h.state()["revision"].as_u64();
    h.sessions
        .export_verified(&h.id, revision, &params(json!({"destination": destination})), None)
        .unwrap();
    let exported = std::fs::read(&destination).unwrap();
    assert_eq!(digest(&exported), h1);
    let mut fresh = Sessions::default();
    let reopened = fresh
        .open(&params(json!({"source_path": destination})))
        .unwrap();
    let bytes = fresh
        .verified_bytes(reopened["session_id"].as_str().unwrap())
        .unwrap()
        .1
        .to_vec();
    assert_eq!(notes(&bytes), found);
}

#[test]
fn the_icon_is_clamped_inside_the_page() {
    let (_fixture, mut h) = open();
    h.edit(0, note(&h, json!({"x": 200, "y": 200}))).unwrap();
    // 200 x 200 page: the icon moves back so that all of it stays on the page
    assert_eq!(notes(&h.bytes())[0].2, [180.0, 0.0, 200.0, 20.0]);
}

#[test]
fn a_note_preserves_integral_real_page_geometry() {
    let pdf = pdf_custom("/CropBox [0.0 0.0 200.0 200.0]", FONT, "BT /F1 24 Tf 20 100 Td (Hello) Tj ET");
    let fixture = Fixture::from_bytes(pdf);
    let mut sessions = Sessions::default();
    let opened = sessions.open(&params(json!({"source_path": fixture.source}))).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    let mut h = Harness { sessions, id };
    h.edit(0, note(&h, json!({"x": 150, "y": 40}))).unwrap();
    let bytes = h.bytes();
    let document = Document::open(Arc::new(bytes.clone())).unwrap();
    let page = &pdfcraft_model::pages(&document)[0];
    assert_eq!(page.display_size(&document), (200.0, 200.0));
    assert_eq!(notes(&bytes).len(), 1);
}

#[test]
fn a_text_anchored_note_keeps_its_place_and_default_colour_and_takes_a_colour() {
    let (_fixture, mut h) = open();
    let anchored = json!({"rects": [[15.0, 75.0, 120.0, 110.0]], "selection_kind": "text"});
    h.edit(0, note(&h, anchored.clone())).unwrap();
    let mut with_colour = anchored;
    with_colour["color"] = json!([1.0, 0.0, 0.5]);
    h.edit(1, note(&h, with_colour)).unwrap();
    let found = notes(&h.bytes());
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].1, [1.0, 1.0, 0.0], "no colour: the old yellow");
    assert_eq!(found[1].1, [1.0, 0.0, 0.5]);
    assert_eq!(found[0].2, found[1].2, "both sit at the selection start");
    assert_eq!(found[0].2[0], 15.0);
}

#[test]
fn bad_notes_are_refused_and_change_nothing() {
    let (_fixture, mut h) = open();
    for (extra, reason) in [
        (json!({"x": 250, "y": 40}), "unsupported_selection"),
        (json!({"x": 50, "y": -1}), "unsupported_selection"),
        (json!({"x": 50}), "unsupported_selection"),
        (json!({"x": 50, "y": 40, "color": [0.2, 0.4]}), ""),
        (json!({"x": 50, "y": 40, "color": [0.2, 0.4, 1.5]}), ""),
        (json!({"x": 50, "y": 40, "contents": ""}), "empty_note"),
        // a text selection still has to cover text and say so
        (
            json!({"rects": [[150.0, 20.0, 190.0, 50.0]], "selection_kind": "text"}),
            "unsupported_selection",
        ),
        (json!({"rects": [[15.0, 75.0, 120.0, 110.0]]}), "unsupported_selection"),
    ] {
        let e = refusal(&mut h, extra.clone());
        if !reason.is_empty() {
            assert_eq!(&*e.reason, reason, "{extra}: {e:?}");
        }
    }
}

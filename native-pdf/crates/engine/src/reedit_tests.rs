//! Repeated editing of one slide paragraph over the real session registry: ten edits in a row (each taken
//! back), a save and reopen halfway. The column keeps its width, the wording typed back returns to its first
//! line breaks, and a raised sign at the end of a row stays in the offered text and on the page.
use crate::formula_tests::{Fixture, Harness, params, pdf_custom};
use crate::session::Sessions;
use pdfcraft_cos::Document;
use serde_json::json;
use std::sync::Arc;

fn font() -> String {
    let widths = vec!["500"; 256].join(" ");
    format!("<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >> >>")
}

/// Three short rows of 10 pt type at 5 pt per character, left at 20, longest row ending at 140, with an
/// equation standing beside them at 165.
const ROWS: [&str; 3] = ["aaaa bbbb cccc dddd eeee", "ffff gggg hhhh iiiii", "jjjj kkkk llll"];
const EQUATION: &str = "BT /F1 10 Tf 165 152 Td (E = m c) Tj ET";
/// The same, with a registered sign raised and small at the end of the second row.
fn content(raised: bool) -> String {
    let rows = ROWS.map(str::to_owned);
    let second = if raised { format!("{} CHIPS", &rows[1][..rows[1].len() - 6]) } else { rows[1].clone() };
    // "ffff gggg hhhh CHIPS" is 20 characters, as the plain row is.
    let sign = if raised { "BT /F1 6 Tf 1 0 0 1 120 162 Tm (\\256) Tj ET " } else { "" };
    format!(
        "BT /F1 10 Tf 12 TL 20 170 Td ({}) Tj T* ({second}) Tj T* ({}) Tj ET {sign}{EQUATION}",
        rows[0], rows[2]
    )
}

fn open(bytes: Vec<u8>) -> (Fixture, Harness) {
    let fixture = Fixture::from_bytes(bytes);
    let mut sessions = Sessions::default();
    let opened = sessions.open(&params(json!({"source_path": fixture.source}))).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    (fixture, Harness { sessions, id })
}
fn document(h: &Harness) -> Document {
    Document::open(Arc::new(h.bytes())).unwrap()
}
/// The centre of the first row as the editor clicks it.
fn click(document: &Document) -> (f64, f64) {
    let lines = crate::text_edit::source_lines(document, 0).unwrap();
    let page = &pdfcraft_model::pages(document)[0];
    let top = lines.iter().filter(|l| l.rect[0] < 100.).max_by(|a, b| a.baseline()[1].total_cmp(&b.baseline()[1])).unwrap();
    let b = crate::overlay::displayed_box(page, document, top.rect).unwrap();
    ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
}
/// What the editor is offered: the text and the width of the column.
fn offered(h: &Harness) -> (String, f64) {
    let d = document(h);
    let (x, y) = click(&d);
    let p = crate::reflow::describe(&d, 0, x, y, None).unwrap();
    (p["text"].as_str().unwrap().to_owned(), p["column_width"].as_f64().unwrap())
}
/// The rows of the paragraph as `(left, right, text)`, top to bottom (the equation is not among them).
fn rows(h: &Harness) -> Vec<(f64, f64, String)> {
    let d = document(h);
    let mut lines = crate::text_edit::source_lines(&d, 0).unwrap();
    lines.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]));
    lines
        .iter()
        .filter(|l| !l.text.starts_with("E ="))
        .map(|l| ((l.rect[0] * 10.).round() / 10., (l.rect[2] * 10.).round() / 10., l.text.clone()))
        .collect()
}
/// One edit as the editor sends it: without growth, then allowed to grow. The refusal when both fail.
fn edit(h: &mut Harness, text: &str) -> Result<(), String> {
    let (x, y) = click(&document(h));
    let mut last = String::new();
    for grow in [false, true] {
        let state = h.state();
        let command = json!({"kind":"text.reflow","page":0,"x":x,"y":y,"new_text":text,"allow_growth":grow,
            "geo":state["pages"][0]["geo"]});
        match h.edit(state["revision"].as_u64().unwrap(), command) {
            Ok(_) => return Ok(()),
            Err(e) => last = e.reason.to_string(),
        }
    }
    Err(last)
}
fn flat(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// Ten edits as `reedit.py` makes them: a change, then the first wording back, five times.
fn plan(text: &str) -> Vec<(&'static str, String)> {
    let w = |from: &str, to: &str| text.replacen(from, to, 1);
    vec![
        ("longer", w("bbbb", "bbbbbb")),
        ("back 1", text.to_owned()),
        ("shorter", w("bbbb", "bbb")),
        ("back 2", text.to_owned()),
        ("another word", w("hhhh", "hhhhhh")),
        ("back 3", text.to_owned()),
        ("words added", w("bbbb", "bbbb hhhh")),
        ("back 4", text.to_owned()),
        ("word removed", w("bbbb ", "")),
        ("back 5", text.to_owned()),
    ]
}

fn repeat(raised: bool) {
    let (_fixture, mut h) = open(pdf_custom("", &font(), &content(raised)));
    let (first, width) = offered(&h);
    let home = rows(&h);
    assert_eq!(home.len(), 3 + usize::from(raised), "{home:?}");
    let mut reopened = None;
    for (n, (what, text)) in plan(&first).into_iter().enumerate() {
        if n == 5 {
            // Save and reopen: the next edit begins in a new session on the saved bytes.
            let saved = open(h.bytes());
            reopened = Some(saved.0);
            h = saved.1;
        }
        edit(&mut h, &text).unwrap_or_else(|e| panic!("{what}: refused: {e}"));
        let (now, w) = offered(&h);
        assert_eq!(flat(&now), flat(&text), "{what}: the offered text");
        assert!((w - width).abs() < 0.05, "{what}: the column is {w} wide, it was {width}");
        let rows = rows(&h);
        assert!(rows.iter().all(|r| r.1 <= 140.2), "{what}: a row passes the column: {rows:?}");
        if raised {
            assert!(now.contains("CHIPS\u{ae}"), "{what}: the raised sign is offered: {now}");
            assert!(rows.iter().map(|r| r.2.as_str()).collect::<String>().contains('\u{ae}'), "{what}: and on the page: {rows:?}");
        }
        if what.starts_with("back") {
            assert_eq!(rows, home, "{what}: the first wording keeps its first breaks");
        }
    }
    drop(reopened);
}

#[test]
fn a_short_paragraph_keeps_its_column_and_its_breaks_through_ten_edits() {
    repeat(false);
}

#[test]
fn a_raised_sign_ending_a_row_stays_through_ten_edits() {
    repeat(true);
}

/// A grey patch behind the first row is no reason to refuse an edit of the last row, or taking it back:
/// only the rows that differ from the first wording are set again.
#[test]
fn taking_back_an_edit_leaves_the_rows_above_it_alone() {
    let patch = "0.8 g 60 171 40 8 re f 0 g ";
    let (_fixture, mut h) = open(pdf_custom("", &font(), &format!("{patch}{}", content(false))));
    let (first, _) = offered(&h);
    let home = rows(&h);
    edit(&mut h, &first.replacen("llll", "llllll", 1)).unwrap_or_else(|e| panic!("last row: refused: {e}"));
    edit(&mut h, &first).unwrap_or_else(|e| panic!("back: refused: {e}"));
    assert_eq!(flat(&offered(&h).0), flat(&first));
    assert_eq!(rows(&h), home, "the first wording keeps its first breaks");
}

/// A slide title: a heading in another face, then two kerned rows (words parted by `TJ` gaps) set tight under
/// it, and a footer after them in the stream. Once "Large " is taken out, the second row ends where the heading does.
fn title() -> Vec<u8> {
    let widths = vec!["500"; 256].join(" ");
    let face = |name: &str| format!("/{name} << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>");
    let fonts = format!("<< /Font << {} {} >> >>", face("F1"), face("F2"));
    let content = "BT /F2 10 Tf 82.5 150 Td [(Topic)-500(55)] TJ /F1 10 Tf -30 -12.5 Td [(Broad)-500(simple)-500(theory)] TJ \
        -25 -12.5 Td [(Questions)-500(of)-500(number)-500(crunching)] TJ ET BT /F1 8 Tf 20 90 Td [(Footer)-400(words)] TJ ET";
    pdf_custom("", &fonts, content)
}

/// The two rows of the title are set by the rows writer, and once it has, the block writer must not take
/// over and refuse the next edit for the heading's ink in its wider region: the first wording typed back
/// leaves the title as editable as it was.
#[test]
fn a_title_taken_back_can_be_edited_again() {
    let (_fixture, mut h) = open(title());
    let click = |h: &Harness| {
        let d = document(h);
        let lines = crate::text_edit::source_lines(&d, 0).unwrap();
        let line = lines.iter().find(|l| l.text.contains("theory")).unwrap();
        let b = crate::overlay::displayed_box(&pdfcraft_model::pages(&d)[0], &d, line.rect).unwrap();
        ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
    };
    let text = |h: &Harness| {
        let (x, y) = click(h);
        crate::reflow::describe(&document(h), 0, x, y, None).unwrap()["text"].as_str().unwrap().to_owned()
    };
    let set = |h: &mut Harness, new: &str| -> Result<(), String> {
        let (x, y) = click(h);
        let mut last = String::new();
        for grow in [false, true] {
            let state = h.state();
            let command = json!({"kind":"text.reflow","page":0,"x":x,"y":y,"new_text":new,"allow_growth":grow,"geo":state["pages"][0]["geo"]});
            match h.edit(state["revision"].as_u64().unwrap(), command) {
                Ok(_) => return Ok(()),
                Err(e) => last = e.reason.to_string(),
            }
        }
        Err(last)
    };
    let first = text(&h);
    assert_eq!(flat(&first), "Broad simple theory Questions of number crunching");
    for (what, new) in [
        ("longer", first.replacen("Broad", "Broade", 1)),
        ("back 1", first.clone()),
        ("shorter", first.replacen("Broad", "Broa", 1)),
        ("back 2", first.clone()),
        ("another word", first.replacen("simple", "simplee", 1)),
        ("back 3", first.clone()),
        ("word removed", first.replacen("Broad ", "", 1)),
        ("back 4", first.clone()),
    ] {
        set(&mut h, &new).unwrap_or_else(|e| panic!("{what}: refused: {e}"));
        assert_eq!(flat(&text(&h)), flat(&new), "{what}: the offered text");
    }
}

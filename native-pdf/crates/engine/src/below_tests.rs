//! Making room by moving what is below a longer paragraph: synthetic pages, the real writers, the real
//! session (undo, redo), and the refusals that must change nothing.
use crate::annotations::{dict_for, entries, numbers};
use crate::below::{Band, scan_for_tests, shift};
use crate::formula_tests::{Fixture, Harness, params};
use crate::below::Moving;
use crate::session::Sessions;
use crate::transaction::Mutation;
use crate::verify::digest;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object};
use serde_json::{Value, json};
use std::sync::Arc;

pub(crate) const PARAGRAPH: &str = "BT /F1 12 Tf 14 TL 20 250 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj T* (aaaa bbbb cccc dddd eeee fff) Tj \
    T* (aaaa bbbb cccc dddd eeee fff) Tj T* (aaaa bbbb) Tj ET\n";
/// Text, a picture with a rule and a caption below the paragraph; the other column and the footer beside and under it.
pub(crate) const BELOW: &str = "BT /F1 12 Tf 20 186 Td (below one) Tj 0 -14 Td (below two) Tj ET\n\
    q 40 0 0 30 20 120 cm /Im Do Q\n0.5 w 20 112 m 120 112 l S\nBT /F1 12 Tf 20 96 Td (caption) Tj ET\n\
    BT /F1 12 Tf 260 250 Td (right top) Tj 0 -64 Td (right low) Tj ET\n";
pub(crate) const FOOTER: &str = "BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n";
pub(crate) const LONGER: &str = "aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb cccc dddd eeee fff aaaa bbbb cccc dddd eeee fff aaaa bbbb \
    pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz";
pub(crate) const SHORT: &str = "aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb cccc dddd eeee fff aaaa bbbb cccc dddd eeee fff aaaa bbbb";

/// A 400x300 page with `content`, a link and a note, an image, and destinations (one into the part that moves).
pub(crate) fn pdf(content: &str) -> Vec<u8> {
    pdf_with_image(content, 1, &[0x80])
}
/// `pdf` with the image `/Im` a gray bitmap of `width` columns.
pub(crate) fn pdf_with_image(content: &str, width: usize, gray: &[u8]) -> Vec<u8> {
    let widths = "500 ".repeat(256);
    let font = format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>"
    );
    let objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Dests 8 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Annots [5 0 R 6 0 R] /Resources << /Font << /F1 {font} >> /XObject << /Im 7 0 R >> >> /Contents 4 0 R >>"
        )
        .into_bytes(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()).into_bytes(),
        b"<< /Type /Annot /Subtype /Link /Rect [20 183 80 196] /Border [0 0 0] /A << /S /URI /URI (http://example.com) >> >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [100 170 118 188] /Contents (note) /C [1 1 0] /F 4 >>".to_vec(),
        [
            format!(
                "<< /Type /XObject /Subtype /Image /Width {width} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Length {} >>\nstream\n",
                gray.len() / width,
                gray.len()
            )
            .into_bytes(),
            gray.to_vec(),
            b"\nendstream".to_vec(),
        ]
        .concat(),
        b"<< /below [3 0 R /XYZ 20 200 null] /top [3 0 R /XYZ 20 270 null] /fit [3 0 R /FitH 150] >>".to_vec(),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![];
    for (n, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", n + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes(),
    );
    out
}
pub(crate) fn page(content: &str) -> Vec<u8> {
    pdf(&format!("{PARAGRAPH}{BELOW}{FOOTER}{content}"))
}
pub(crate) fn open(bytes: &[u8]) -> Document {
    Document::open(Arc::new(bytes.to_vec())).unwrap()
}
pub(crate) fn reopen(document: &Document) -> Document {
    open(&pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default()).unwrap())
}
/// The displayed centre of the first row of the paragraph.
fn click(document: &Document) -> (f64, f64) {
    let lines = crate::text_edit::source_lines(document, 0).unwrap();
    let line = lines.iter().find(|l| l.text.starts_with("aaaa")).unwrap();
    let p = pdfcraft_model::pages(document).remove(0);
    let b = crate::overlay::displayed_box(&p, document, line.rect).unwrap();
    ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
}
fn command(document: &Document, text: &str, grow: bool, below: bool) -> Value {
    let (x, y) = click(document);
    json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":grow,"allow_move_below":below})
}
/// Applying a prepared edit makes it a second time, which must give the bytes that were previewed.
pub(crate) fn same_twice(document: &Document, mutation: &Moving, first: &Document) {
    let bytes = |d: &Document| pdfcraft_cos::write_incremental(d, &pdfcraft_cos::SaveOptions::default()).unwrap();
    let mut again = document.clone();
    mutation.apply(&mut again, None).unwrap();
    assert!(bytes(first) == bytes(&again), "the same edit gave another file");
}
/// Edit the paragraph; the reopened page, the staged answer and the check's verdict.
pub(crate) fn edit(document: &Document, text: &str, grow: bool, below: bool) -> Result<(Document, Option<crate::transaction::Staged>), ErrorBody> {
    let command = command(document, text, grow, below);
    let mutation = Moving::parse(document, command.as_object().unwrap(), None, false)?;
    let mut out = document.clone();
    let staged = mutation.apply(&mut out, None)?;
    same_twice(document, &mutation, &out);
    let after = reopen(&out);
    mutation.check(document, &after)?;
    Ok((after, staged))
}
/// (text, baseline y, x) of every row of the page, top to bottom.
pub(crate) fn rows(document: &Document) -> Vec<(String, f64, f64)> {
    let mut rows = crate::text_edit::source_lines(document, 0)
        .unwrap()
        .iter()
        .map(|l| (l.text.clone(), l.baseline()[1], l.baseline()[0]))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.total_cmp(&b.2)));
    rows
}
pub(crate) fn row<'a>(rows: &'a [(String, f64, f64)], text: &str) -> &'a (String, f64, f64) {
    rows.iter().find(|r| r.0.starts_with(text)).unwrap_or_else(|| panic!("{text}: {rows:?}"))
}
fn rects(document: &Document) -> Vec<Vec<f64>> {
    let p = pdfcraft_model::pages(document).remove(0);
    entries(document, &p)
        .unwrap()
        .iter()
        .map(|e| numbers(document, &dict_for(document, e).unwrap(), b"Rect").unwrap())
        .collect()
}
/// The destinations of the catalog's /Dests as (name, y) pairs.
fn dests(document: &Document) -> Vec<(String, f64)> {
    let root = document.dict(&document.trailer().get(b"Root").unwrap().clone()).unwrap();
    let table = document.dict(root.get(b"Dests").unwrap()).unwrap();
    table
        .iter()
        .map(|(name, v)| {
            let Some(a) = document.resolve(v).as_array().cloned() else { panic!() };
            let y = if a[1].as_name() == Some(b"FitH") { a[2].as_f64() } else { a[3].as_f64() };
            (String::from_utf8_lossy(name).into_owned(), y.unwrap())
        })
        .collect()
}
/// Boxes of the pictures and shapes of the page, top to bottom.
fn shapes(document: &Document) -> Vec<[f64; 4]> {
    let p = pdfcraft_model::pages(document).remove(0);
    let mut boxes = scan_for_tests(document, &p);
    boxes.sort_by(|a, b| b[1].total_cmp(&a[1]));
    boxes
}
pub(crate) fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}
fn moved_by(staged: &Option<crate::transaction::Staged>) -> f64 {
    staged.as_ref().unwrap().fields["moved_below"]["height"].as_f64().unwrap()
}

#[test]
fn text_a_link_a_picture_and_a_destination_move_down_by_the_added_height_and_the_rest_stays() {
    let before = open(&page(""));
    let (after, staged) = edit(&before, LONGER, true, true).unwrap();
    let h = moved_by(&staged);
    assert!(h >= 14. && (h / 14.).fract().abs() < 1e-6, "whole rows: {h}");
    let (old, new) = (rows(&before), rows(&after));
    for t in ["below one", "below two", "caption"] {
        assert!(near(row(&old, t).1 - h, row(&new, t).1), "{t} moves by {h}");
        assert!(near(row(&old, t).2, row(&new, t).2), "{t} stays in its column");
    }
    // Everything else, the other column and the footer, stays where it was.
    for t in ["right top", "right low", "page 1"] {
        assert_eq!(row(&old, t), row(&new, t));
    }
    // Pictures and bars keep their shape and their distance to the text.
    let (a, b) = (shapes(&before), shapes(&after));
    assert_eq!(a.len(), b.len());
    for (p, q) in a.iter().zip(&b) {
        assert!(near(p[1] - h, q[1]) && near(p[3] - h, q[3]) && near(p[0], q[0]) && near(p[2], q[2]), "{p:?} {q:?}");
    }
    // The link stays on its words and the note beside them; sizes are kept.
    let (old, new) = (rects(&before), rects(&after));
    for (p, q) in old.iter().zip(&new) {
        assert!(near(p[1] - h, q[1]) && near(p[3] - h, q[3]) && near(p[0], q[0]) && near(p[2], q[2]), "{p:?} {q:?}");
    }
    let link = &new[0];
    let line = crate::text_edit::source_lines(&after, 0).unwrap().into_iter().find(|l| l.text.starts_with("below one")).unwrap();
    assert!(link[1] <= line.rect[1] + 1. && link[3] >= line.rect[3] - 1., "the link covers its row: {link:?} {:?}", line.rect);
    let moved: std::collections::HashMap<_, _> = dests(&after).into_iter().collect();
    assert!(near(moved["below"], 200. - h), "{moved:?}");
    assert!(near(moved["top"], 270.) && near(moved["fit"], 150. - h), "{moved:?}");
}

#[test]
fn a_plain_box_grows_down_and_keeps_its_other_edges() {
    let rectangle = "q 0.5 w 10 198 220 65 re S Q\n";
    let bytes = pdf(&format!("{rectangle}{PARAGRAPH}{BELOW}{FOOTER}"));
    let before = open(&bytes);
    let (after, staged) = edit(&before, LONGER, true, true).unwrap();
    let h = moved_by(&staged);
    let (a, b) = (shapes(&before), shapes(&after));
    let (old, new) = (a[0], b[0]);
    assert!(near(old[0], new[0]) && near(old[2], new[2]) && near(old[3], new[3]));
    assert!(near(old[1] - h, new[1]), "{old:?} {new:?}");
    assert!(near(row(&rows(&before), "below one").1 - h, row(&rows(&after), "below one").1));
    // A box beside it that shares its border is a second cell of the row: both grow as one row.
    let initial = open(&pdf(&format!("{rectangle}q 0.5 w 230 198 150 65 re S Q {PARAGRAPH}{BELOW}{FOOTER}")));
    let (grown, staged) = edit(&initial, LONGER, true, true).unwrap();
    let h = moved_by(&staged);
    let cells = |d: &Document| {
        let mut boxes = shapes(d).into_iter().filter(|b| b[2] - b[0] > 100. && b[3] - b[1] > 60.).collect::<Vec<_>>();
        boxes.sort_by(|a, b| a[0].total_cmp(&b[0]));
        boxes
    };
    let (old, new) = (cells(&initial), cells(&grown));
    assert_eq!((old.len(), new.len()), (2, 2));
    for (p, q) in old.iter().zip(&new) {
        assert!(near(p[1] - h, q[1]) && near(p[3], q[3]) && near(p[0], q[0]) && near(p[2], q[2]), "{p:?} {q:?}");
    }
}

/// The column of a heading is only its widest row: a slightly wider word goes into the free room beside it, a much
/// longer text still wraps.
#[test]
fn a_short_text_keeps_its_breaks_in_the_free_room_beside_it() {
    let before = open(&pdf(&format!("BT /F1 12 Tf 40 250 Td (aaaa bbbbb cccc dddd) Tj 0 -14 Td (eeee ffff gggg) Tj ET\n{FOOTER}")));
    let texts = |d: &Document| rows(d).into_iter().map(|r| r.0.trim().to_owned()).take(3).collect::<Vec<_>>();
    let (after, _) = edit(&before, "aaaa bbbbbb cccc dddd eeee ffff gggg", true, true).unwrap();
    assert_eq!(texts(&after)[..2], ["aaaa bbbbbb cccc dddd", "eeee ffff gggg"]);
    let (after, _) = edit(&before, "aaaa bbbbb hhhhhhhh iiiiiiii cccc dddd eeee ffff gggg", true, true).unwrap();
    assert!(texts(&after)[0].len() < 24, "{:?}", texts(&after));
}

/// The clip ends well before the column the page would give the text, which says nothing about the text in it.
#[test]
fn text_in_a_narrow_polygon_clip_is_edited_up_to_its_edge() {
    let before = open(&pdf(&format!("q 40 140 m 220 140 l 240 155 l 220 170 l 40 170 l 20 155 l h W n\nBT /F1 12 Tf 60 150 Td (aaaa bbbbbbb cccc) Tj ET Q\n{FOOTER}")));
    edit(&before, "aaaa ddddddd cccc", false, false).unwrap();
    assert!(edit(&before, "aaaa ddddddd cccc eeee ffff gggg", false, false).is_err());
}

/// The rows stand further apart than one paragraph's lines, but not once the first cell's text has grown towards the next.
#[test]
fn a_grown_cell_is_not_read_back_as_one_with_the_row_under_it() {
    let rules = "0.5 w 20 150 m 220 150 l S 20 110 m 220 110 l S 20 70 m 220 70 l S 20 150 m 20 70 l S 220 150 m 220 70 l S 120 110 m 120 70 l S\n";
    let cells = "BT /F1 12 Tf 26 130 Td (head) Tj ET\nBT /F1 12 Tf 26 90 Td (low) Tj ET\nBT /F1 12 Tf 126 90 Td (right) Tj ET\n";
    let before = open(&pdf(&format!("{rules}{cells}{FOOTER}")));
    let long = "head aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj kkkk llll mmmm nnnn oooo pppp";
    let command = json!({"page": 0, "x": 30., "y": 166., "new_text": long, "allow_growth": true, "allow_move_below": true});
    let mutation = Moving::parse(&before, command.as_object().unwrap(), None, false).unwrap();
    let mut out = before.clone();
    let staged = mutation.apply(&mut out, None).unwrap();
    same_twice(&before, &mutation, &out);
    let after = reopen(&out);
    mutation.check(&before, &after).unwrap();
    let (h, old, new) = (moved_by(&staged), rows(&before), rows(&after));
    for word in ["low", "right"] {
        assert!(near(row(&old, word).1 - h, row(&new, word).1), "{word}");
    }
    // Edited again, the cell is still one cell: the row under it is not taken for more of its text.
    let command = json!({"page": 0, "x": 30., "y": 166., "new_text": "head aaaa bbbb", "allow_growth": true, "allow_move_below": true});
    let again = Moving::parse(&after, command.as_object().unwrap(), None, false).and_then(|m| {
        let mut out = after.clone();
        m.apply(&mut out, None)?;
        let done = reopen(&out);
        m.check(&after, &done).map(|()| rows(&done))
    });
    let twice = again.unwrap();
    for word in ["low", "right"] {
        assert!(near(row(&new, word).1, row(&twice, word).1), "{word}: {twice:?}");
    }
}

/// Two rows of one column: the rules across the table and the sides through both rows, the paragraph in the first.
const TABLE: &str = "0.5 w 10 262 m 230 262 l S 10 198 m 230 198 l S 10 90 m 230 90 l S 10 262 m 10 90 l S 230 262 m 230 90 l S\n";

#[test]
fn a_table_row_grows_as_a_whole_when_its_cell_needs_more_height() {
    let before = open(&pdf(&format!("{TABLE}{PARAGRAPH}{BELOW}{FOOTER}")));
    // Without the consent to move what is below, the table says so by name and what it needs.
    let error = edit(&before, LONGER, true, false).unwrap_err();
    assert_eq!(error.reason, "table_growth_unsupported");
    assert_eq!(error.details["can_move_below"], json!(true));
    let (after, staged) = edit(&before, LONGER, true, true).unwrap();
    let h = moved_by(&staged);
    assert!(near(error.details["needed_height"].as_f64().unwrap(), h));
    let (a, b) = (shapes(&before), shapes(&after));
    // The sides run through the row: their top stays, their lower end goes down.
    let (sides, grown): (Vec<_>, Vec<_>) = (
        a.iter().filter(|s| s[2] - s[0] < 1. && s[3] - s[1] > 100.).collect(),
        b.iter().filter(|s| s[2] - s[0] < 1. && s[3] - s[1] > 100.).collect(),
    );
    assert_eq!((sides.len(), grown.len()), (2, 2));
    for (p, q) in sides.iter().zip(&grown) {
        assert!(near(p[1] - h, q[1]) && near(p[3], q[3]), "{p:?} {q:?}");
    }
    // The top rule stays; the rule under the row and the one at the bottom go down with what is below.
    let (a, b) = (a.iter().filter(|s| s[2] - s[0] > 200.).collect::<Vec<_>>(), b.iter().filter(|s| s[2] - s[0] > 200.).collect::<Vec<_>>());
    assert_eq!((a.len(), b.len()), (3, 3));
    assert!(near(a[0][1], b[0][1]) && near(a[1][1] - h, b[1][1]) && near(a[2][1] - h, b[2][1]));
    let (old, new) = (rows(&before), rows(&after));
    assert!(near(row(&old, "below one").1 - h, row(&new, "below one").1));
    for t in ["right top", "right low", "page 1"] {
        assert_eq!(row(&old, t), row(&new, t));
    }
}

#[test]
fn a_table_cell_that_spans_a_grid_line_is_refused_by_name_and_nothing_moves() {
    // The line between the two cells of the first row is missing there, and stands in the second row.
    let table = format!("{TABLE}0.5 w 120 90 m 120 198 l S 120 262 m 120 220 l S\n");
    let before = open(&pdf(&format!("{table}{PARAGRAPH}{BELOW}{FOOTER}")));
    let error = edit(&before, LONGER, true, true).unwrap_err();
    assert_eq!(error.reason, "table_merged_unsupported");
}

#[test]
fn prepared_move_previews_the_whole_affected_area_and_commits_once() {
    let (_fixture, mut h) = session(page(""));
    let before = h.bytes();
    let mut request = command(&open(&before), LONGER, true, false);
    request["geo"] = h.state()["pages"][0]["geo"].clone();
    request["dpi"] = json!(72);
    let err = h.sessions.prepare_edit(&h.id, request.as_object().unwrap(), None).unwrap_err();
    assert_eq!(err.details["can_move_below"], true);
    assert_eq!(h.bytes(), before);
    request["allow_move_below"] = json!(true);
    let preview = h.sessions.prepare_edit(&h.id, request.as_object().unwrap(), None).unwrap();
    let moved = &preview["moved_below"]["box"];
    let bounds = &preview["preview"]["box"];
    for i in 0..4 {
        let (a, b) = (bounds[i].as_f64().unwrap(), moved[i].as_f64().unwrap());
        assert!(if i < 2 { a <= b } else { a >= b });
    }
    assert_eq!(h.bytes(), before);
    h.sessions.commit_edit(&h.id, Some(0), None, &params(json!({"token":preview["token"],"geo":request["geo"]})), None).unwrap();
    assert_eq!(h.state()["revision"], 1);
    h.history("undo");
    assert_eq!(h.bytes(), before);
}

#[test]
fn without_consent_the_refusal_stays_and_says_that_moving_would_make_room() {
    let before = open(&page(""));
    let error = edit(&before, LONGER, true, false).unwrap_err();
    assert_eq!(error.reason, "paragraph_obstacle");
    assert_eq!(error.details["can_move_below"], json!(true));
    let (_, staged) = edit(&before, LONGER, true, true).unwrap();
    assert_eq!(error.details["needed_height"].as_f64().unwrap(), moved_by(&staged));
}

#[test]
fn a_paragraph_that_fits_the_empty_space_moves_nothing_and_is_written_as_before() {
    // Nothing below, far off: the flag changes nothing.
    let bytes = pdf(&format!("{PARAGRAPH}{FOOTER}BT /F1 12 Tf 20 96 Td (caption) Tj ET"));
    let before = open(&bytes);
    let (flagged, staged) = edit(&before, LONGER, true, true).unwrap();
    let (plain, _) = edit(&before, LONGER, true, false).unwrap();
    assert!(staged.unwrap().fields.get("moved_below").is_none());
    assert_eq!(rows(&flagged), rows(&plain));
    assert_eq!(rects(&flagged), rects(&plain));
}

#[test]
fn something_that_would_pass_the_footer_is_refused_by_name_and_nothing_moves() {
    // A footer so near that the caption cannot go down: moved bottom would pass it.
    let near_footer = pdf(&format!("{PARAGRAPH}{BELOW}BT /F1 10 Tf 190 60 Td (page 1) Tj ET"));
    let before = open(&near_footer);
    let error = edit(&before, LONGER, true, true).unwrap_err();
    assert_eq!(error.reason, "paragraph_obstacle");
    assert_eq!(error.details["below_blocked"]["reason"], json!("below_bottom_margin"));
    assert_eq!(error.details["can_move_below"], json!(false));
}

#[test]
fn objects_that_cross_the_column_or_the_end_of_the_paragraph_are_named_and_refuse() {
    for (extra, what) in [
        // A line standing across the boundary.
        ("0.5 w 200 100 m 200 220 l S\n", "graphics"),
        // Tilted text across it.
        ("BT 0 1 -1 0 150 190 Tm /F1 12 Tf (side) Tj ET\n", "rotated text"),
    ] {
        let before = open(&page(extra));
        let error = edit(&before, LONGER, true, true).unwrap_err();
        assert_eq!(error.details["below_blocked"]["reason"], json!("below_object_unclear"), "{what}");
        assert_eq!(error.details["below_blocked"]["object"], json!(what));
        // Without consent the same page is refused the old way, with the verdict that moving could not help.
        assert_eq!(edit(&before, LONGER, true, false).unwrap_err().details["can_move_below"], json!(false));
    }
    // Tilted text wholly below goes down with the rest.
    let before = open(&page("BT 0 1 -1 0 150 110 Tm /F1 12 Tf (side) Tj ET\n"));
    let (after, staged) = edit(&before, LONGER, true, true).unwrap();
    assert!((row(&rows(&before), "side").1 - row(&rows(&after), "side").1 - moved_by(&staged)).abs() < 0.05);
}

#[test]
fn a_page_without_a_footer_keeps_the_margin_its_text_shows() {
    let before = open(&pdf(&format!("{PARAGRAPH}{BELOW}")));
    let (after, staged) = edit(&before, LONGER, true, true).unwrap();
    let height = moved_by(&staged);
    assert!(height > 0.);
    assert_eq!(rows(&after).len(), rows(&before).len() + (height / 14.).round() as usize);
    // Text that already runs to the page's edge leaves no margin to move into.
    let low = open(&pdf(&format!("{PARAGRAPH}{BELOW}BT /F1 10 Tf 14 TL 20 82 Td (a) Tj T* (b) Tj T* (c) Tj T* (d) Tj T* (e) Tj T* (f) Tj ET\n")));
    let error = edit(&low, LONGER, true, true).unwrap_err();
    assert_eq!(error.details["below_blocked"]["reason"], json!("below_bottom_margin"));
}

#[test]
fn a_line_that_the_moved_paragraph_would_take_in_is_never_dropped() {
    let entry = "BT /F1 12 Tf 20 250 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj 12 -14 Td (hanging words here) Tj -12 -14 Td (next entry follows it) Tj ET\n";
    let before = open(&pdf(&format!("{entry}{FOOTER}")));
    match edit(&before, &format!("{} pppp qqqq rrrr ssss tttt uuuu vvvv wwww xxxx yyyy zzzz", shown(&before, 0, "aaaa bbbb cccc dddd eeee ffff gg")), true, true) {
        Ok((after, _)) => assert!(rows(&after).iter().any(|r| r.0.contains("hanging")) && rows(&after).iter().any(|r| r.0.contains("next entry")), "{:?}", rows(&after)),
        Err(error) => assert_eq!(error.details["below_blocked"]["reason"], json!("below_unsupported"), "{error:?}"),
    }
}

#[test]
fn a_subscript_of_the_last_row_is_no_obstacle_to_moving_what_is_below() {
    // "aaaa bbbb" ends 54 wide at y 208; its subscript sits 3 lower, under the paragraph's box.
    let bytes = pdf(&format!("{PARAGRAPH}{BELOW}{FOOTER}BT /F1 8 Tf 74 205 Td (2) Tj ET\n"));
    let before = open(&bytes);
    let (after, staged) = edit(&before, &LONGER.replace("aaaa bbbb pppp", "aaaa bbbb2 pppp"), true, true).unwrap();
    assert!(moved_by(&staged) > 0.);
    assert!(rows(&after).iter().any(|r| r.0.starts_with("below one")));
}

#[test]
fn the_lower_row_of_a_matrix_beside_the_text_does_not_move_without_the_upper_one() {
    // The text stands between a matrix and nothing; the lower numbers of the matrix lie a little under its line.
    let content = "BT /F1 12 Tf 60 250 Td (aaaa bbbb cccc) Tj ET\nBT /F1 12 Tf 30 256 Td (1 2) Tj 0 -14 Td (3 4) Tj ET\n\
        BT /F1 12 Tf 20 226 Td (below the line) Tj ET\n";
    let mut document = open(&pdf(content));
    let band = Band { x: [60., 146.], top: 260.8, bottom: 247., size: 12. };
    let error = shift(&mut document, 0, &band, 14., None).err().expect("refused");
    assert_eq!(error.reason, "below_object_unclear");
}

#[test]
fn an_added_row_never_lands_against_what_is_below_it() {
    // LONGER adds rows at y 194 and 180 under the paragraph's last one at 208.
    let with = |extra: &str| open(&pdf(&format!("{PARAGRAPH}{extra}{FOOTER}")));
    let fits = |d: &Document| edit(d, LONGER, true, false);
    // A rule just under the old last row would be jumped over: it moves down with consent, or the edit is refused.
    let ruled = with("0.5 w 20 204 m 200 204 l S\n");
    assert_eq!(fits(&ruled).unwrap_err().details["can_move_below"], json!(true));
    assert!(moved_by(&edit(&ruled, LONGER, true, true).unwrap().1) > 0.);
    // Text set closer than a row under the new last row, also beside its short end.
    let close = with("BT /F1 12 Tf 150 172 Td (quote) Tj ET\n");
    assert_eq!(fits(&close).unwrap_err().reason, "paragraph_obstacle");
    // The next paragraph one row below the new last row is a normal gap.
    let next = with("BT /F1 12 Tf 20 166 Td (next words follow here) Tj ET\n");
    assert!(fits(&next).unwrap().1.unwrap().fields.get("moved_below").is_none());
}

#[test]
fn shifting_directly_moves_only_the_column_below_the_band() {
    let mut document = open(&page(""));
    let page = pdfcraft_model::pages(&document).remove(0);
    let memo = json!([{"s":[[20,186,74],[20,172,74]],"r":212,"j":false,"o":"0".repeat(64),"b":[0,2]}]);
    document.update_dict(page.obj, |d| d.set(crate::flow::MEMORY.to_vec(), crate::partial::string(serde_json::to_vec(&memo).unwrap()))).unwrap();
    let band = Band { x: [20., 212.], top: 259., bottom: 205., size: 12. };
    let done = shift(&mut document, 0, &band, 14., None).unwrap();
    assert!(done.moved >= 6, "{}", done.moved);
    let relocated = reopen(&document);
    let rows = rows(&relocated);
    let page = pdfcraft_model::pages(&relocated).remove(0);
    let pdfcraft_cos::Object::String(stored) = page.dict.get(crate::flow::MEMORY).unwrap() else { panic!("layout record disappeared") };
    let stored: Value = serde_json::from_slice(&stored.bytes).unwrap();
    assert_eq!(stored[0]["s"], json!([[20.,172.,74.],[20.,158.,74.]]));
    assert!(near(row(&rows, "below one").1, 172.) && near(row(&rows, "right low").1, 186.) && near(row(&rows, "page 1").1, 20.));
}

pub(crate) fn session(bytes: Vec<u8>) -> (Fixture, Harness) {
    let fixture = Fixture::from_bytes(bytes);
    let mut sessions = Sessions::default();
    let opened = sessions.open(&params(json!({"source_path": fixture.source}))).unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    (fixture, Harness { sessions, id })
}
pub(crate) fn reflow(h: &mut Harness, text: &str, below: bool) -> Result<Value, ErrorBody> {
    let state = h.state();
    let document = open(&h.bytes());
    let mut command = command(&document, text, true, below);
    command["kind"] = json!("text.reflow");
    command["geo"] = state["pages"][0]["geo"].clone();
    h.edit(state["revision"].as_u64().unwrap(), command)
}

#[test]
fn growing_twice_shrinking_and_undoing_each_step_restores_the_exact_bytes() {
    // Leave space for two expansions; the separate footer test covers exhausted space.
    let bytes = pdf(&format!("{PARAGRAPH}BT /F1 12 Tf 20 186 Td (below one) Tj 0 -14 Td (below two) Tj ET {FOOTER}"));
    let (_fixture, mut h) = session(bytes);
    let start = digest(&h.bytes());
    let offered = |h: &Harness| {
        let d = open(&h.bytes());
        let (x, y) = click(&d);
        crate::reflow::describe(&d, 0, x, y, None).unwrap()["text"].as_str().unwrap().split_whitespace().collect::<Vec<_>>().join(" ")
    };
    reflow(&mut h, LONGER, true).unwrap();
    assert_eq!(h.state()["revision"], 1);
    assert_eq!(offered(&h), LONGER);
    let first = digest(&h.bytes());
    assert_ne!(first, start);
    let more = format!("{LONGER} aaaa bbbb cccc");
    reflow(&mut h, &more, true).unwrap();
    assert_eq!(h.state()["revision"], 2);
    assert_eq!(offered(&h), more);
    let second = digest(&h.bytes());
    reflow(&mut h, SHORT, true).unwrap();
    assert_eq!(h.state()["revision"], 3);
    assert_eq!(offered(&h), SHORT);
    // Shorter text rewrites the paragraph alone; what moved stays where the grown paragraph put it.
    let rows = rows(&open(&h.bytes()));
    assert!(row(&rows, "below one").1 < 186. - 14., "{rows:?}");
    h.history("undo");
    assert_eq!(digest(&h.bytes()), second);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), first);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), start);
    h.history("redo");
    assert_eq!(digest(&h.bytes()), first);
    let grown = open(&h.bytes());
    assert!(pdfcraft_model::pages(&grown)[0].dict.get(crate::flow::MEMORY).is_some());
    let state = h.state();
    let revision = state["revision"].as_u64().unwrap();
    h.edit(revision, json!({"kind":"privacy.remove_hidden","categories":["metadata"],"layout":state["layout"]})).unwrap();
    assert!(pdfcraft_model::pages(&open(&h.bytes())).iter().all(|p| p.dict.get(crate::flow::MEMORY).is_none()));
}

#[test]
fn a_refused_move_changes_nothing_in_the_session() {
    let (_fixture, mut h) = session(page(""));
    let before = (h.state(), h.bytes());
    let error = reflow(&mut h, LONGER, false).unwrap_err();
    assert_eq!(error.details["can_move_below"], json!(true));
    assert_eq!((h.state(), h.bytes()), before);
}

// Continue on the next page: a two-page document whose first page is full to its footer.
const HEAD: &str = "BT /F1 10 Tf 20 285 Td (head) Tj ET\n";
const INTRO: &str = "BT /F1 12 Tf 20 250 Td (intro) Tj ET\n";
const NEXT_BODY: &str = "BT /F1 12 Tf 14 TL 20 250 Td (next one) Tj T* (next two) Tj ET\n";
const NEXT_FOOT: &str = "BT /F1 12 Tf 100 45 Td (page 2 of 2) Tj ET\n";
/// The paragraph stands low on the page, with its footer just under the room it has.
const LOW: &str = "BT /F1 12 Tf 14 TL 20 120 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj T* (aaaa bbbb cccc dddd eeee fff) Tj \
    T* (aaaa bbbb cccc dddd eeee fff) Tj T* (aaaa bbbb) Tj ET\nBT /F1 12 Tf 100 45 Td (page 1 of 2) Tj ET\n";

fn two_pages(first: &str, second: &str) -> Vec<u8> {
    let widths = "500 ".repeat(256);
    let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>");
    let page = |contents: u32| format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /Font << /F1 7 0 R >> >> /Contents {contents} 0 R >>");
    let stream = |c: &str| format!("<< /Length {} >>\nstream\n{c}\nendstream", c.len());
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>".to_owned(),
        page(4),
        stream(first),
        page(6),
        stream(second),
        font,
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![];
    for (n, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}
fn full_book(second: &str) -> Vec<u8> {
    two_pages(&format!("{HEAD}{INTRO}{LOW}"), &format!("{HEAD}{second}{NEXT_FOOT}"))
}
fn carry_command(document: &Document, text: &str, next: bool) -> Value {
    let (x, y) = click(document);
    json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true,"allow_move_below":false,"allow_next_page":next})
}
fn carry(document: &Document, text: &str, next: bool) -> Result<(Document, Option<crate::transaction::Staged>), ErrorBody> {
    let command = carry_command(document, text, next);
    let mutation = Moving::parse(document, command.as_object().unwrap(), None, false)?;
    let mut out = document.clone();
    let staged = mutation.apply(&mut out, None)?;
    same_twice(document, &mutation, &out);
    let after = reopen(&out);
    mutation.check(document, &after)?;
    Ok((after, staged))
}
/// (text, baseline y, x) of every row of page `index`, top to bottom.
fn page_rows(document: &Document, index: usize) -> Vec<(String, f64, f64)> {
    let mut rows = crate::text_edit::source_lines(document, index)
        .unwrap()
        .iter()
        .map(|l| (l.text.clone(), l.baseline()[1], l.baseline()[0]))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.2.total_cmp(&b.2)));
    rows
}
fn flat(rows: &[(String, f64, f64)], keep: impl Fn(&str) -> bool) -> String {
    rows.iter().filter(|r| keep(&r.0)).flat_map(|r| r.0.split_whitespace()).collect::<Vec<_>>().join(" ")
}

#[test]
fn the_last_rows_of_a_full_page_go_on_at_the_top_of_the_next_page_and_what_stood_there_moves_down() {
    let before = open(&full_book(NEXT_BODY));
    let (after, staged) = carry(&before, LONGER, true).unwrap();
    let info = &staged.unwrap().fields["continued_next_page"];
    let (rows, height) = (info["rows"].as_u64().unwrap() as usize, info["height"].as_f64().unwrap());
    assert!(rows >= 1 && (height / 14.).fract().abs() < 1e-6 && near(height, rows as f64 * 14.), "{info}");
    let (one, two) = (page_rows(&after, 0), page_rows(&after, 1));
    // The words are all there, in order: this page's paragraph rows, then the carried rows.
    let is_paragraph = |t: &str| t.starts_with("aaaa") || t.starts_with("pppp") || t.starts_with("qqqq") || t.contains("zzzz");
    let wanted = LONGER.split_whitespace().collect::<Vec<_>>().join(" ");
    let seen = format!("{} {}", flat(&one, is_paragraph), flat(&two, |t| !t.starts_with("head") && !t.starts_with("next") && !t.starts_with("page")));
    assert_eq!(seen.trim(), wanted);
    // This page's rows stay above the footer; the header, intro and footer are where they were.
    let (old_one, old_two) = (page_rows(&before, 0), page_rows(&before, 1));
    for t in ["head", "intro", "page 1 of 2"] {
        assert_eq!(row(&old_one, t), row(&one, t));
    }
    assert!(one.iter().filter(|r| is_paragraph(&r.0)).all(|r| r.1 >= 68. - 1e-6), "{one:?}");
    // The carried rows start where the next page's text began, at its left edge and size; its own rows follow them.
    let first = two.iter().find(|r| !["head", "next", "page"].iter().any(|p| r.0.starts_with(p))).unwrap();
    assert!(near(first.2, 20.) && near(first.1, row(&old_two, "next one").1), "{first:?}");
    for t in ["next one", "next two"] {
        assert!(near(row(&old_two, t).1 - height, row(&two, t).1) && near(row(&old_two, t).2, row(&two, t).2), "{t}: {two:?}");
    }
    assert_eq!(row(&old_two, "head"), row(&two, "head"));
    assert_eq!(row(&old_two, "page 2 of 2"), row(&two, "page 2 of 2"));
}

#[test]
fn without_consent_the_refusal_offers_the_next_page_and_changes_nothing() {
    let before = open(&full_book(NEXT_BODY));
    let error = carry(&before, LONGER, false).unwrap_err();
    assert_eq!(error.reason, "paragraph_obstacle");
    assert_eq!(error.details["can_move_below"], json!(false));
    assert_eq!(error.details["can_continue_next_page"], json!(true), "{error:?}");
    let (_, staged) = carry(&before, LONGER, true).unwrap();
    let info = &staged.unwrap().fields["continued_next_page"];
    assert_eq!(error.details["continue_rows"], info["rows"]);
    assert_eq!(error.details["continue_height"], info["height"]);
}

#[test]
fn a_next_page_that_cannot_move_down_and_a_missing_next_page_refuse_by_name() {
    // The second page is filled down to its footer, so its text has nowhere to go.
    let rows = (0..13).map(|n| format!("BT /F1 12 Tf 20 {} Td (row {n}) Tj ET\n", 250 - 14 * n)).collect::<String>();
    let full = open(&full_book(&rows));
    let error = carry(&full, LONGER, true).unwrap_err();
    assert_eq!(error.details["can_continue_next_page"], json!(false));
    assert_eq!(error.details["next_page_blocked"]["reason"], json!("next_page_full"), "{error:?}");
    // The only page of its document: nothing to continue on.
    let single = open(&pdf(&format!("{HEAD}{INTRO}{LOW}")));
    let error = carry(&single, LONGER, true).unwrap_err();
    assert_eq!(error.details["next_page_blocked"]["reason"], json!("next_page_missing"), "{error:?}");
}

#[test]
fn something_below_the_paragraph_is_refused_by_name() {
    let below = "BT /F1 12 Tf 20 90 Td (not last) Tj ET\n";
    let before = open(&two_pages(&format!("{HEAD}{INTRO}{}{below}", LOW.replace("20 120 Td", "20 160 Td")), &format!("{HEAD}{NEXT_BODY}{NEXT_FOOT}")));
    let error = carry(&before, LONGER, true).unwrap_err();
    assert_eq!(error.details.get("can_continue_next_page"), Some(&json!(false)), "{error:?}");
    // 4:3 is a slide's shape: what stands on it stays on it.
    assert_eq!(error.details["next_page_blocked"]["reason"], json!("next_page_slides"), "{error:?}");
}

#[test]
fn undo_restores_both_pages_exactly() {
    let (_fixture, mut h) = session(full_book(NEXT_BODY));
    let start = digest(&h.bytes());
    let state = h.state();
    let document = open(&h.bytes());
    let mut command = carry_command(&document, LONGER, true);
    command["kind"] = json!("text.reflow");
    command["geo"] = state["pages"][0]["geo"].clone();
    h.edit(state["revision"].as_u64().unwrap(), command).unwrap();
    assert_eq!(h.state()["revision"], 1);
    let grown = open(&h.bytes());
    assert_ne!(digest(&h.bytes()), start);
    assert!(page_rows(&grown, 1).len() > page_rows(&open(&full_book(NEXT_BODY)), 1).len());
    h.history("undo");
    assert_eq!(digest(&h.bytes()), start);
    h.history("redo");
    assert_eq!(page_rows(&open(&h.bytes()), 1), page_rows(&grown, 1));
}

/// The displayed centre of the row of page `index` that begins with `start`.
fn point(document: &Document, index: usize, start: &str) -> (f64, f64) {
    let lines = crate::text_edit::source_lines(document, index).unwrap();
    let line = lines.iter().find(|l| l.text.starts_with(start)).unwrap();
    let p = pdfcraft_model::pages(document).swap_remove(index);
    let r = crate::overlay::displayed_box(&p, document, line.rect).unwrap();
    ((r[0] + r[2]) / 2., (r[1] + r[3]) / 2.)
}
/// An edit of the paragraph holding the row of page `index` that begins with `start`.
fn edit_at(document: &Document, index: usize, start: &str, text: &str, next: bool) -> Result<(Document, Option<crate::transaction::Staged>), ErrorBody> {
    let (x, y) = point(document, index, start);
    let command = json!({"page":index,"x":x,"y":y,"new_text":text,"allow_growth":true,"allow_move_below":false,"allow_next_page":next});
    let mutation = Moving::parse(document, command.as_object().unwrap(), None, false)?;
    let mut out = document.clone();
    let staged = mutation.apply(&mut out, None)?;
    same_twice(document, &mutation, &out);
    let after = reopen(&out);
    mutation.check(document, &after)?;
    Ok((after, staged))
}
/// What the editor shows for that paragraph.
fn shown(document: &Document, index: usize, start: &str) -> String {
    let (x, y) = point(document, index, start);
    crate::reflow::describe(document, index, x, y, None).unwrap()["text"].as_str().unwrap().to_owned()
}
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// The paragraph's words on a page: every row but the header, the footer and the page's own text.
fn carried(document: &Document, index: usize) -> String {
    flat(&page_rows(document, index), |t| !["head", "intro", "next", "page"].iter().any(|p| t.starts_with(p)))
}
/// Thirteen rows of one paragraph that fill a page from its body's top to just above the footer.
fn filled() -> String {
    let rows = (0..13).map(|n| format!("(mmmm nnnn oooo kkkk llll {}) Tj T*", ["hhhh ii", "hhhh", "hhh"][n % 3])).collect::<String>();
    format!("BT /F1 12 Tf 14 TL 20 250 Td {rows} ET\n")
}
/// `full_book` with a full second page and a third page after it.
fn three_pages() -> Vec<u8> {
    book([format!("{HEAD}{INTRO}{LOW}"), format!("{HEAD}{}{NEXT_FOOT}", filled()), format!("{HEAD}{NEXT_BODY}{NEXT_FOOT}")])
}
fn book(contents: [String; 3]) -> Vec<u8> {
    let widths = "500 ".repeat(256);
    let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>");
    let page = |contents: u32| format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /Font << /F1 9 0 R >> >> /Contents {contents} 0 R >>");
    let stream = |c: &str| format!("<< /Length {} >>\nstream\n{c}\nendstream", c.len());
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R 5 0 R 7 0 R] /Count 3 >>".to_owned(),
        page(4),
        stream(&contents[0]),
        page(6),
        stream(&contents[1]),
        page(8),
        stream(&contents[2]),
        font,
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![];
    for (n, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}

#[test]
fn a_full_next_page_passes_its_own_last_rows_on_to_the_third() {
    let before = open(&three_pages());
    let (after, staged) = carry(&before, LONGER, true).unwrap();
    let pages = staged.unwrap().fields["continued_pages"].as_array().unwrap().iter().map(|p| p["page"].as_u64().unwrap()).collect::<Vec<_>>();
    assert_eq!(pages, [1, 2]);
    // The second page's own paragraph is whole and in order over pages two and three.
    let own = |d: &Document, i: usize| flat(&page_rows(d, i), |t| t.starts_with("mmmm"));
    assert_eq!(words(&format!("{} {}", own(&after, 1), own(&after, 2))), own(&before, 1));
    assert!(!own(&after, 2).is_empty() && page_rows(&after, 1).iter().all(|r| r.1 >= 45. - 1e-6));
    assert_eq!(words(&shown(&after, 2, "mmmm")), own(&before, 1));
}

#[test]
fn a_continued_paragraph_is_edited_as_one_from_its_second_page_and_shrinks_back() {
    let before = open(&full_book(NEXT_BODY));
    let (grown, _) = carry(&before, LONGER, true).unwrap();
    let start = carried(&grown, 1);
    let start = start.split(' ').next().unwrap();
    assert_eq!(words(&shown(&grown, 1, start)), words(LONGER));
    assert_eq!(words(&shown(&grown, 0, "aaaa")), words(LONGER));
    // A word more at the end, asked from the second page.
    let more = format!("{LONGER} kkkk");
    let (edited, _) = edit_at(&grown, 1, start, &more, true).unwrap();
    assert_eq!(words(&format!("{} {}", carried(&edited, 0), carried(&edited, 1))), words(&more));
    // Whatever was moved down stays clear of the footer, so that the page can be read, and edited, again.
    for (page, foot) in [(0, "page 1"), (1, "page 2")] {
        let shown = page_rows(&edited, page);
        let foot = row(&shown, foot).1;
        assert!(shown.iter().all(|r| r.1 == foot || r.1 >= foot + 12. * 2.4), "{shown:?}");
    }
    // Cut back to what one page holds: the rows come back and the next page's text returns to its place.
    let short = "aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb";
    let next = carried(&edited, 1);
    let (shrunk, _) = edit_at(&edited, 1, next.split(' ').next().unwrap(), short, true).unwrap();
    assert_eq!(carried(&shrunk, 0), words(short));
    assert_eq!(carried(&shrunk, 1), "");
    for t in ["next one", "next two"] {
        assert!(near(row(&page_rows(&before, 1), t).1, row(&page_rows(&shrunk, 1), t).1), "{t}");
    }
}

#[test]
fn an_edit_that_reaches_another_page_needs_consent_and_changes_nothing_without_it() {
    let (grown, _) = carry(&open(&full_book(NEXT_BODY)), LONGER, true).unwrap();
    let error = edit_at(&grown, 0, "aaaa", &format!("{LONGER} kkkk llll mmmm nnnn oooo pppp qqqq"), false).unwrap_err();
    assert_eq!(error.reason, "next_page_consent", "{error:?}");
    assert!(error.details["continue_pages"].as_array().is_some_and(|p| p.iter().any(|p| p["page"] == json!(1))), "{error:?}");
}

#[test]
fn a_link_with_a_missing_part_is_ignored() {
    let (mut grown, _) = carry(&open(&full_book(NEXT_BODY)), LONGER, true).unwrap();
    let second = pdfcraft_model::pages(&grown).swap_remove(1);
    grown.update_dict(second.obj, |d| {
        d.remove(crate::flow::MEMORY);
    }).unwrap();
    let own = shown(&reopen(&grown), 0, "aaaa");
    assert_eq!(words(&own), carried(&grown, 0));
}

/// `three_pages` as a tagged file: one paragraph element for each of "intro", the paragraph of page one, page two's
/// text and page three's; headers and footers are decoration. The second page's text is `second`.
fn tagged_book(second: &str) -> Vec<u8> {
    let (body, foot) = LOW.split_once("ET\n").unwrap();
    let mark = |id: usize, c: &str| format!("/P <</MCID {id}>> BDC {c} EMC\n");
    let other = |c: &str| format!("/Artifact BMC {c} EMC\n");
    let contents = [
        format!("{}{}{}{}", other(HEAD), mark(0, INTRO), mark(1, &format!("{body}ET\n")), other(foot)),
        format!("{}{}{}", other(HEAD), mark(0, second), other(NEXT_FOOT)),
        format!("{}{}{}", other(HEAD), mark(0, NEXT_BODY), other(NEXT_FOOT)),
    ];
    add_tags(&book(contents), &[(0, 0), (0, 1), (1, 0), (2, 0)])
}
/// What each paragraph element reads as, in the tags' order: its text, and the pages it stands on in order.
fn read_tags(bytes: &[u8]) -> Vec<(String, Vec<usize>)> {
    let d = open(bytes);
    pdfcraft_a11y::tags(&d)
        .iter()
        .filter(|t| t.kind == "P")
        .map(|t| {
            let items = pdfcraft_a11y::tag_content(&d, t.object).unwrap();
            let items = items.iter().filter(|i| !i.text.trim().is_empty()).collect::<Vec<_>>();
            let mut pages = items.iter().filter_map(|i| i.page).collect::<Vec<_>>();
            pages.dedup();
            (items.iter().map(|i| i.text.as_str()).collect::<String>().split_whitespace().collect(), pages)
        })
        .collect()
}
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect()
}
/// One edit through the session, tags and their verification included, of the paragraph at `start` on page `index`.
fn session_edit(h: &mut Harness, index: usize, start: &str, text: &str) {
    let state = h.state();
    let (x, y) = point(&open(&h.bytes()), index, start);
    let command = json!({"kind":"text.reflow","page":index,"x":x,"y":y,"new_text":text,"allow_growth":true,"allow_move_below":true,"allow_next_page":true,"geo":state["pages"][index]["geo"]});
    h.edit(state["revision"].as_u64().unwrap(), command).unwrap();
}

#[test]
fn a_tagged_paragraph_stays_one_element_over_two_pages_and_back() {
    let (_fixture, mut h) = session(tagged_book(NEXT_BODY));
    let start = digest(&h.bytes());
    let before = read_tags(&h.bytes());
    assert_eq!(before.iter().map(|t| t.1.clone()).collect::<Vec<_>>(), [[0], [0], [1], [2]]);
    session_edit(&mut h, 0, "aaaa", LONGER);
    let expect = |text: &str, pages: &[usize]| {
        let mut all = before.clone();
        all[1] = (squeezed(text), pages.to_vec());
        all
    };
    assert_eq!(read_tags(&h.bytes()), expect(LONGER, &[0, 1]));
    // Again, from the second page: longer, then back to one page.
    let carried_start = |h: &Harness| carried(&open(&h.bytes()), 1).split(' ').next().unwrap().to_owned();
    let (more, at) = (format!("{LONGER} kkkk"), carried_start(&h));
    session_edit(&mut h, 1, &at, &more);
    assert_eq!(read_tags(&h.bytes()), expect(&more, &[0, 1]));
    let (short, at) = ("aaaa bbbb cccc dddd eeee ffff gg aaaa bbbb", carried_start(&h));
    session_edit(&mut h, 1, &at, short);
    assert_eq!(read_tags(&h.bytes()), expect(short, &[0]));
    // Over the page again, where its emptied tags still are.
    session_edit(&mut h, 0, "aaaa", LONGER);
    assert_eq!(read_tags(&h.bytes()), expect(LONGER, &[0, 1]));
    for _ in 0..4 {
        h.history("undo");
    }
    assert_eq!(digest(&h.bytes()), start);
}

#[test]
fn a_full_tagged_page_passes_its_own_rows_on_under_their_own_element() {
    let (_fixture, mut h) = session(tagged_book(&filled()));
    let before = read_tags(&h.bytes());
    session_edit(&mut h, 0, "aaaa", LONGER);
    let mut expected = before.clone();
    expected[1] = (squeezed(LONGER), vec![0, 1]);
    expected[2].1 = vec![1, 2];
    assert_eq!(read_tags(&h.bytes()), expected);
}

#[test]
fn a_tagged_paragraph_with_its_own_reading_text_is_not_carried() {
    let mut d = open(&tagged_book(NEXT_BODY));
    let paragraph = pdfcraft_a11y::tags(&d).into_iter().filter(|t| t.kind == "P").nth(1).unwrap().object;
    d.update_dict(paragraph, |e| e.set(b"ActualText".to_vec(), Object::String(pdfcraft_cos::PdfString::text("read me")))).unwrap();
    let (_fixture, mut h) = session(pdfcraft_cos::write_incremental(&d, &pdfcraft_cos::SaveOptions::default()).unwrap());
    let (state, start) = (h.state(), digest(&h.bytes()));
    let mut command = carry_command(&open(&h.bytes()), LONGER, true);
    command["kind"] = json!("text.reflow");
    command["geo"] = state["pages"][0]["geo"].clone();
    assert_eq!(h.edit(state["revision"].as_u64().unwrap(), command).unwrap_err().reason, "tag_actual_text");
    assert_eq!(digest(&h.bytes()), start);
}

#[test]
fn a_lone_row_made_shorter_still_has_room_for_its_first_wording() {
    // Small rows close below leave no place for a second row.
    let first = "alpha bravo charlie delta echo";
    let content = format!("BT /F1 12 Tf 20 250 Td ({first}) Tj ET\nBT /F1 8 Tf 20 239 Td (contact) Tj 0 -9 Td (someone) Tj ET\n{FOOTER}");
    let mut document = open(&pdf(&content));
    for text in ["alpha bravo charlie delta ech", first, "bravo charlie delta echo", first, "alpha echo", first] {
        let start = shown(&document, 0, if text == first && rows(&document)[0].0.starts_with("bravo") { "bravo" } else { "alpha" });
        document = edit_at(&document, 0, start.split(' ').next().unwrap(), text, false).unwrap_or_else(|e| panic!("{start} -> {text}: {e:?}")).0;
        assert_eq!(rows(&document)[0].0, text);
    }
}

#[test]
fn the_first_wording_goes_back_to_a_row_the_source_set_closer() {
    // Word spaces of 0.18 em: closer than a new row is set.
    let first = "alpha bravo charlie delta echo";
    let content = format!("BT /F1 12 Tf -3.84 Tw 20 250 Td ({first}) Tj 0 Tw ET\nBT /F1 8 Tf 20 239 Td (contact) Tj 0 -9 Td (someone) Tj ET\n{FOOTER}");
    let mut document = open(&pdf(&content));
    for text in ["alpha bravo charlie delta ech", first, "alpha echo", first] {
        document = edit_at(&document, 0, "alpha", text, false).unwrap_or_else(|e| panic!("{text}: {e:?}")).0;
        assert_eq!(rows(&document)[0].0, text);
        assert_eq!(shown(&document, 0, "alpha"), text);
    }
}

#[test]
fn rows_set_at_the_right_stay_there() {
    // Every letter is 6 wide.
    let wide = |t: &str| t.len() as f64 * 6.;
    let (a, b) = ("alpha bravo charlie", "delta echo");
    let content = format!("BT /F1 12 Tf {} 250 Td ({a}) Tj {} -14 Td ({b}) Tj ET\n{FOOTER}", 260. - wide(a), wide(a) - wide(b));
    let mut document = open(&pdf(&content));
    let first = format!("{a} {b}");
    let mut start = "alpha";
    for text in ["bravo charlie delta echo", first.as_str(), "alph bravo charlie delta echo", first.as_str()] {
        document = edit_at(&document, 0, start, text, false).unwrap_or_else(|e| panic!("{text}: {e:?}")).0;
        start = text.split(' ').next().unwrap();
        for row in rows(&document).iter().take(2) {
            assert!((row.2 + wide(&row.0) - 260.).abs() < 0.5, "{text}: {:?}", rows(&document));
        }
    }
    assert_eq!(rows(&document)[0].0, a);
}

/// Whatever row the text breaks on, the next click offers all of a numbered item again.
#[test]
fn a_numbered_item_with_a_formula_is_read_whole_after_every_edit() {
    let first = "consider a box with goods x = y = 10, initial goods x = 8 and y = 2, and tastes";
    let content = format!("BT /F1 12 Tf 20 250 Td (1.) Tj 16 0 Td (consider a box with goods x = y = 10, initial) Tj 0 -14 Td (goods x = 8 and y = 2, and tastes) Tj ET\n{FOOTER}");
    let page = open(&pdf(&content));
    let row = |d: &Document| crate::text_edit::source_lines(d, 0).unwrap().iter().find(|l| l.text.contains("consider")).unwrap().text.clone();
    for more in ["b", "bb", "bbb", "bbbb", "bbbbb", "bbbbbb", "bbbbbbbb", "bbbbbbbbbb"] {
        let text = first.replacen("consider", &format!("consider {more}"), 1);
        let (edited, _) = edit_at(&page, 0, &row(&page), &text, false).unwrap_or_else(|e| panic!("{more}: {e:?}"));
        assert_eq!(shown(&edited, 0, &row(&edited)), text, "{:?}", rows(&edited));
        let (back, _) = edit_at(&edited, 0, &row(&edited), first, false).unwrap_or_else(|e| panic!("{more} back: {e:?}"));
        assert_eq!(shown(&back, 0, &row(&back)), first);
    }
}

#[test]
fn a_labelled_item_cut_to_one_row_still_leaves_its_label_out() {
    let first = "does the collection hold letters to print that fade? count your sheets";
    let content = format!("BT /F1 12 Tf 20 250 Td (\\(b\\)) Tj 24 0 Td (does the collection hold letters to) Tj 0 -14 Td (print that fade? count your sheets) Tj ET\n{FOOTER}");
    let mut document = open(&pdf(&content));
    let row = |d: &Document| crate::text_edit::source_lines(d, 0).unwrap().iter().find(|l| l.text.contains("does the")).unwrap().text.clone();
    for text in ["does the collection fade?", first, "does the print", first] {
        document = edit_at(&document, 0, &row(&document), text, false).unwrap_or_else(|e| panic!("{text}: {e:?}")).0;
        assert_eq!(shown(&document, 0, &row(&document)), text, "{:?}", rows(&document));
    }
}

// What stands below the paragraph goes on to the next page as it is: upright pages with a footer.
/// A 300x400 document with one page per content; `links` are (page, rectangle) link annotations.
fn leaves(pages: &[String], links: &[(usize, [f64; 4])]) -> Vec<u8> {
    leaves_with("", pages, links)
}
/// The same with more entries in the catalog.
fn leaves_with(catalog: &str, pages: &[String], links: &[(usize, [f64; 4])]) -> Vec<u8> {
    let widths = "500 ".repeat(256);
    let n = pages.len();
    let font = 3 + 2 * n;
    let mut objects = vec![
        format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>"),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", (0..n).map(|i| format!("{} 0 R", 3 + 2 * i)).collect::<Vec<_>>().join(" ")),
    ];
    for (i, content) in pages.iter().enumerate() {
        let annots = links.iter().enumerate().filter(|(_, l)| l.0 == i).map(|(k, _)| format!("{} 0 R", font + 2 + k)).collect::<Vec<_>>().join(" ");
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 400] /Annots [{annots}] /Resources << /Font << /F1 {font} 0 R >> /XObject << /Im {} 0 R >> >> /Contents {} 0 R >>",
            font + 1,
            4 + 2 * i
        ));
        objects.push(format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()));
    }
    objects.push(format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>"));
    objects.push("<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\n@\nendstream".to_owned());
    for (_, r) in links {
        objects.push(format!("<< /Type /Annot /Subtype /Link /Rect [{} {} {} {}] /Border [0 0 0] /A << /S /URI /URI (http://example.com) >> >>", r[0], r[1], r[2], r[3]));
    }
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![];
    for (n, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}
const FOOT: &str = "BT /F1 10 Tf 140 30 Td (7) Tj ET\n";
/// Rows of full-width text at 14 points, the first at `top`.
fn block(top: f64, rows: usize, word: &str) -> String {
    (0..rows).map(|n| format!("BT /F1 12 Tf 20 {} Td ({word}{n} bbbb cccc dddd eeee ffff gggg hhhh) Tj ET\n", top - 14. * n as f64)).collect()
}
/// The edited paragraph at the top, then whatever `below` holds.
fn upper(below: &str) -> String {
    format!("BT /F1 12 Tf 14 TL 20 370 Td (aaaa bbbb cccc dddd eeee ffff gggg hhhh) Tj T* (aaaa bbbb cccc dddd eeee ffff gggg hhhh) Tj T* (aaaa end.) Tj ET\n{below}{FOOT}")
}
const MORE: &str = "aaaa bbbb cccc dddd eeee ffff gggg hhhh aaaa bbbb cccc dddd eeee ffff gggg hhhh aaaa zzzz yyyy xxxx wwww vvvv uuuu tttt ssss rrrr qqqq pppp oooo nnnn mmmm llll kkkk jjjj iiii aaaa bbbb cccc dddd eeee ffff gggg hhhh";
/// The letters of the pages, in reading order, without the footer.
fn story(document: &Document, pages: usize) -> String {
    (0..pages).map(|i| flat(&page_rows(document, i), |t| t.trim() != "7")).collect::<Vec<_>>().join(" ")
}

#[test]
fn what_stands_below_on_a_full_page_goes_on_to_the_next_page_in_reading_order() {
    // Two paragraphs below, down to the footer; the next page has room.
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let before = open(&leaves(&[upper(&below), format!("{}{FOOT}", block(370., 4, "next"))], &[(0, [20., 75., 90., 88.])]));
    let error = carry(&before, MORE, false).unwrap_err();
    assert_eq!(error.details["can_continue_next_page"], json!(true), "{error:?}");
    let (after, _) = carry(&before, MORE, true).unwrap();
    let rest = |d: &Document| story(d, 2).split_once("mid0").unwrap().1.to_owned();
    assert_eq!(rest(&after), rest(&before));
    assert_eq!(story(&after, 2).split_once(" mid0").unwrap().0, MORE);
    let (one, two) = (page_rows(&after, 0), page_rows(&after, 1));
    assert!(one.iter().all(|r| r.0.trim() == "7" || r.1 >= 54.), "{one:?}");
    assert!(near(two[0].1, 370.) && two[0].0.starts_with("low"), "{two:?}");
    // The link went with its row.
    let link = |d: &Document, i: usize| {
        let page = pdfcraft_model::pages(d).swap_remove(i);
        entries(d, &page).unwrap().len()
    };
    assert_eq!((link(&after, 0), link(&after, 1)), (0, 1));
}

#[test]
fn a_picture_and_a_rule_are_carried_whole() {
    let below = format!("{}{}q 200 0 0 70 20 72 cm /Im Do Q\n0.5 w 20 64 m 220 64 l S\n", block(318., 7, "mid"), block(204., 3, "row"));
    let before = open(&leaves(&[upper(&below), format!("{}{FOOT}", block(370., 4, "next"))], &[]));
    let (after, _) = carry(&before, MORE, true).unwrap();
    let count = |d: &Document, i: usize| scan_for_tests(d, &pdfcraft_model::pages(d)[i]).len();
    assert_eq!(count(&before, 0) + count(&before, 1), count(&after, 0) + count(&after, 1));
    assert_eq!((count(&after, 0), count(&after, 1)), (0, 2));
}

#[test]
fn a_full_next_page_passes_its_lowest_content_to_the_third() {
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let pages = [upper(&below), format!("{}{}{FOOT}", block(370., 10, "two"), block(210., 11, "end")), format!("{}{FOOT}", block(370., 3, "three"))];
    let before = open(&leaves(&pages, &[]));
    let (after, staged) = carry(&before, MORE, true).unwrap();
    assert!(staged.unwrap().fields["continued_pages"].as_array().unwrap().len() == 3);
    let tail = |d: &Document| story(d, 3).split("aaaa").last().unwrap().split_once("mid0").unwrap().1.to_owned();
    assert_eq!(tail(&after), tail(&before));
}

#[test]
fn a_full_page_with_nowhere_to_put_its_lowest_content_changes_nothing() {
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    // No next page, and a page numbering that could not be kept right with one added.
    let labels = leaves_with("/PageLabels << /Kids [] >>", &[upper(&below)], &[]);
    let before = open(&labels);
    let error = carry(&before, MORE, true).unwrap_err();
    assert_eq!(error.details["next_page_blocked"]["reason"], json!("next_page_missing"), "{error:?}");
    // The rows of a table are not cut apart: it goes on whole or not at all.
    let cells = (0..19).map(|n| format!("BT /F1 12 Tf 20 {y} Td (cell) Tj 150 0 Td (value) Tj ET\n", y = 318 - 14 * n)).collect::<String>();
    let before = open(&leaves(&[upper(&cells), format!("{}{FOOT}", block(370., 3, "next"))], &[]));
    let (after, _) = carry(&before, MORE, true).unwrap();
    let cells = |i: usize| page_rows(&after, i).iter().filter(|r| r.0.starts_with("cell")).count();
    assert_eq!((cells(0), cells(1)), (0, 19));
    // A page number in the carried place is not taken along.
    let low = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let numbered = upper(&low).replace("140 30 Td (7)", "140 52 Td (7)");
    let before = open(&leaves(&[numbered, format!("{}{FOOT}", block(370., 3, "next"))], &[]));
    let bytes = pdfcraft_cos::write_incremental(&before, &pdfcraft_cos::SaveOptions::default()).unwrap();
    if let Ok((after, _)) = carry(&before, MORE, true) {
        assert!(page_rows(&after, 0).iter().any(|r| r.0.trim() == "7"));
    }
    assert_eq!(bytes, pdfcraft_cos::write_incremental(&before, &pdfcraft_cos::SaveOptions::default()).unwrap());
}

#[test]
fn a_row_of_text_with_a_lone_number_in_it_is_not_taken_for_a_page_number() {
    // The lowest row is drawn in pieces, one of them a digit, down where a page number would stand.
    let below = format!("{}{}BT /F1 12 Tf 20 40 Td (tail ) Tj /F1 11 Tf (3) Tj /F1 12 Tf ( more more more) Tj ET\n", block(318., 4, "mid"), block(248., 13, "low"));
    let page = upper(&below).replace("140 30 Td (7)", "140 10 Td (7)");
    let next = format!("{}{FOOT}", block(370., 4, "next")).replace("140 30 Td (7)", "140 10 Td (7)");
    let before = open(&leaves(&[page, next], &[]));
    let (after, _) = carry(&before, MORE, true).unwrap();
    assert!(page_rows(&after, 0).iter().all(|r| !r.0.contains("tail") && !r.0.contains("more")), "{:?}", page_rows(&after, 0));
}

#[test]
fn undo_takes_a_carried_block_back_to_the_original_bytes() {
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let (_fixture, mut h) = session(leaves(&[upper(&below), format!("{}{FOOT}", block(370., 4, "next"))], &[]));
    let start = digest(&h.bytes());
    let state = h.state();
    let document = open(&h.bytes());
    let mut command = carry_command(&document, MORE, true);
    command["kind"] = json!("text.reflow");
    command["geo"] = state["pages"][0]["geo"].clone();
    h.edit(state["revision"].as_u64().unwrap(), command).unwrap();
    assert_ne!(digest(&h.bytes()), start);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), start);
}

/// `bytes` with one paragraph element for each marked content `(page, id)`, the ids of a page counting from zero.
fn add_tags(bytes: &[u8], marks: &[(usize, i64)]) -> Vec<u8> {
    let mut d = open(bytes);
    let pages = pdfcraft_model::pages(&d).iter().map(|p| p.obj).collect::<Vec<_>>();
    let name = |n: &str| Object::name(n);
    let (root, group) = (d.add(Object::Dict(Dict::new())), d.add(Object::Dict(Dict::new())));
    let elements = marks.iter().map(|&(page, id)| {
        let mut e = Dict::new();
        e.set(b"Type".to_vec(), name("StructElem"));
        e.set(b"S".to_vec(), name("P"));
        e.set(b"P".to_vec(), Object::Ref(group));
        e.set(b"Pg".to_vec(), Object::Ref(pages[page]));
        e.set(b"K".to_vec(), Object::Int(id));
        Object::Ref(d.add(Object::Dict(e)))
    }).collect::<Vec<_>>();
    let mut g = Dict::new();
    g.set(b"Type".to_vec(), name("StructElem"));
    g.set(b"S".to_vec(), name("Document"));
    g.set(b"P".to_vec(), Object::Ref(root));
    g.set(b"K".to_vec(), Object::Array(elements.to_vec()));
    d.set(group, Object::Dict(g));
    let nums = (0..pages.len())
        .flat_map(|at| [Object::Int(at as i64), Object::Array(marks.iter().zip(&elements).filter(|(m, _)| m.0 == at).map(|(_, e)| e.clone()).collect())])
        .collect();
    let mut parents = Dict::new();
    parents.set(b"Nums".to_vec(), Object::Array(nums));
    let mut r = Dict::new();
    r.set(b"Type".to_vec(), name("StructTreeRoot"));
    r.set(b"K".to_vec(), Object::Ref(group));
    r.set(b"ParentTree".to_vec(), Object::Dict(parents));
    r.set(b"ParentTreeNextKey".to_vec(), Object::Int(pages.len() as i64));
    d.set(root, Object::Dict(r));
    for (n, page) in (0i64..).zip(&pages) {
        d.update_dict(*page, |p| p.set(b"StructParents".to_vec(), Object::Int(n))).unwrap();
    }
    let catalog = d.root().unwrap();
    d.update_dict(catalog, |c| c.set(b"StructTreeRoot".to_vec(), Object::Ref(root))).unwrap();
    pdfcraft_cos::write_incremental(&d, &pdfcraft_cos::SaveOptions::default()).unwrap()
}

#[test]
fn a_tagged_block_keeps_its_element_on_the_page_it_is_carried_to() {
    let mark = |id: usize, c: &str| format!("/P <</MCID {id}>> BDC {c} EMC\n");
    let (para, _) = upper("").split_once("ET\n").map(|(a, b)| (format!("{a}ET\n"), b.to_owned())).unwrap();
    let first = format!("{}{}{}/Artifact BMC {FOOT} EMC\n", mark(0, &para), mark(1, &block(318., 4, "mid")), mark(2, &block(248., 14, "low")));
    let second = format!("{}/Artifact BMC {FOOT} EMC\n", mark(0, &block(370., 4, "next")));
    let (_fixture, mut h) = session(add_tags(&leaves(&[first, second], &[]), &[(0, 0), (0, 1), (0, 2), (1, 0)]));
    let before = read_tags(&h.bytes());
    let document = open(&h.bytes());
    let mut command = carry_command(&document, MORE, true);
    command["kind"] = json!("text.reflow");
    command["geo"] = h.state()["pages"][0]["geo"].clone();
    let revision = h.state()["revision"].as_u64().unwrap();
    h.edit(revision, command).unwrap();
    let after = read_tags(&h.bytes());
    assert_eq!(after[0], (squeezed(MORE), vec![0]), "{after:?}");
    assert_eq!(after[1], before[1]);
    // The low block is cut between rows: one element, read over both pages in the same order.
    assert_eq!((&after[2].0, &after[2].1), (&before[2].0, &vec![0, 1]));
    assert_eq!(after[3], before[3]);
}

/// `PARAGRAPH` above two rows, a picture of 100 points and its caption, down to a footer: `free` points stay open.
fn crowded(free: f64) -> Vec<u8> {
    let up = 34. - free;
    pdf(&format!("{PARAGRAPH}BT /F1 12 Tf 20 186 Td (below one) Tj 0 -14 Td (below two) Tj ET\nq 160 0 0 80 40 {} cm /Im Do Q\nBT /F1 12 Tf 20 {} Td (caption) Tj ET\n{FOOTER}", 94. - up, 80. - up))
}
fn fit(document: &Document, text: &str, words: bool, pictures: bool) -> Result<(Document, Option<crate::transaction::Staged>), ErrorBody> {
    let mut command = command(document, text, true, true);
    command["allow_fit_text"] = json!(words);
    command["allow_fit_pictures"] = json!(pictures);
    let mutation = Moving::parse(document, command.as_object().unwrap(), None, false)?;
    let mut out = document.clone();
    let staged = mutation.apply(&mut out, None)?;
    same_twice(document, &mutation, &out);
    let after = reopen(&out);
    mutation.check(document, &after)?;
    Ok((after, staged))
}
/// Type size of the row that begins with `text`.
fn size_of(document: &Document, text: &str) -> f64 {
    crate::text_edit::source_lines(document, 0).unwrap().iter().find(|l| l.text.starts_with(text)).unwrap().size
}
fn picture(document: &Document) -> [f64; 4] {
    shapes(document).into_iter().find(|b| b[3] - b[1] > 50.).unwrap()
}

#[test]
fn text_and_pictures_shrink_only_when_their_own_switch_is_on() {
    let before = open(&crowded(14.));
    // One row more lacks 1.4 points; rows set 3% closer save 1.7.
    let text = format!("{SHORT} pppp qqqq rrrr ssss tttt");
    assert_eq!(fit(&before, &text, false, false).unwrap_err().reason, "paragraph_obstacle");
    let (after, staged) = fit(&before, &text, false, true).unwrap();
    let part = staged.unwrap().fields["fitted"]["pictures"].as_f64().unwrap();
    let (a, b) = (picture(&before), picture(&after));
    assert!(part < 1. && part >= 0.9 && near((b[3] - b[1]) / (a[3] - a[1]), part) && near((b[2] - b[0]) / (a[2] - a[0]), part), "{part} {a:?} {b:?}");
    assert!(near(size_of(&after, "aaaa"), 12.));
    // The caption keeps its distance to the picture.
    let gap = |d: &Document| picture(d)[1] - row(&rows(d), "caption").1;
    assert!((gap(&before) - gap(&after)).abs() < 0.1);
    let (after, staged) = fit(&before, &text, true, false).unwrap();
    assert!(staged.unwrap().fields["fitted"].get("pictures").is_none());
    let (a, b) = (picture(&before), picture(&after));
    assert!(near(a[3] - a[1], b[3] - b[1]) && near(a[2] - a[0], b[2] - b[0]));
}

#[test]
fn repeated_edits_never_go_below_the_limits_and_a_shorter_text_is_set_as_it_was() {
    let mut document = open(&crowded(0.));
    let original = (size_of(&document, "aaaa"), picture(&document), rows(&document));
    let mut text = SHORT.to_owned();
    for n in 0..8 {
        text = format!("{text} w{n}w");
        if let Ok((after, _)) = fit(&document, &text, true, true) {
            document = after;
        }
        assert!(size_of(&document, "aaaa") >= 0.95 * original.0 - 0.01);
        let (a, b) = (original.1, picture(&document));
        assert!(b[3] - b[1] >= 0.9 * (a[3] - a[1]) - 0.05);
    }
    let (after, _) = fit(&document, SHORT, true, true).unwrap();
    assert!(near(size_of(&after, "aaaa"), original.0));
    let now = rows(&after);
    for (a, b) in original.2.iter().filter(|r| r.0.starts_with("aaaa")).zip(now.iter().filter(|r| r.0.starts_with("aaaa"))) {
        assert!(a.0 == b.0 && (a.1 - b.1).abs() < 0.05 && (a.2 - b.2).abs() < 0.05, "{a:?} {b:?}");
    }
}

#[test]
fn a_heading_keeps_its_size() {
    let body = "BT /F1 10 Tf 12 TL 20 200 Td (body text of the page here) Tj T* (body text of the page here) Tj ET\n";
    let before = open(&pdf(&format!("BT /F1 16 Tf 20 220 Td (aaaa bbbb cccc) Tj ET\n{body}")));
    if let Ok((after, _)) = fit(&before, "aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj kkkk", true, true) {
        assert!(near(size_of(&after, "aaaa"), 16.));
    }
}

/// The page's content as one string.
fn content(document: &Document) -> String {
    let p = pdfcraft_model::pages(document).remove(0);
    String::from_utf8_lossy(&crate::below::content_for_tests(document, &p)).into_owned()
}
/// A rounded outline, or side rules, from `top` down to `low`, around the paragraph's column.
fn rounded(low: f64, top: f64) -> String {
    format!("0.5 w 20 {low} m 246 {low} l 250 {low} 252 {} 252 {} c 252 {} l 252 {top} 250 {top} 246 {top} c 20 {top} l 16 {top} 14 {top} 14 {} c 14 {} l 14 {low} 16 {low} 20 {low} c h S\n",
        low + 2., low + 6., top - 6., top - 6., low + 6.)
}
#[test]
fn a_rounded_box_and_side_rules_get_longer_with_the_text_in_them() {
    let sides = "0.5 w 13 90 m 13 270 l S 254 90 m 254 270 l S\n";
    for frame in [rounded(90., 270.), format!("{}{}", rounded(90., 270.), rounded(91., 269.)), sides.to_string()] {
        let before = open(&pdf(&format!("{frame}{PARAGRAPH}{BELOW}{FOOTER}")));
        let (after, _) = edit(&before, LONGER, true, true).unwrap();
        let drop = |d: &Document| rows(d).iter().find(|r| r.0.contains("below one")).unwrap().1;
        let height = drop(&before) - drop(&after);
        assert!(height > 1.);
        let extent = |d: &Document| scan_for_tests(d, &pdfcraft_model::pages(d).remove(0)).iter().filter(|b| b[3] > 260. && b[1] < 100.).map(|b| [b[1], b[3]]).collect::<Vec<_>>();
        let (old, new) = (extent(&before), extent(&after));
        assert!(!old.is_empty() && old.len() == new.len());
        for (a, b) in old.iter().zip(&new) {
            assert!((a[0] - height - b[0]).abs() < 0.05 && (a[1] - b[1]).abs() < 0.05, "{a:?} {b:?} {height}");
        }
    }
}
#[test]
fn an_outline_with_a_slanted_side_is_never_stretched() {
    let slanted = "0.5 w 10 80 m 256 80 l 262 272 l 14 272 l h S\n";
    let before = open(&pdf(&format!("{slanted}{PARAGRAPH}{BELOW}{FOOTER}")));
    let refused = edit(&before, LONGER, true, true).err().unwrap();
    assert_eq!(refused.details["below_blocked"]["reason"], "below_object_unclear");
}
#[test]
fn a_clipped_picture_moves_with_its_clip() {
    let clipped = "BT /F1 12 Tf 20 186 Td (below one) Tj ET\nq 20 120 40 30 re W n q 60 0 0 50 10 110 cm /Im Do Q Q\n";
    let before = open(&pdf(&format!("{PARAGRAPH}{clipped}{FOOTER}")));
    let (after, _) = edit(&before, LONGER, true, true).unwrap();
    let text = content(&after);
    let (group, clip) = (text.find(" cm").unwrap(), text.find("30 re W n").unwrap());
    assert!(group < clip, "the shift must stand before the clip");
}
#[test]
fn a_rule_wider_than_the_column_moves_with_everything_below_it() {
    let wide = "BT /F1 12 Tf 20 186 Td (below one) Tj ET\n0.5 w 20 150 m 380 150 l S\nBT /F1 12 Tf 20 130 Td (left) Tj 240 0 Td (right) Tj ET\n\
        BT /F1 12 Tf 260 250 Td (beside) Tj ET\n";
    let before = open(&pdf(&format!("{PARAGRAPH}{wide}{FOOTER}")));
    let (after, _) = edit(&before, LONGER, true, true).unwrap();
    let y = |d: &Document, t: &str| rows(d).iter().find(|r| r.0.contains(t)).unwrap().1;
    let by = y(&before, "below one") - y(&after, "below one");
    assert!(by > 1. && (y(&before, "right") - y(&after, "right") - by).abs() < 0.05);
    assert!((y(&before, "beside") - y(&after, "beside")).abs() < 0.05);
}

fn page_labels(document: &Document) -> Vec<i64> {
    let root = document.dict(&Object::Ref(document.root().unwrap())).unwrap();
    let nums = document.dict(root.get(b"PageLabels").unwrap()).unwrap().get(b"Nums").unwrap().as_array().unwrap().clone();
    nums.iter().step_by(2).map(|n| n.as_f64().unwrap() as i64).collect()
}
#[test]
fn a_page_is_added_when_the_next_one_is_missing_or_full() {
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let rest = |d: &Document, n: usize| story(d, n).split_once("mid0").unwrap().1.to_owned();
    // None follows.
    let before = open(&leaves(&[upper(&below)], &[]));
    let error = carry(&before, MORE, false).unwrap_err();
    assert_eq!(error.details["can_continue_next_page"], json!(true), "{error:?}");
    assert!(error.details["continue_pages"].as_array().unwrap().iter().any(|p| p["page"] == json!(1) && p["added"] == json!(true)), "{error:?}");
    let (after, staged) = carry(&before, MORE, true).unwrap();
    let allowed = staged.unwrap().allowed;
    assert_eq!((allowed.page_count, allowed.layout), (Some(2), true));
    assert_eq!(rest(&after, 2), rest(&before, 1));
    assert!(near(page_rows(&after, 1)[0].1, 370.));
    // The next one begins with a title, as a new part does: it stays as it is, one page further on.
    let title = format!("BT /F1 24 Tf 20 360 Td (Title) Tj ET\n{}{FOOT}", block(320., 3, "next"));
    let before = open(&leaves_with("/PageLabels << /Nums [0 << /S /r >> 1 << /S /D >>] >>", &[upper(&below), title], &[]));
    let (after, _) = carry(&before, MORE, true).unwrap();
    assert_eq!(pdfcraft_model::pages(&after).len(), 3);
    assert_eq!(page_rows(&after, 2), page_rows(&before, 1));
    assert_eq!((page_labels(&before), page_labels(&after)), (vec![0, 1], vec![0, 2]));
}
#[test]
fn adjusted_text_goes_on_to_the_next_page_unasked_but_never_adds_one() {
    let run = |before: &Document, text: &str| -> Result<Document, ErrorBody> {
        let mut command = carry_command(before, text, false);
        command["allow_move_below"] = json!(true);
        command["allow_fit_text"] = json!(true);
        let mutation = Moving::parse(before, command.as_object().unwrap(), None, false)?;
        let mut out = before.clone();
        mutation.apply(&mut out, None)?;
        let after = reopen(&out);
        mutation.check(before, &after)?;
        Ok(after)
    };
    let before = open(&full_book(NEXT_BODY));
    let after = run(&before, LONGER).unwrap();
    assert_eq!(pdfcraft_model::pages(&after).len(), 2);
    assert_ne!(page_rows(&after, 1), page_rows(&before, 1));
    // Edited again over both pages: still unasked.
    let again = run(&after, &format!("{LONGER} kkkk")).unwrap();
    assert_eq!(pdfcraft_model::pages(&again).len(), 2);
    // Without a next page nothing is added or offered.
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let error = run(&open(&leaves(&[upper(&below)], &[])), MORE).unwrap_err();
    assert_eq!(error.details["can_continue_next_page"], json!(false), "{error:?}");
}
#[test]
fn undo_takes_an_added_page_away_again() {
    let below = format!("{}{}", block(318., 4, "mid"), block(248., 14, "low"));
    let (_fixture, mut h) = session(leaves(&[upper(&below)], &[]));
    let start = digest(&h.bytes());
    let state = h.state();
    let mut command = carry_command(&open(&h.bytes()), MORE, true);
    command["kind"] = json!("text.reflow");
    command["geo"] = state["pages"][0]["geo"].clone();
    h.edit(state["revision"].as_u64().unwrap(), command).unwrap();
    assert_eq!(h.state()["pages"].as_array().unwrap().len(), 2);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), start);
    assert_eq!(h.state()["pages"].as_array().unwrap().len(), 1);
}
/// A paragraph low on the page with one row below it.
fn low_page(paragraph: &str) -> String {
    format!("{}{paragraph}{}{FOOT}", block(370., 18, "top"), block(62., 1, "last"))
}
#[test]
fn a_paragraph_goes_on_to_the_next_page_together_with_what_stands_below_it() {
    let paragraph = "BT /F1 12 Tf 14 TL 20 104 Td (aaaa bbbb cccc dddd eeee ffff gggg hhhh) Tj T* (aaaa end.) Tj ET\n";
    let before = open(&leaves(&[low_page(paragraph), format!("{}{FOOT}", block(370., 4, "next"))], &[]));
    let (after, _) = carry(&before, MORE, true).unwrap();
    let told = story(&after, 2);
    let at = |t: &str| told.find(t).unwrap_or_else(|| panic!("{t}: {told}"));
    assert!(told.contains(MORE), "{told}");
    assert!(at("top17") < at("aaaa bbbb cccc dddd eeee ffff gggg hhhh aaaa zzzz") || at(MORE) < at("last0"));
    assert!(at(MORE) < at("last0") && at("last0") < at("next0"));
}
#[test]
fn a_link_on_a_carried_row_goes_with_its_word() {
    let paragraph = "BT /F1 12 Tf 14 TL 20 84 Td (aaaa bbbb cccc dddd eeee ffff gggg hhhh) Tj T* (aaaa link.) Tj ET\n";
    let page = format!("{}{paragraph}{FOOT}", block(370., 18, "top"));
    let before = open(&leaves(&[page, format!("{}{FOOT}", block(370., 4, "next"))], &[(0, [50., 67., 80., 80.])]));
    let (after, _) = carry(&before, &format!("{MORE} link."), true).unwrap();
    let count = |i: usize| entries(&after, &pdfcraft_model::pages(&after)[i]).unwrap().len();
    assert_eq!((count(0), count(1)), (0, 1));
    let other = pdfcraft_model::pages(&after).swap_remove(1);
    let link = dict_for(&after, &entries(&after, &other).unwrap()[0]).unwrap();
    let r = numbers(&after, &link, b"Rect").unwrap();
    let row = page_rows(&after, 1).into_iter().find(|r| r.0.contains("link.")).unwrap();
    assert!(r[1] < row.1 && row.1 < r[3], "{r:?} {row:?}");
}
#[test]
fn an_underlined_word_is_carried_with_its_line() {
    let paragraph = "BT /F1 12 Tf 14 TL 20 84 Td (aaaa bbbb cccc dddd eeee ffff gggg hhhh) Tj T* (aaaa link.) Tj ET\n50 68 30 0.6 re f\n";
    let page = format!("{}{paragraph}{FOOT}", block(370., 18, "top"));
    let before = open(&leaves(&[page, format!("{}{FOOT}", block(370., 4, "next"))], &[]));
    let (after, _) = carry(&before, &format!("{MORE} link."), true).unwrap();
    let bars = |i: usize| scan_for_tests(&after, &pdfcraft_model::pages(&after)[i]).len();
    assert_eq!((bars(0), bars(1)), (0, 1));
}

#[test]
fn an_underline_that_begins_inside_a_word_is_not_left_behind_by_rows_set_closer() {
    // It reaches from the middle of the last row's first word to that of the second.
    let bar = "32 206.8 30 0.5 re f\n";
    let text = format!("{SHORT} pppp qqqq rrrr ssss tttt");
    assert!(fit(&open(&crowded(14.)), &text, true, false).is_ok());
    let up = 20.;
    let marked = pdf(&format!("{PARAGRAPH}{bar}BT /F1 12 Tf 20 186 Td (below one) Tj 0 -14 Td (below two) Tj ET\nq 160 0 0 80 40 {} cm /Im Do Q\nBT /F1 12 Tf 20 {} Td (caption) Tj ET\n{FOOTER}", 94. - up, 80. - up));
    let error = fit(&open(&marked), &text, true, false).unwrap_err();
    assert_eq!(error.reason, "paragraph_obstacle", "{error:?}");
}

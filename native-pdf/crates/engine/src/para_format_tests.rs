//! Paragraph format by the row writer: alignment, indents, leading, spacing and list markers on synthetic pages,
//! through the real writers and session (export and reopen, repeated edits, undo and redo), and the refusals
//! that must change nothing.
use crate::below::Moving;
use crate::below_tests::{BELOW, FOOTER, PARAGRAPH, SHORT, near, open, page, pdf, reopen, row, rows, session};
use crate::transaction::{Mutation, Staged};
use crate::verify::digest;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::Document;
use serde_json::{Value, json};

/// The rows of the paragraph, top to bottom: baseline, left and right edge, text. Everything right of x 250,
/// below the paragraph or on the footer line is something else.
fn grid(document: &Document) -> Vec<(f64, f64, f64, String)> {
    let mut out: Vec<(f64, f64, f64, String)> = vec![];
    let mut lines = crate::text_edit::source_lines(document, 0).unwrap();
    lines.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]).then(a.rect[0].total_cmp(&b.rect[0])));
    for l in lines.iter().filter(|l| l.rect[0] < 250. && l.baseline()[1] > 200. && l.baseline()[1] < 270.) {
        match out.last_mut().filter(|r| (r.0 - l.baseline()[1]).abs() < 0.5) {
            Some(r) => {
                r.2 = r.2.max(l.rect[2]);
                r.3.push_str(&l.text);
            }
            None => out.push((l.baseline()[1], l.rect[0], l.rect[2], l.text.clone())),
        }
    }
    out
}
/// Every word above the footer, in reading order: for a page holding only the paragraph, which may grow past `grid`'s band.
fn all_words(document: &Document) -> String {
    let mut lines = crate::text_edit::source_lines(document, 0).unwrap();
    lines.retain(|l| l.baseline()[1] > 30.);
    lines.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]).then(a.rect[0].total_cmp(&b.rect[0])));
    lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}
fn words(document: &Document) -> String {
    grid(document).iter().map(|r| r.3.as_str()).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}
/// A point on the top row of the paragraph, on its widest piece.
fn click(document: &Document) -> (f64, f64) {
    let lines = crate::text_edit::source_lines(document, 0).unwrap();
    let top = lines.iter().filter(|l| l.rect[0] < 250. && l.baseline()[1] < 270.).map(|l| l.baseline()[1]).fold(f64::MIN, f64::max);
    let line = lines
        .iter()
        .filter(|l| l.rect[0] < 250. && (l.baseline()[1] - top).abs() < 0.5)
        .max_by(|a, b| (a.rect[2] - a.rect[0]).total_cmp(&(b.rect[2] - b.rect[0])))
        .unwrap();
    let p = pdfcraft_model::pages(document).remove(0);
    let b = crate::overlay::displayed_box(&p, document, line.rect).unwrap();
    ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
}
fn command(document: &Document, format: Value, below: bool) -> Value {
    let (x, y) = click(document);
    let text = crate::reflow::describe(document, 0, x, y, None).unwrap()["text"].as_str().unwrap().to_owned();
    json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true,"allow_move_below":below,"format":format})
}
/// The edit, written, reopened and checked; `None` when the format changes nothing.
fn format(document: &Document, format: Value, below: bool) -> Result<(Document, Option<Staged>), ErrorBody> {
    let command = command(document, format, below);
    let mutation = Moving::parse(document, command.as_object().unwrap(), None, false)?;
    let mut out = document.clone();
    let staged = mutation.apply(&mut out, None)?;
    if staged.is_none() {
        return Ok((document.clone(), None));
    }
    let after = reopen(&out);
    mutation.check(document, &after)?;
    Ok((after, staged))
}
fn the_format(document: &Document) -> Value {
    let (x, y) = click(document);
    crate::reflow::describe(document, 0, x, y, None).unwrap()["format"].clone()
}
fn free() -> Document {
    open(&pdf(&format!("{PARAGRAPH}{FOOTER}")))
}
fn moved(staged: &Option<Staged>) -> f64 {
    staged.as_ref().and_then(|s| s.fields.get("moved_below")).map_or(0., |m| m["height"].as_f64().unwrap())
}

#[test]
fn the_probe_reports_the_format_the_rows_show() {
    let f = the_format(&free());
    assert_eq!(f["list"], Value::Null);
    assert_eq!((f["left_indent"].as_f64().unwrap(), f["first_indent"].as_f64().unwrap()), (0., 0.));
    assert_eq!((f["leading"].as_f64().unwrap(), f["space_before"].as_f64().unwrap(), f["space_after"].as_f64().unwrap()), (14., 0., 0.));
    assert!(["left", "justify"].contains(&f["align"].as_str().unwrap()), "{f}");
}

#[test]
fn alignment_sets_every_row_and_keeps_the_words() {
    let before = free();
    let said = words(&before);
    let (centred, _) = format(&before, json!({"align": "center"}), false).unwrap();
    assert_eq!(words(&centred), said);
    let mid = grid(&centred).iter().map(|r| (r.1 + r.2) / 2.).collect::<Vec<_>>();
    assert!(mid.iter().all(|m| (m - mid[0]).abs() < 1.5), "rows share one centre: {mid:?}");
    assert_eq!(the_format(&centred)["align"], json!("center"));
    // The same format again changes nothing; a text edit afterwards keeps the alignment.
    assert!(format(&centred, json!({"align": "center"}), false).unwrap().1.is_none());
    let (right, _) = format(&centred, json!({"align": "right"}), false).unwrap();
    let ends = grid(&right).iter().map(|r| r.2).collect::<Vec<_>>();
    assert!(ends.iter().all(|e| (e - ends[0]).abs() < 0.6), "rows end together: {ends:?}");
    let (justified, _) = format(&right, json!({"align": "justify"}), false).unwrap();
    let g = grid(&justified);
    assert!(g[..g.len() - 1].iter().all(|r| (r.2 - g[0].2).abs() < 0.6 && (r.1 - g[0].1).abs() < 0.6), "{g:?}");
    assert!(g[g.len() - 1].2 < g[0].2 - 10., "the last row is not stretched");
    let (left, _) = format(&justified, json!({"align": "left"}), false).unwrap();
    assert_eq!(words(&left), said);
    assert!(grid(&left).iter().all(|r| (r.1 - 20.).abs() < 0.6));
}

#[test]
fn first_line_and_hanging_indents_hold_and_repeat_exactly() {
    let before = free();
    let said = words(&before);
    let (first, _) = format(&before, json!({"first_indent": 18}), false).unwrap();
    let g = grid(&first);
    assert!((g[0].1 - 38.).abs() < 0.6 && g[1..].iter().all(|r| (r.1 - 20.).abs() < 0.6), "{g:?}");
    assert_eq!(words(&first), said);
    let f = the_format(&first);
    assert_eq!((f["left_indent"].as_f64().unwrap(), f["first_indent"].as_f64().unwrap()), (0., 18.));
    assert!(format(&first, json!({"first_indent": 18}), false).unwrap().1.is_none(), "repeating changes nothing");
    let (hung, _) = format(&first, json!({"left_indent": 18, "first_indent": -18}), false).unwrap();
    let g = grid(&hung);
    assert!((g[0].1 - 20.).abs() < 0.6 && g[1..].iter().all(|r| (r.1 - 38.).abs() < 0.6), "{g:?}");
    assert_eq!(words(&hung), said);
    // The offsets are from a base that stays: the same format twice does not walk the paragraph right.
    assert!(format(&hung, json!({"left_indent": 18, "first_indent": -18}), false).unwrap().1.is_none());
    let (flush, _) = format(&hung, json!({"left_indent": 0, "first_indent": 0}), false).unwrap();
    assert!(grid(&flush).iter().all(|r| (r.1 - 20.).abs() < 0.6), "{:?}", grid(&flush));
}

#[test]
fn leading_sets_the_row_distance_and_moves_what_is_below_with_consent() {
    let before = open(&page(""));
    let refused = format(&before, json!({"leading": 20}), false).unwrap_err();
    assert_eq!(refused.reason, "paragraph_obstacle");
    assert_eq!(refused.details["can_move_below"], json!(true));
    let (after, staged) = format(&before, json!({"leading": 20}), true).unwrap();
    let g = grid(&after);
    assert!(g.windows(2).all(|w| ((w[0].0 - w[1].0) - 20.).abs() < 0.05), "{g:?}");
    assert!((g[0].0 - 250.).abs() < 0.05, "the first row stays");
    let h = moved(&staged);
    assert!(near(h, 18.), "three gaps grow by six each: {h}");
    let (old, new) = (rows(&before), rows(&after));
    for t in ["below one", "caption"] {
        assert!(near(row(&old, t).1 - h, row(&new, t).1), "{t}");
    }
    for t in ["right top", "page 1"] {
        assert_eq!(row(&old, t), row(&new, t));
    }
    assert!(format(&after, json!({"leading": 20}), true).unwrap().1.is_none());
    // Tighter rows leave the text below where it is.
    let (tight, staged) = format(&after, json!({"leading": 14}), true).unwrap();
    assert_eq!(moved(&staged), 0.);
    assert_eq!(row(&rows(&tight), "caption"), row(&new, "caption"));
}

#[test]
fn space_after_asks_for_room_below_once() {
    let before = open(&page(""));
    let error = format(&before, json!({"space_after": 10}), false).unwrap_err();
    assert_eq!(error.reason, "paragraph_obstacle");
    assert_eq!(error.details["can_move_below"], json!(true));
    assert!(near(error.details["needed_height"].as_f64().unwrap(), 10.));
    let (after, staged) = format(&before, json!({"space_after": 10}), true).unwrap();
    assert!(near(moved(&staged), 10.));
    assert!(near(row(&rows(&before), "below one").1 - 10., row(&rows(&after), "below one").1));
    assert_eq!(grid(&after).len(), grid(&before).len(), "the paragraph itself is as it was");
    assert_eq!(the_format(&after)["space_after"], json!(10.));
    // Again: nothing moves a second time. Less cannot be taken back.
    assert!(format(&after, json!({"space_after": 10}), true).unwrap().1.is_none());
    assert_eq!(format(&after, json!({"space_after": 4}), true).unwrap_err().reason, "paragraph_spacing_unsupported");
}

#[test]
fn space_before_moves_the_paragraph_and_what_is_below_it() {
    let before = open(&page(""));
    let (after, staged) = format(&before, json!({"space_before": 6}), true).unwrap();
    assert!(near(grid(&before)[0].0 - 6., grid(&after)[0].0));
    assert!(near(moved(&staged), 6.), "{}", moved(&staged));
    assert!(near(row(&rows(&before), "caption").1 - 6., row(&rows(&after), "caption").1));
    assert!(format(&after, json!({"space_before": 6}), true).unwrap().1.is_none());
}

#[test]
fn a_link_on_a_word_follows_the_indent() {
    let mut bytes = pdf(&format!("{PARAGRAPH}{FOOTER}"));
    let at = bytes.windows(15).position(|w| w == b"[20 183 80 196]").unwrap();
    bytes[at..at + 15].copy_from_slice(b"[20 250 50 262]");
    let before = open(&bytes);
    let (after, _) = format(&before, json!({"first_indent": 18}), false).unwrap();
    let p = pdfcraft_model::pages(&after).remove(0);
    let link = crate::annotations::entries(&after, &p)
        .unwrap()
        .iter()
        .map(|e| crate::annotations::numbers(&after, &crate::annotations::dict_for(&after, e).unwrap(), b"Rect").unwrap())
        .next()
        .unwrap();
    assert!(near(link[0], 38.) && near(link[2], 68.), "{link:?}");
}

/// A bulleted entry: the marker is drawn apart from the text, which hangs.
fn bullet_entry() -> Document {
    let content = "BT /F1 12 Tf 20 250 Td <95> Tj ET BT /F1 12 Tf 38 250 Td (aaaa bbbb cccc dddd eeee ff) Tj ET\n\
        BT /F1 12 Tf 38 236 Td (aaaa bbbb cccc dddd eeee) Tj ET BT /F1 12 Tf 38 222 Td (aaaa bbbb) Tj ET\n";
    open(&pdf(&format!("{content}{FOOTER}")))
}

#[test]
fn a_list_is_made_numbered_moved_by_level_and_taken_away() {
    let before = free();
    let said = all_words(&before);
    let (bulleted, _) = format(&before, json!({"list": {"kind": "bullet"}}), false).unwrap();
    let g = grid(&bulleted);
    assert!(g[0].3.starts_with('\u{2022}'), "{g:?}");
    assert!((g[0].1 - 20.).abs() < 0.6, "the marker stands where the text began: {g:?}");
    assert!(g[1..].iter().all(|r| (r.1 - 38.).abs() < 0.6), "the text hangs 18 points in: {g:?}");
    assert_eq!(all_words(&bulleted).trim_start_matches('\u{2022}').split_whitespace().collect::<Vec<_>>().join(" "), said.replace("  ", " "));
    let f = the_format(&bulleted);
    assert_eq!((f["list"]["kind"].clone(), f["list"]["level"].clone()), (json!("bullet"), json!(0.)));
    // The same list again changes nothing.
    assert!(format(&bulleted, json!({"list": {"kind": "bullet"}}), false).unwrap().1.is_none());
    let (numbered, _) = format(&bulleted, json!({"list": {"kind": "number", "start": 3}}), false).unwrap();
    assert!(grid(&numbered)[0].3.starts_with("3."), "{:?}", grid(&numbered));
    assert_eq!(the_format(&numbered)["list"]["number"], json!(3));
    let (deeper, _) = format(&numbered, json!({"list": {"kind": "number", "level": 1}}), false).unwrap();
    let g = grid(&deeper);
    assert!((g[0].1 - 38.).abs() < 0.6 && g[1..].iter().all(|r| (r.1 - 56.).abs() < 0.6), "{g:?}");
    assert_eq!(the_format(&deeper)["list"]["level"], json!(1.));
    let (plain, _) = format(&deeper, json!({"list": {"kind": "none"}}), false).unwrap();
    let g = grid(&plain);
    assert!(!g[0].3.starts_with("3."), "{g:?}");
    assert!(g.iter().all(|r| (r.1 - 38.).abs() < 0.6), "the text begins where the marker stood: {g:?}");
    assert_eq!(the_format(&plain)["list"], Value::Null);
    assert_eq!(all_words(&plain), said);
}

#[test]
fn an_existing_list_entry_is_read_renumbered_and_moved_with_its_marker() {
    let before = bullet_entry();
    let f = the_format(&before);
    assert_eq!(f["list"]["kind"], json!("bullet"));
    assert_eq!((f["left_indent"].as_f64().unwrap(), f["first_indent"].as_f64().unwrap()), (18., -18.));
    // Alignment, spacing and levels move the marker with the first row.
    let (deeper, _) = format(&before, json!({"list": {"kind": "bullet", "level": 1}}), false).unwrap();
    let g = grid(&deeper);
    assert!((g[0].1 - 38.).abs() < 0.6 && g[1..].iter().all(|r| (r.1 - 56.).abs() < 0.6), "{g:?}");
    let (counted, _) = format(&before, json!({"list": {"kind": "number", "start": 12}}), false).unwrap();
    assert!(grid(&counted)[0].3.starts_with("12."), "{:?}", grid(&counted));
    // The hanging text keeps clear of a wider marker.
    assert!(grid(&counted)[1..].iter().all(|r| r.1 > 38. - 0.6), "{:?}", grid(&counted));
    let (none, _) = format(&counted, json!({"list": {"kind": "none"}}), false).unwrap();
    assert!(grid(&none).iter().all(|r| !r.3.starts_with("12.")));
}

#[test]
fn refusals_change_nothing_and_say_why() {
    let before = free();
    let bytes = digest(&pdfcraft_cos::write_incremental(&before, &pdfcraft_cos::SaveOptions::default()).unwrap());
    // A marker the font cannot draw.
    let error = format(&before, json!({"list": {"kind": "bullet", "marker": "\u{2192}"}}), false).unwrap_err();
    assert_eq!(error.reason, "list_marker_missing");
    // A list entry is not centred.
    let error = format(&before, json!({"align": "center", "list": {"kind": "bullet"}}), false).unwrap_err();
    assert_eq!(error.reason, "list_alignment_unsupported");
    // An indent that leaves no column.
    assert_eq!(format(&before, json!({"left_indent": 200}), false).unwrap_err().reason, "paragraph_indent_unsupported");
    // Malformed formats.
    for bad in [json!({"align": "diagonal"}), json!({"leading": -3}), json!({"colour": 1}), json!({"list": {"kind": "roman"}})] {
        assert_eq!(format(&before, bad, false).unwrap_err().reason, "paragraph_format_invalid");
    }
    // A bullet drawn as a picture does not move with the text.
    let bullet = open(&pdf(&format!(
        "q 8 0 0 8 8 250 cm /Im Do Q BT /F1 12 Tf 20 250 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj ET\n\
         BT /F1 12 Tf 20 236 Td (aaaa bbbb cccc dddd eeee fff) Tj ET BT /F1 12 Tf 20 222 Td (aaaa bbbb) Tj ET{FOOTER}"
    )));
    assert_eq!(format(&bullet, json!({"align": "center"}), false).unwrap_err().reason, "list_marker_unsupported");
    assert_eq!(bytes, digest(&pdfcraft_cos::write_incremental(&before, &pdfcraft_cos::SaveOptions::default()).unwrap()));
}

#[test]
fn a_format_edit_undoes_and_redoes_to_the_exact_bytes_and_a_second_edit_builds_on_it() {
    let (_fixture, mut h) = session(pdf(&format!("{PARAGRAPH}{BELOW}{FOOTER}")));
    let start = digest(&h.bytes());
    let run = |h: &mut crate::formula_tests::Harness, format: Value| {
        let state = h.state();
        let document = open(&h.bytes());
        let mut command = command(&document, format, true);
        command["kind"] = json!("text.reflow");
        command["geo"] = state["pages"][0]["geo"].clone();
        h.edit(state["revision"].as_u64().unwrap(), command)
    };
    run(&mut h, json!({"align": "center", "space_after": 8})).unwrap();
    let first = digest(&h.bytes());
    assert_ne!(first, start);
    run(&mut h, json!({"first_indent": 12, "align": "left"})).unwrap();
    let second = digest(&h.bytes());
    assert_ne!(second, first);
    // The space after set by the first edit stays: the second edit does not ask for it again.
    assert_eq!(the_format(&open(&h.bytes()))["space_after"], json!(8.));
    h.history("undo");
    assert_eq!(digest(&h.bytes()), first);
    h.history("undo");
    assert_eq!(digest(&h.bytes()), start);
    h.history("redo");
    h.history("redo");
    assert_eq!(digest(&h.bytes()), second);
    // Text and format edited together: the new wording is set in the paragraph's format.
    let document = open(&h.bytes());
    let (x, y) = click(&document);
    let mut c = json!({"kind":"text.reflow","page":0,"x":x,"y":y,"new_text":SHORT,"allow_growth":true,"allow_move_below":true});
    c["geo"] = h.state()["pages"][0]["geo"].clone();
    h.edit(h.state()["revision"].as_u64().unwrap(), c).unwrap();
    let g = grid(&open(&h.bytes()));
    assert!((g[0].1 - 32.).abs() < 0.6 && g[1..].iter().all(|r| (r.1 - 20.).abs() < 0.6), "the first-line indent is kept: {g:?}");
}

//! Uniform pdfTeX paragraphs: word spaces are TJ adjustments, not encoded glyphs.
use super::*;
use crate::{partial::Parts, sim_style};
use pdfcraft_content::{Op, num, serialize_ops};

fn unsupported() -> ErrorBody {
    refused(
        "paragraph_kerned_source_unsupported",
        "This kerned paragraph needs uniform, untransformed text rows without formulas; nothing was changed.",
    )
}

/// The show operator of a row's line. The first row of a list item starts where the marker drawn
/// just before it in the same text object ends (a Type 3 bullet is not even text), not at a
/// position of its own, so for it only the baseline is tied to the line (`lead`).
fn site(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
    lead: bool,
) -> Result<sim_style::Site, ErrorBody> {
    sim_style::locate_in(document, page, line, control, true).or_else(|error| {
        if !lead {
            return Err(error);
        }
        let at = sim_style::show_indices(document, page, line, control)?
            .last()
            .copied()
            .ok_or_else(unsupported)?;
        sim_style::locate_run(document, page, line, control, at)
    })
}

pub(super) fn uses_word_gaps(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
) -> bool {
    site(document, page, line, control, true)
        .and_then(|site| Parts::new(document, page, line, &site, true))
        .is_ok_and(|parts| parts.gap_near(0).is_some())
}

pub(super) fn validate(
    document: &Document,
    page: &Page,
    block: &TextBlock,
    lines: &[TextLine],
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    for (n, row) in block.rows.iter().enumerate() {
        check(control)?;
        if row.len() != 1 {
            return Err(unsupported());
        }
        let line = &lines[row[0]];
        if crate::text_edit::formula_run(lines, line) {
            return Err(unsupported());
        }
        let site = site(document, page, line, control, n == 0)?;
        let tm = site.tm();
        let ctm = site.ctm();
        let spacing = site.spacing();
        if site.render_mode() != 0
            || ![tm[0], tm[3], ctm[0], ctm[3], spacing.2]
                .into_iter()
                .all(|n| near(n, 1.))
            || ![
                tm[1], tm[2], ctm[1], ctm[2], ctm[4], ctm[5], spacing.0, spacing.1,
            ]
            .into_iter()
            .all(|n| near(n, 0.))
            || Parts::new(document, page, line, &site, true)?
                .whole_text()
                .trim()
                != line.text.trim()
        {
            return Err(unsupported());
        }
    }
    Ok(())
}

pub(super) struct Layout {
    pub region: [f64; 4],
    ops: Vec<Op>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn layout(
    document: &Document,
    page: &Page,
    target: &Selection,
    text: &str,
    frame: [f64; 4],
    width: f64,
    leading: f64,
    control: Option<&ExecutionControl>,
) -> Result<Layout, ErrorBody> {
    let first = &target.lines[target.block.lines[0]];
    let metrics = fallback::prove(document, page, &first.font, &text.replace([' ', '\n'], ""))?;
    let mut gap = f64::INFINITY;
    for (n, row) in target.block.rows.iter().enumerate() {
        check(control)?;
        let line = &target.lines[row[0]];
        let site = site(document, page, line, control, n == 0)?;
        let parts = Parts::new(document, page, line, &site, true)?;
        if let Some(n) = parts.gap_near(0) {
            gap = gap.min(-n * first.size / 1000.);
        }
    }
    if !gap.is_finite() {
        gap = first.size / 3.;
    }
    if gap <= first.size * 0.2 || !leading.is_finite() {
        return Err(unsupported());
    }
    // Words are set without the source's kerning, so a source row may measure a little over the column it stands in.
    let kerned = if target.align == Align::Justify {
        0.
    } else {
        target.block.rows.iter().enumerate().filter_map(|(n, row)| {
            let words = target.lines[row[0]].text.split_whitespace().map(|w| {
                let bytes = metrics.encode(w)?;
                Some(metrics.codes(&bytes).into_iter().map(|(code, _)| metrics.width(code) * first.size).sum::<f64>())
            }).collect::<Option<Vec<_>>>()?;
            let natural = words.iter().sum::<f64>() + gap * words.len().saturating_sub(1) as f64;
            Some(natural - width + if n == 0 { target.indent } else { 0. })
        }).fold(0., f64::max).min(first.size * 0.15)
    };
    let mut rows: Vec<Vec<(Object, f64)>> = vec![vec![]];
    let mut used = 0.;
    // shortcut: greedy wrapping without TeX hyphenation; upgrade when optimal TeX line breaks are required.
    for word in text.split_whitespace() {
        check(control)?;
        let bytes = metrics.encode(word).ok_or_else(unsupported)?;
        let advance = metrics
            .codes(&bytes)
            .into_iter()
            .map(|(code, _)| metrics.width(code) * first.size)
            .sum::<f64>();
        let available = width - if rows.len() == 1 { target.indent } else { 0. };
        let current = rows.last().ok_or_else(unsupported)?;
        let fit_gap = if target.align == Align::Justify {
            first.size * 0.201
        } else {
            gap
        };
        let extra = if current.is_empty() { 0. } else { fit_gap };
        if used + extra + advance > available + kerned + 0.01 && !current.is_empty() {
            rows.push(vec![]);
            used = 0.;
        }
        let available = width - if rows.len() == 1 { target.indent } else { 0. };
        if advance > available || !advance.is_finite() || rows.len() > 1000 {
            return Err(refused(
                "paragraph_word_overrun",
                "A word cannot fit the paragraph column without splitting or shrinking it.",
            ));
        }
        let row = rows.last_mut().ok_or_else(unsupported)?;
        used += advance + if row.is_empty() { 0. } else { fit_gap };
        row.push((crate::partial::string(bytes), advance));
    }
    let mut ops = vec![
        Op::new("q", vec![]),
        Op::new("BT", vec![]),
        crate::partial::font_op(first.font.as_bytes(), first.size),
        Op::new("rg", first.color.map(num).into()),
        Op::new("Tr", vec![num(0.)]),
        Op::new("Ts", vec![num(0.)]),
        Op::new("Tc", vec![num(0.)]),
        Op::new("Tw", vec![num(0.)]),
        Op::new("Tz", vec![num(100.)]),
    ];
    for (index, row) in rows.iter().enumerate() {
        check(control)?;
        let indent = if index == 0 { target.indent } else { 0. };
        let natural: f64 = row.iter().map(|(_, width)| width).sum();
        let spacing = if target.align == Align::Justify && index + 1 < rows.len() && row.len() > 1 {
            (width - indent - natural) / (row.len() - 1) as f64
        } else {
            gap
        };
        if !spacing.is_finite() || spacing < first.size * 0.2 || spacing > gap * 2.5 {
            return Err(refused(
                "paragraph_word_spacing",
                "This paragraph would need excessively stretched or overlapping word spaces.",
            )
            .detail("row", json!(index))
            .detail("spacing", json!(spacing))
            .detail("source_gap", json!(gap)));
        }
        let mut items = Vec::new();
        for (i, (word, _)) in row.iter().enumerate() {
            if i > 0 {
                items.push(num(-spacing / first.size * 1000.));
            }
            items.push(word.clone());
        }
        // shortcut: retain the column advance so pdfcraft groups two indented rows; remove when it exposes paragraph identity.
        let remaining = width - indent - natural - spacing * row.len().saturating_sub(1) as f64;
        if index + 1 == rows.len() && rows.len() > 1 && remaining > 0.01 {
            items.push(num(-remaining / first.size * 1000.));
        }
        ops.push(Op::new(
            "Tm",
            [
                1.,
                0.,
                0.,
                1.,
                frame[0] + indent,
                first.baseline()[1] - index as f64 * leading,
            ]
            .map(num)
            .into(),
        ));
        ops.push(Op::new("TJ", vec![Object::Array(items)]));
    }
    ops.extend([Op::new("ET", vec![]), Op::new("Q", vec![])]);
    Ok(Layout {
        region: editor_region(
            frame[0],
            width,
            first.baseline()[1],
            first.baseline()[1] - (rows.len() - 1) as f64 * leading,
            first.size,
        ),
        ops,
    })
}

/// Blank the paragraph's own rows, keeping each row's advance so the text after it stays put. The
/// pinned `clear_block` would blank the owned list marker beside the first row too.
fn clear_rows(document: &mut Document, index: usize, target: &Selection) -> Result<(), ErrorBody> {
    let p = page(document, index)?;
    let mut items = Vec::new();
    for (n, row) in target.block.rows.iter().enumerate() {
        let line = &target.lines[row[0]];
        let at = site(document, &p, line, None, n == 0)?;
        let blank = Parts::new(document, &p, line, &at, true)?
            .blank(&at)
            .map_err(|_| unsupported())?;
        items.push((at, vec![blank]));
    }
    sim_style::replace_all(document, &p, &items).map_err(|_| unsupported())
}

pub(super) fn write(
    document: &mut Document,
    index: usize,
    target: &Selection,
    layout: &Layout,
) -> Result<(), ErrorBody> {
    if target.marker {
        clear_rows(document, index, target)?;
    } else {
        pdfcraft_edit::text::clear_block(document, index, target.index)
            .map_err(|_| unsupported())?;
    }
    let p = page(document, index)?;
    let mut contents = vec![Object::Ref(
        document.add(Object::Stream(Stream::flate(Dict::new(), b"q\n"))),
    )];
    match p.dict.get(b"Contents") {
        Some(Object::Array(a)) => contents.extend(a.clone()),
        Some(o) => contents.push(o.clone()),
        None => return Err(unsupported()),
    }
    let mut bytes = b"\nQ\n".to_vec();
    bytes.extend(serialize_ops(&layout.ops));
    contents.push(Object::Ref(
        document.add(Object::Stream(Stream::flate(Dict::new(), &bytes))),
    ));
    document
        .update_dict(p.obj, |d| {
            d.set(b"Contents".to_vec(), Object::Array(contents))
        })
        .map_err(|_| unsupported())
}

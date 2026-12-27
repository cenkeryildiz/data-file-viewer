//! Source-owned pdfTeX math replacement. Unsupported graphics/mixed text refuse before staging.
use crate::{fallback, formula, partial::Parts, sim_style, text_edit};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op};
use pdfcraft_cos::Document;
use pdfcraft_edit::text::TextLine;

#[derive(Debug)]
pub(crate) struct SourceFormula {
    pub page: usize,
    pub rect: [f64; 4],
    lines: Vec<(usize, TextLine)>,
}
fn refused() -> ErrorBody {
    fallback::refused(
        "formula_source_unsupported",
        "This formula is not an isolated, source-owned pdfTeX text formula. Mixed text, drawings and unsupported transforms are left unchanged.",
    )
}
fn nearby(a: [f64; 4], b: [f64; 4], size: f64) -> bool {
    a[0] <= b[2] + size
        && b[0] <= a[2] + size
        && a[1] <= b[3] + size * 0.4
        && b[1] <= a[3] + size * 0.4
}
fn math(line: &TextLine) -> bool {
    let Some((tag, face)) = line.base_font.split_once('+') else {
        return false;
    };
    if tag.len() != 6 || !tag.bytes().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    text_edit::MATH_FONTS
        .iter()
        .any(|prefix| face.starts_with(prefix))
}

fn math_symbols(line: &TextLine) -> bool {
    let text = line.text.trim();
    !text.is_empty() && text.chars().all(|c| {
        c.is_ascii_digit() || c.is_whitespace() || "+−-=×÷≤≥≠±*/<>.,()[ ]|".contains(c)
    })
}

fn ink_boxes(line: &TextLine) -> &[[f64; 4]] {
    if line.ink.is_empty() { std::slice::from_ref(&line.rect) } else { &line.ink }
}

/// Bound filled source rectangles without claiming they belong to the formula.
fn check_paths(
    ops: &[Op],
    rect: [f64; 4],
    clearance: f64,
    page: usize,
    owned: &[formula::Formula],
) -> Result<(), ErrorBody> {
    let mut matrix = Matrix::IDENTITY;
    let mut saved = Vec::new();
    let mut path: Option<[f64; 4]> = None;
    let mut line_width = 1.0_f64;
    for op in ops {
        match op.op.as_slice() {
            b"q" | b"Q" | b"cm" if path.is_some() => return Err(refused()),
            b"q" => {
                if saved.len() >= 128 {
                    return Err(refused());
                }
                saved.push(matrix);
            }
            b"Q" => matrix = saved.pop().ok_or_else(refused)?,
            b"cm" => {
                let values = op.nums::<6>().ok_or_else(refused)?;
                if values.iter().any(|v| !v.is_finite()) || values[..4] != [1., 0., 0., 1.] {
                    return Err(refused());
                }
                matrix = Matrix(values).then(&matrix);
                if matrix.0.iter().any(|v| !v.is_finite()) {
                    return Err(refused());
                }
            }
            b"re" => {
                let [x, y, w, h] = op.nums::<4>().ok_or_else(refused)?;
                if [x, y, w, h, x + w, y + h]
                    .iter()
                    .any(|v| !v.is_finite())
                {
                    return Err(refused());
                }
                let bounds = matrix.bbox([x.min(x + w), y.min(y + h), x.max(x + w), y.max(y + h)]);
                path = Some(match path {
                    Some(a) => [
                        a[0].min(bounds[0]),
                        a[1].min(bounds[1]),
                        a[2].max(bounds[2]),
                        a[3].max(bounds[3]),
                    ],
                    None => bounds,
                });
            }
            b"m" | b"l" => {
                let [x, y] = op.nums::<2>().ok_or_else(refused)?;
                let (x, y) = matrix.apply(x, y);
                if !x.is_finite() || !y.is_finite() { return Err(refused()); }
                let b = path.get_or_insert([x, y, x, y]);
                *b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
            }
            b"w" => {
                let [width] = op.nums::<1>().ok_or_else(refused)?;
                if !width.is_finite() || width < 0.0 { return Err(refused()); }
                line_width = line_width.max(width);
            }
            b"S" => {
                let [x0, y0, x1, y1] = path.take().ok_or_else(refused)?;
                let pad = 5.0 * line_width;
                let bounds = [x0 - pad, y0 - pad, x1 + pad, y1 + pad];
                // A fraction bar can sit beyond the bounding box of the clicked text run.
                if !pad.is_finite() || nearby(rect, bounds, 2.5 * clearance) { return Err(refused()); }
            }
            b"n" => path = None,
            b"f" | b"F" | b"f*" => {
                let bounds = path.take().ok_or_else(refused)?;
                if bounds.iter().any(|v| !v.is_finite()) || nearby(rect, bounds, 2.) {
                    return Err(refused());
                }
            }
            b"Do" => {
                let target = owned
                    .iter()
                    .find(|f| f.page == page && op.name(0) == Some(f.name.as_bytes()))
                    .ok_or_else(refused)?;
                let [a, b, c, d] = target.matrix;
                // Formula placements are serialized to three decimal places.
                if matrix.0.iter().zip([a, b, c, d, target.x, target.y])
                    .any(|(actual, expected)| (actual - expected).abs() > 0.000501)
                    || nearby(rect, matrix.bbox(target.bbox), 0.)
                {
                    return Err(refused());
                }
            }
            _ => {}
        }
    }
    if !saved.is_empty() || path.is_some() {
        return Err(refused());
    }
    Ok(())
}
impl SourceFormula {
    pub fn locate(document: &Document, page: usize, x: f64, y: f64) -> Result<Self, ErrorBody> {
        let all = text_edit::source_lines(document, page)?;
        let hits: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|(_, line)| ink_boxes(line).iter().any(|r| x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]))
            .collect();
        let (index, line) = if let [hit] = hits.as_slice() {
            *hit
        } else {
            let mut formula_hits = hits.iter().copied().filter(|(_, line)| math(line));
            let hit = formula_hits.next().ok_or_else(refused)?;
            if formula_hits.next().is_some() {
                return Err(refused().detail("check", serde_json::json!("ambiguous_text_hit")));
            }
            hit
        };
        if !math(line) && !(math_symbols(line) && all.iter().any(|other| math(other) && nearby(line.rect, other.rect, line.size))) {
            return Err(refused().detail("check", serde_json::json!("non_math_font")));
        }
        let mut selected = vec![index];
        let mut rect = line.rect;
        loop {
            let mut changed = false;
            for (i, line) in all.iter().enumerate() {
                if selected.contains(&i) || !nearby(rect, line.rect, line.size) {
                    continue;
                }
                if !math(line) && !math_symbols(line) {
                    // Italic glyph boxes can overhang the adjoining text run by a fraction of a point.
                    if ink_boxes(line).iter().any(|&ink| pdfcraft_content::overlaps(rect, ink, 0.5)) {
                        return Err(refused().detail("check", serde_json::json!("overlapping_prose")));
                    }
                    continue;
                }
                if selected.len() >= 128 {
                    return Err(refused());
                }
                selected.push(i);
                rect = [
                    rect[0].min(line.rect[0]),
                    rect[1].min(line.rect[1]),
                    rect[2].max(line.rect[2]),
                    rect[3].max(line.rect[3]),
                ];
                changed = true;
            }
            if !changed {
                break;
            }
        }
        let p = pdfcraft_model::pages(document).remove(page);
        let owned = formula::list(document);
        let parsed = text_edit::pieces(document, &p, None)?.parse();
        if parsed.skipped != 0 {
            return Err(refused());
        }
        // shortcut: overlapping paths still require exact ownership; fractions/radicals stay refused.
        let clearance = selected.iter().map(|&index| all[index].size).fold(1.0_f64, f64::max);
        check_paths(&parsed.ops, rect, clearance, page, &owned)
            .map_err(|error| error.detail("check", serde_json::json!("nearby_or_unsupported_graphics")))?;
        for op in parsed.ops {
            if !matches!(
                op.op.as_slice(),
                b"q" | b"Q"
                    | b"Do"
                    | b"cm"
                    | b"BT"
                    | b"ET"
                    | b"Tf"
                    | b"Tc"
                    | b"Tw"
                    | b"Tz"
                    | b"TL"
                    | b"Tr"
                    | b"Ts"
                    | b"Td"
                    | b"TD"
                    | b"Tm"
                    | b"T*"
                    | b"Tj"
                    | b"TJ"
                    | b"rg"
                    | b"RG"
                    | b"g"
                    | b"G"
                    | b"k"
                    | b"K"
                    | b"w"
                    | b"J"
                    | b"j"
                    | b"M"
                    | b"d"
                    | b"ri"
                    | b"i"
                    | b"re"
                    | b"n"
                    | b"f"
                    | b"F"
                    | b"f*"
                    | b"m"
                    | b"l"
                    | b"S"
            ) {
                return Err(refused());
            }
        }
        selected.sort_unstable();
        let lines = selected.into_iter().map(|i| (i, all[i].clone())).collect();
        Ok(Self { page, rect, lines })
    }
    pub fn clear(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<(), ErrorBody> {
        for (_, line) in self.lines.iter().rev() {
            // pdfTeX draws one math line as several shows (font switches); blank each, keeping its advance.
            let p = pdfcraft_model::pages(document).remove(self.page);
            let text: Vec<char> = line.text.chars().collect();
            let mut end = text.len();
            let mut owned = vec![];
            for index in sim_style::show_indices(document, &p, line, control)?.into_iter().rev() {
                if end == 0 {
                    break;
                }
                let site = sim_style::locate_run(document, &p, line, control, index).map_err(|_| refused())?;
                let run: Vec<char> = Parts::run(document, &p, &site, true)?.whole_text().chars().collect();
                if run.is_empty() || run.len() > end || text[end - run.len()..end] != run[..] {
                    return Err(refused());
                }
                end -= run.len();
                owned.push(index);
                if end > 0 && text[end - 1] == ' ' && run.first() != Some(&' ') {
                    end -= 1;
                }
            }
            if end != 0 {
                return Err(refused());
            }
            for index in owned {
                let p = pdfcraft_model::pages(document).remove(self.page);
                let site = sim_style::locate_run(document, &p, line, control, index).map_err(|_| refused())?;
                if site.ctm() != [1., 0., 0., 1., 0., 0.]
                    || site.tm()[..4] != [1., 0., 0., 1.]
                    || site.render_mode() != 0
                {
                    return Err(refused());
                }
                let parts = Parts::run(document, &p, &site, true)?;
                // Keep the exact advance so following source operators retain their coordinates.
                sim_style::replace(document, &p, &site, &[parts.blank(&site)?])?;
            }
        }
        Ok(())
    }
    pub fn check(&self, before: &Document, after: &Document, name: &str) -> Result<(), ErrorBody> {
        let old_pages = pdfcraft_model::pages(before);
        let new_pages = pdfcraft_model::pages(after);
        let a = &old_pages[self.page];
        let b = &new_pages[self.page];
        let mut ad = a.dict.clone();
        let mut bd = b.dict.clone();
        ad.remove(b"Contents");
        bd.remove(b"Contents");
        ad.remove(b"Resources");
        bd.remove(b"Resources");
        if ad != bd {
            return Err(refused());
        }
        let mut ar = fallback::resource_snapshot(before, a).ok_or_else(refused)?;
        let mut br = fallback::resource_snapshot(after, b).ok_or_else(refused)?;
        let ax = ar
            .get(b"XObject")
            .and_then(|o| before.dict(o))
            .unwrap_or_default();
        let mut bx = br
            .get(b"XObject")
            .and_then(|o| after.dict(o))
            .unwrap_or_default();
        bx.remove(name.as_bytes());
        ar.remove(b"XObject");
        br.remove(b"XObject");
        if ar != br || ax != bx {
            return Err(refused());
        }
        let old = text_edit::source_lines(before, self.page)?;
        let expected: Vec<_> = old
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.lines.iter().any(|(j, _)| i == j))
            .map(|(_, l)| l)
            .collect();
        let actual = text_edit::source_lines(after, self.page)?;
        if expected.len() != actual.len()
            || expected
                .iter()
                .zip(&actual)
                .any(|(a, b)| !text_edit::unchanged_line(a, b))
        {
            return Err(refused());
        }
        let displayed = crate::overlay::displayed_box(a, before, self.rect)?;
        text_edit::pixel_guard(before, after, self.page, displayed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(source: &[u8]) -> Result<(), ErrorBody> {
        let parsed = pdfcraft_content::parse(source);
        assert_eq!(parsed.skipped, 0);
        check_paths(&parsed.ops, [10., 10., 30., 30.], 12., 0, &[])
    }

    #[test]
    fn unrelated_filled_rectangles_keep_their_source_placement() {
        for source in [
            b"100 100 20 10 re f".as_slice(),
            b"q 1 0 0 1 100 100 cm 0 0 20 10 re f Q",
            b"q 1 0 0 1 120 110 cm 0 0 -20 -10 re f* Q",
            b"15 15 5 5 re n",
            b"0.4 w 100 200 m 300 200 l S",
        ] {
            paths(source).unwrap();
        }
    }

    #[test]
    fn overlapping_rectangles_and_malformed_graphics_states_refuse() {
        for source in [
            b"15 15 5 5 re f".as_slice(),
            b"0.4 w 15 40 m 25 40 l S",
            b"q 1 0 0 1 -100 -100 cm 115 115 5 5 re f Q",
            b"100 100 20 10 re 15 15 5 5 re f",
            b"Q",
            b"q",
            b"100 100 20 10 re q f Q",
            b"100 100 20 10 re",
            b"f",
            b"q 2 0 0 1 100 100 cm 0 0 20 10 re f Q",
            b"q 1 0 0 1 100 100 cm /F1 Do Q",
        ] {
            assert_eq!(
                paths(source).unwrap_err().reason,
                "formula_source_unsupported"
            );
        }
    }

    #[test]
    fn owned_formula_uses_its_actual_source_transform() {
        let owned = [formula::Formula {
            source_bounds: None,
            page: 0,
            xref: 1,
            record: 2,
            name: "DfvFtest".into(),
            id: "test".into(),
            source: "x".into(),
            display: true,
            size: 12.,
            x: 100.0004,
            y: 100.,
            matrix: [1., 0., 0., 1.],
            bbox: [0., 0., 10., 10.],
            advance: 10.,
            ascent: 10.,
            descent: 0.,
        }];
        for (source, permitted) in [
            (b"q 1 0 0 1 100 100 cm /DfvFtest Do Q".as_slice(), true),
            (b"q 1 0 0 1 15 15 cm /DfvFtest Do Q", false),
            (b"/DfvFtest Do", false),
        ] {
            let parsed = pdfcraft_content::parse(source);
            assert_eq!(
                check_paths(&parsed.ops, [10., 10., 30., 30.], 12., 0, &owned).is_ok(),
                permitted
            );
        }
    }
}

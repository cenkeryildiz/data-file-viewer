//! `text.insert`: a new native text block (real text in a new page content stream, not an annotation and not
//! flattened) at a chosen place. The width is automatic: rows wrap up to the page margin or the next thing
//! drawn. The font is one the page already has and that draws every character, else an offered complete face
//! the user accepts. Once written, the block is ordinary page text: it can be probed, searched and edited
//! through the paragraph path. The pinned `add_content` is not used: it draws only the three standard
//! families, never a document font.
use crate::fallback::{self, Plan, refused};
use crate::text_edit::shaped;
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND},
};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_edit::text::TextLine;
use crate::edit_metrics::Metrics;
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::Mutex;

pub const KINDS: [&str; 1] = ["text.insert"];
const MAX_TEXT: usize = 16 << 10;
/// Free space kept at the right and bottom page edges, in points.
const MARGIN: f64 = 18.;

fn bad(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn number(v: f64) -> String {
    let t = format!("{v:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_owned()
}
fn overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}
/// Advance of `text` in `metrics`, in points; `None` when a character has no code.
fn advance(metrics: &Metrics, text: &str, size: f64) -> Option<f64> {
    let bytes = metrics.encode(text)?;
    Some(metrics.codes(&bytes).iter().map(|(code, _)| metrics.width(*code)).sum::<f64>() * size)
}

/// What draws the block: a page or offered font character by character, or a program that shapes each row.
enum Writer {
    Plain(String, Metrics),
    Shaped(Vec<u8>, String),
}

/// What `apply` decided, kept for `check`.
struct Placed {
    resource: String,
    rows: Vec<String>,
    /// The program that shaped the rows, when they were shaped.
    shaped: Option<Vec<u8>>,
    /// Native x of every row and the baseline of the first.
    lefts: Vec<f64>,
    baseline: f64,
    leading: f64,
    plan: Option<Plan>,
}

pub struct InsertText {
    page: usize,
    /// The block's top left corner, native page space (the displayed click, unrotated).
    at: [f64; 2],
    text: String,
    size: f64,
    color: [f64; 3],
    font: Option<String>,
    class: &'static str,
    accept: Option<String>,
    placed: Mutex<Option<Placed>>,
}

impl InsertText {
    pub fn parse(document: &Document, command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let index = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let page = pdfcraft_model::pages(document)
            .into_iter()
            .nth(index)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        if page.rotation(document) != 0 || (page.user_unit(document) - 1.0).abs() > 1e-9 {
            return Err(refused(
                "insert_page_unsupported",
                "Text can be inserted only on an unrotated page with ordinary PDF units; nothing was changed.",
            ));
        }
        let at = crate::drawing::point(document, &page, &json!([command.get("x"), command.get("y")]))?;
        // Paragraphs by line break, words by blanks; empty paragraphs and repeated blanks carry no text.
        let text = command
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| {
                s.len() <= MAX_TEXT && !s.chars().any(|c| (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}'))
            })
            .map(|s| s.lines().map(|p| p.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n"))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad("Give nonempty bounded text without control characters."))?;
        let size = crate::drawing::number(command.get("font_size"), 12., 4., 200.)?;
        let color = match command.get("color") {
            None | Some(Value::Null) => [0.; 3],
            Some(v) => crate::drawing::color(v)?,
        };
        let optional = |key: &str| -> Result<Option<String>, ErrorBody> {
            match command.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v.as_str().filter(|s| !s.is_empty() && s.len() <= 256).map(|s| Some(s.to_owned())).ok_or_else(|| bad("A font choice is not valid.")),
            }
        };
        let class = match optional("font_class")?.as_deref() {
            None | Some("sans") => "sans",
            Some("serif") => "serif",
            Some("mono") => "mono",
            Some(_) => return Err(bad("The font class is sans, serif or mono.")),
        };
        Ok(Self { page: index, at, text, size, color, font: optional("font")?, class, accept: optional("accept_fallback")?, placed: Mutex::new(None) })
    }

    /// The page's own font that draws the whole text, nearest text first, with the plan of an offered face when
    /// there is none. An explicitly chosen font is the only candidate.
    fn face(&self, document: &mut Document, page: &Page, lines: &[TextLine]) -> Result<(Writer, Option<Plan>), ErrorBody> {
        let flat = self.text.replace('\n', " ");
        let mut names: Vec<String> = Vec::new();
        if let Some(font) = &self.font {
            names.push(font.clone());
        } else {
            let gap = |r: [f64; 4]| (r[0] - self.at[0]).max(self.at[0] - r[2]).max(0.).hypot((r[1] - self.at[1]).max(self.at[1] - r[3]).max(0.));
            let mut near: Vec<&TextLine> = lines.iter().collect();
            near.sort_by(|a, b| gap(a.rect).total_cmp(&gap(b.rect)));
            for line in near {
                if !names.contains(&line.font) {
                    names.push(line.font.clone());
                }
            }
            if let Ok(fonts) = fallback::fonts(document, page) {
                for (name, _) in fonts.iter() {
                    let name = String::from_utf8_lossy(name).into_owned();
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
            }
        }
        if shaped::profile(&flat).is_some() {
            if self.font.is_some() {
                names.truncate(1);
            }
            names.truncate(32);
            let (program, family, plan) = shaped::face(document, page, &names, None, &flat, self.class, self.accept.as_deref())?;
            return Ok((Writer::Shaped(program, family), plan));
        }
        for name in names {
            let proof = fallback::prove(document, page, &name, &flat);
            match proof {
                Ok(metrics) if self.font.is_some() || !fallback::math_name(&fallback::plain_name(&metrics.base_font)) => return Ok((Writer::Plain(name, metrics), None)),
                Err(error) if self.font.is_some() => return Err(error),
                _ => {}
            }
        }
        let plan = Plan::for_new_text(&flat, self.class)?;
        if self.accept.as_deref() != Some(plan.id()) {
            return Err(refused(
                "fallback_not_accepted",
                "No font of this page draws the text. A font is offered; nothing was changed until it is accepted.",
            )
            .detail("fallback", plan.offer()));
        }
        let resource = plan.install(document, page)?;
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let metrics = fallback::prove(document, &page, &resource, &flat)?;
        Ok((Writer::Plain(resource, metrics), Some(plan)))
    }

    /// Wrap the text into rows no wider than `width`; `None` when a single word is wider.
    fn rows(&self, advance: impl Fn(&str) -> Option<f64>, width: f64) -> Option<Vec<(String, f64)>> {
        let space = advance(" ").unwrap_or(0.25 * self.size);
        let mut rows = Vec::new();
        for paragraph in self.text.split('\n') {
            let mut row = String::new();
            let mut taken = 0.;
            for word in paragraph.split(' ') {
                let w = advance(word)?;
                if w > width {
                    return None;
                }
                if !row.is_empty() && taken + space + w > width {
                    rows.push((std::mem::take(&mut row), taken));
                    taken = 0.;
                }
                taken += if row.is_empty() { w } else { space + w };
                if !row.is_empty() {
                    row.push(' ');
                }
                row.push_str(word);
            }
            rows.push((row, taken));
        }
        Some(rows)
    }
}

/// The content stream refs of a page, in order.
/// Whether new content can be appended after the page's own: its graphics state must end where it began, and
/// no marked-content run (a tag or layer) may stay open for the new content to join.
pub(crate) fn appendable(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    let (mut depth, mut marked) = (0i64, 0i64);
    for op in crate::text_edit::pieces(document, page, control)?.parse().ops {
        match op.op.as_slice() {
            b"q" => depth += 1,
            b"Q" => depth -= 1,
            b"BMC" | b"BDC" => marked += 1,
            b"EMC" => marked -= 1,
            _ => {}
        }
        if depth < 0 {
            break;
        }
    }
    if depth != 0 {
        return Err(refused("insert_content_unsupported", "This page's content cannot be read safely enough to place text in it; nothing was changed."));
    }
    // Appended text would fall inside a marked-content run (an MCID or layer) the page leaves open.
    if marked != 0 {
        return Err(refused("structure_unsupported", "This page ends inside marked content (a tag or layer), so text added after it would join that run; nothing was changed."));
    }
    Ok(())
}
pub(crate) fn contents(document: &Document, page: &Page) -> Option<Vec<Object>> {
    match page.dict.get(b"Contents") {
        None | Some(Object::Null) => Some(Vec::new()),
        Some(o) => match &*document.resolve(o) {
            Object::Array(items) => Some(items.clone()),
            Object::Stream(_) => Some(vec![o.clone()]),
            _ => None,
        },
    }
}

impl Mutation for InsertText {
    fn label(&self) -> &str {
        "text.insert"
    }

    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        let check = || control.map_or(Ok(()), ExecutionControl::check);
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let unreadable = || refused("insert_content_unsupported", "This page's content cannot be read safely enough to place text in it; nothing was changed.");
        let old = contents(document, &page).ok_or_else(unreadable)?;
        appendable(document, &page, control)?;
        check()?;
        let lines = crate::text_edit::source_lines(document, self.page)?;
        let boxes = crate::below::drawn_boxes(document, &page, control).map_err(|_| unreadable())?;
        check()?;
        let (writer, plan) = self.face(document, &page, &lines)?;
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let crop = page.crop(document);
        let size = self.size;
        let (ascent, descent) = match &writer {
            Writer::Plain(_, metrics) => (metrics.ascent, metrics.descent),
            Writer::Shaped(program, _) => shaped::vertical(program),
        };
        let measure = |text: &str| match &writer {
            Writer::Plain(_, metrics) => advance(metrics, text, size),
            Writer::Shaped(program, _) => shaped::shape(program, text).ok().map(|run| run.advance * size),
        };
        let leading = (ascent - descent + 0.05).clamp(1.2, 1.6) * size;
        let [left, top] = self.at;
        let mut right = if left > crop[2] - MARGIN - 4. * size { crop[2] - 4. } else { crop[2] - MARGIN };
        let too_narrow = || refused("insert_no_room", "There is no room for the text here; choose a wider place. Nothing was changed.");
        let (rows, block) = 'fit: {
            for _ in 0..16 {
                let rows = self.rows(measure, right - left).ok_or_else(too_narrow)?;
                let widest = rows.iter().map(|r| r.1).fold(0., f64::max);
                let first = top - ascent * size;
                let block = [left, first - (rows.len() - 1) as f64 * leading + descent * size, left + widest, top];
                if block[1] < crop[1] + 0.5 * MARGIN {
                    return Err(refused("insert_no_room", "The text would run past the bottom of the page; it needs room on a next page, so nothing was changed.")
                        .detail("needed_height", json!(block[3] - block[1])));
                }
                let (dx, dy) = (0.3 * size, 0.1 * size);
                let probe = [block[0] - dx, block[1] - dy, block[2] + dx, block[3] + dy];
                let Some(hit) = boxes.iter().filter(|b| overlap(probe, **b)).min_by(|a, b| a[0].total_cmp(&b[0])) else {
                    break 'fit (rows, block);
                };
                // Only a thing to the right can be wrapped around; anything else is in the way of the start.
                if hit[0] - 0.5 * size - left < 4. * size {
                    let at = crate::overlay::displayed_box(&page, document, *hit).unwrap_or(*hit);
                    return Err(refused("insert_overlap", "The text would overlap existing text or graphics here; choose a clear place. Nothing was changed.")
                        .detail("at", json!(at)));
                }
                right = right.min(hit[0] - 0.5 * size);
            }
            return Err(too_narrow());
        };
        let baseline = top - ascent * size;
        let mut stream = format!("q\n{} {} {} rg\nBT\n", number(self.color[0]), number(self.color[1]), number(self.color[2]));
        let (resource, lefts, program) = match &writer {
            Writer::Plain(resource, metrics) => {
                stream.push_str(&format!("/{resource} {} Tf\n{} TL\n{} {} Td\n", number(size), number(leading), number(left), number(baseline)));
                for (i, (row, _)) in rows.iter().enumerate() {
                    let bytes = metrics.encode(row).ok_or_else(|| refused("missing_glyph", "The font cannot encode every character."))?;
                    stream.push_str(if i == 0 { "<" } else { "T*\n<" });
                    for b in bytes {
                        stream.push_str(&format!("{b:02X}"));
                    }
                    stream.push_str("> Tj\n");
                }
                (resource.clone(), vec![left; rows.len()], None)
            }
            Writer::Shaped(program, family) => {
                // Right-to-left paragraphs are set against the right edge of the block.
                let rtl: Vec<bool> = self.text.split('\n').map(shaped::base_rtl).collect();
                let mut paragraphs = self.text.split('\n').zip(&rtl).flat_map(|(p, rtl)| p.split(' ').map(move |_| *rtl));
                let mut directions = Vec::with_capacity(rows.len());
                for (row, _) in &rows {
                    let words = row.split(' ').count();
                    let direction = paragraphs.next().unwrap_or(false);
                    paragraphs.by_ref().take(words - 1).for_each(drop);
                    // A wrapped row is ordered from its own first letter, which must agree with its paragraph.
                    if shaped::base_rtl(row) != direction {
                        return Err(refused("text_shaping_bidi_mixed", "A wrapped row would start in the other writing direction and be reordered; nothing was changed."));
                    }
                    directions.push(direction);
                }
                let runs = rows.iter().map(|(row, _)| shaped::shape(program, row)).collect::<Result<Vec<_>, _>>()?;
                let font = shaped::install(document, &page, None, program, family, &runs.iter().collect::<Vec<_>>())?;
                let widest = runs.iter().map(|r| r.advance * size).fold(0., f64::max);
                stream.push_str(&format!("/{} {} Tf\n", font.resource, number(size)));
                let mut lefts = Vec::with_capacity(runs.len());
                for (i, run) in runs.iter().enumerate() {
                    let advance = run.advance * size;
                    let x = if directions[i] { left + widest - advance } else { left };
                    lefts.push(x);
                    stream.push_str(&format!("1 0 0 1 {} {} Tm\n", number(x), number(baseline - i as f64 * leading)));
                    let ops = shaped::actual_text(&rows[i].0, shaped::row_ops(&font, i, run, size, 0.));
                    stream.push_str(&String::from_utf8_lossy(&pdfcraft_content::serialize_ops(&ops)));
                    stream.push('\n');
                }
                (font.resource.clone(), lefts, Some(program.clone()))
            }
        };
        stream.push_str("ET\nQ\n");
        // On a tagged document the block is a paragraph of its own in the tags.
        let tag = crate::below::tagging::adopt(document, self.page, block, control)?;
        if let Some((id, _)) = &tag {
            stream = format!("/P <</MCID {id}>> BDC\n{stream}EMC\n");
        }
        // Shaping adds its font to the page's resources.
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let mut list = old;
        list.push(Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), stream.as_bytes())))));
        document
            .update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list)))
            .map_err(|_| refused("insert_content_unsupported", "The page could not be staged for the text."))?;
        let shown = crate::overlay::displayed_box(&page, document, block).unwrap_or(block);
        let fields = Map::from_iter([
            ("reason".into(), json!("Text inserted.")),
            ("inserted".into(), json!({"page": self.page, "font": resource, "font_size": size, "rows": rows.len(), "rect": shown})),
            ("fallback".into(), plan.as_ref().map_or(Value::Null, Plan::offer)),
        ]);
        *self.placed.lock().map_err(|_| unreadable())? =
            Some(Placed { resource, rows: rows.into_iter().map(|r| r.0).collect(), shaped: program, lefts, baseline, leading, plan });
        Ok(Some(Staged {
            allowed: AllowedChanges { objects: tag.map(|t| t.1).unwrap_or_default().into_iter().chain([page.obj.num]).collect(), new_objects: true, pages: BTreeSet::from([self.page]), moves_text: true, ..Default::default() },
            fields,
        }))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let guard = self.placed.lock().map_err(|_| failure("insert_state", "The insertion record is unavailable."))?;
        let placed = guard.as_ref().ok_or_else(|| failure("insert_state", "The insertion record is unavailable."))?;
        let page = |d: &Document| pdfcraft_model::pages(d).into_iter().nth(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."));
        let (a, b) = (page(before)?, page(after)?);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for key in [b"Contents".as_slice(), b"Resources", b"StructParents"] {
            ad.remove(key);
            bd.remove(key);
        }
        let kept = match &placed.plan {
            _ if placed.shaped.is_some() => placed.shaped.as_ref().is_some_and(|p| shaped::resources_preserved(before, &a, after, &b, p)),
            Some(plan) => plan.resources_preserved(before, &a, after, &b),
            None => fallback::resource_snapshot(before, &a) == fallback::resource_snapshot(after, &b),
        };
        // Only a page that had no key in the tags may be given one.
        let rekeyed = a.dict.contains(b"StructParents") && a.dict.get(b"StructParents") != b.dict.get(b"StructParents");
        if ad != bd || !kept || rekeyed {
            return Err(failure("insert_page_attributes", "Inserting text changed unrelated page attributes or font resources."));
        }
        let (was, now) = (contents(before, &a), contents(after, &b));
        match (was, now) {
            (Some(was), Some(now)) if now.len() == was.len() + 1 && now[..was.len()] == was[..] => {}
            _ => return Err(failure("insert_content", "The page content was not extended by exactly the new text.")),
        }
        let (old, new) = (crate::text_edit::source_lines(before, self.page)?, crate::text_edit::source_lines(after, self.page)?);
        let mut free: Vec<bool> = vec![true; new.len()];
        for line in &old {
            let found = new.iter().enumerate().find(|(i, n)| free[*i] && crate::text_edit::unchanged_line(line, n));
            let Some((i, _)) = found else {
                return Err(failure("insert_existing_text", "Existing text changed or moved."));
            };
            free[i] = false;
        }
        let mut added: Vec<&TextLine> = new.iter().enumerate().filter(|(i, _)| free[*i]).map(|(_, l)| l).collect();
        added.sort_by(|x, y| y.baseline()[1].total_cmp(&x.baseline()[1]));
        let near = |x: f64, y: f64| (x - y).abs() < 0.5;
        // What stood on the page, measured as the placement measured it: a line's own rectangle also holds its leading.
        let standing = crate::below::drawn_boxes(before, &a, None)?;
        if added.len() != placed.rows.len() {
            return Err(failure("insert_rows", "The inserted rows did not read back as written."));
        }
        for (i, ((line, row), left)) in added.iter().zip(&placed.rows).zip(&placed.lefts).enumerate() {
            if let Some(program) = &placed.shaped {
                shaped::verify(after, &b, line, row, program)?;
            }
            let [x, y] = line.baseline();
            let ok = line.text == *row
                && line.font == placed.resource
                && near(line.size, self.size)
                && near(x, *left)
                && near(y, placed.baseline - i as f64 * placed.leading)
                && line.color.iter().zip(self.color).all(|(p, q)| (p - q).abs() < 0.01)
                && placed.plan.as_ref().is_none_or(|plan| plan.matches_font(after, &b, &line.font))
                && standing.iter().all(|o| !overlap([line.rect[0] + 0.01, y - 0.2 * line.size, line.rect[2] - 0.01, y + 0.7 * line.size], *o));
            if !ok {
                return Err(failure("insert_rows", "The inserted text did not read back where and as it was written."));
            }
        }
        Ok(())
    }
}

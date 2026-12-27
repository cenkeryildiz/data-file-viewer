//! Glyph identities and origins from the same pinned interpreter used to render.
//! The low-level callback has no source text-operator sequence number: `seqno`
//! remains null instead of inventing a MuPDF-compatible index.
use super::{checkpoint, limit, mismatch, rounded, unsupported};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, InterpreterCache,
    InterpreterSettings, Paint, PathDrawMode, SoftMask, TransformExt, font::Glyph,
    hayro_syntax::Pdf, interpret_page,
};
use kurbo::{Affine, BezPath, Point, Rect};
use pdfcraft_cos::Document;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

struct GlyphRecord {
    text: String,
    gid: u32,
    origin: [f64; 2],
    rect: [f64; 4],
    color: [f32; 4],
    order: usize,
    font_key: u128,
}
struct Trace<'a> {
    glyphs: Vec<GlyphRecord>,
    error: Option<ErrorBody>,
    control: Option<&'a ExecutionControl>,
    bytes: usize,
    chars: usize,
    font_digests: HashMap<u128, Option<String>>,
}
impl Trace<'_> {
    fn record(
        &mut self,
        glyph: &Glyph<'_>,
        transform: Affine,
        glyph_transform: Affine,
        paint: &Paint<'_>,
        mode: &GlyphDrawMode,
    ) -> Result<(), ErrorBody> {
        checkpoint(self.control)?;
        if !matches!(mode, GlyphDrawMode::Fill) {
            return Err(unsupported());
        }
        let Glyph::Outline(glyph) = glyph else {
            return Err(unsupported());
        };
        if glyph.is_vertical() {
            return Err(unsupported());
        }
        let key = glyph.font_cache_key();
        let digest = self.font_digests.entry(key).or_insert_with(|| {
            glyph
                .font_data()
                .map(|font| crate::verify::digest(font.data.as_ref().as_ref()))
        });
        if digest.is_none() {
            return Err(super::refused(
                "overlay_glyph_source_unavailable",
                "This glyph belongs to a substituted or unsupported source face; its id cannot be used to edit the PDF.",
            ));
        }
        let text = match glyph.as_unicode() {
            Some(hayro::hayro_interpret::hayro_cmap::BfString::Char(c)) => c.to_string(),
            Some(hayro::hayro_interpret::hayro_cmap::BfString::String(s)) => s,
            None => return Err(unsupported()),
        };
        if text.chars().all(char::is_control) {
            return Ok(());
        }
        self.bytes = self.bytes.saturating_add(text.len());
        self.chars = self.chars.saturating_add(text.chars().count());
        if self.glyphs.len() >= crate::text::MAX_TEXT_CHARS
            || self.bytes > crate::text::MAX_TEXT_BYTES
            || self.chars > crate::text::MAX_TEXT_CHARS
        {
            return Err(limit());
        }
        let Paint::Color(color) = paint else {
            return Err(unsupported());
        };
        let color = color.to_rgba().components();
        let advance = f64::from(
            glyph
                .advance_width()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(unsupported)?,
        );
        let matrix = transform * glyph_transform;
        let origin = matrix * Point::ORIGIN;
        let rect = matrix.transform_rect_bbox(Rect::new(0.0, -200.0, advance, 800.0));
        let rect = [rect.x0, rect.y0, rect.x1, rect.y1];
        if rect
            .iter()
            .chain([origin.x, origin.y].iter())
            .any(|v| !v.is_finite())
            || color.iter().any(|v| !v.is_finite())
        {
            return Err(mismatch());
        }
        self.glyphs.push(GlyphRecord {
            text,
            gid: glyph.glyph_id().to_u32(),
            origin: [origin.x, origin.y],
            rect,
            color,
            font_key: key,
            order: self.glyphs.len(),
        });
        Ok(())
    }
}
impl<'a> Device<'a> for Trace<'_> {
    fn set_soft_mask(&mut self, mask: Option<SoftMask<'a>>) {
        if mask.is_some() {
            self.error = Some(unsupported());
        }
    }
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {
        self.error = Some(unsupported());
    }
    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        paint: &Paint<'a>,
        mode: &GlyphDrawMode,
    ) {
        if self.error.is_none()
            && let Err(error) = self.record(glyph, transform, glyph_transform, paint, mode)
        {
            self.error = Some(error);
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: Affine) {}
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

pub(super) fn enrich(
    document: &Document,
    source_reader: &Document,
    page: usize,
    source_fonts: &[String],
    spans: &mut [Value],
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    checkpoint(control)?;
    let selected_page = pdfcraft_model::pages(source_reader)
        .get(page)
        .cloned()
        .ok_or_else(unsupported)?;
    let resources = selected_page
        .dict
        .get(b"Resources")
        .map(|v| source_reader.resolve(v));
    let fonts = resources
        .as_ref()
        .and_then(|v| v.as_dict())
        .and_then(|v| v.get(b"Font"))
        .map(|v| source_reader.resolve(v));
    let mut source_programs = HashMap::new();
    let mut decoded = 0usize;
    let mut seen = HashSet::new();
    if let Some(fonts) = fonts.as_ref().and_then(|v| v.as_dict()) {
        if fonts.len() > 1024 {
            return Err(limit());
        }
        let mut by_reference = HashMap::new();
        for name in source_fonts {
            checkpoint(control)?;
            let Some(font) = fonts.get(name.as_bytes()) else {
                return Err(unsupported());
            };
            let pdfcraft_cos::Object::Ref(reference) = font else {
                return Err(unsupported());
            };
            if seen.insert(reference.num)
                && let Ok(program) =
                    crate::fonts::get_font(source_reader, reference.num, String::new(), control)
            {
                decoded = decoded.saturating_add(program.data.len());
                if decoded > super::MAX_FONT_DECODED_BYTES {
                    return Err(limit());
                }
                by_reference.insert(reference.num, crate::verify::digest(&program.data));
            }
            if let Some(digest) = by_reference.get(&reference.num) {
                source_programs.insert(name.clone(), digest.clone());
            }
        }
    }
    checkpoint(control)?;
    let pdf = Pdf::new(Arc::clone(document.bytes())).map_err(|_| unsupported())?;
    let selected = pdf.pages().get(page).ok_or_else(unsupported)?;
    let (width, height) = selected.render_dimensions();
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        selected.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        &cache,
        selected.xref(),
        InterpreterSettings::default(),
    );
    let mut trace = Trace {
        glyphs: Vec::new(),
        error: None,
        control,
        bytes: 0,
        chars: 0,
        font_digests: HashMap::new(),
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interpret_page(selected, &mut context, &mut trace)
    }))
    .map_err(|_| unsupported())?;
    if let Some(error) = trace.error {
        return Err(error);
    }
    checkpoint(control)?;
    let mut used = vec![false; trace.glyphs.len()];
    let mut work = 0usize;
    if spans.len() != source_fonts.len() {
        return Err(mismatch());
    }
    for (span, source_font) in spans.iter_mut().zip(source_fonts) {
        let expected_program=source_programs.get(source_font).ok_or_else(||super::refused("overlay_glyph_source_unavailable","This source run has no supported embedded font program; its glyph ids cannot be used to edit the PDF."))?;
        let source = span["bbox"].as_array().ok_or_else(mismatch)?;
        let rect = source
            .iter()
            .map(|v| v.as_f64().ok_or_else(mismatch))
            .collect::<Result<Vec<_>, _>>()?;
        let text = span["text"].as_str().ok_or_else(mismatch)?;
        let mut found = None;
        for start in 0..trace.glyphs.len() {
            let mut candidate = String::new();
            for (index, glyph) in trace.glyphs.iter().enumerate().skip(start) {
                work += 1;
                if work > super::MAX_MATCH_WORK {
                    return Err(limit());
                }
                let x = (glyph.rect[0] + glyph.rect[2]) * 0.5;
                let y = (glyph.rect[1] + glyph.rect[3]) * 0.5;
                if used[index]
                    || x < rect[0] - 0.05
                    || x > rect[2] + 0.05
                    || y < rect[1] - 0.05
                    || y > rect[3] + 0.05
                {
                    break;
                }
                candidate.push_str(&glyph.text);
                if candidate == text {
                    if found.replace((start, index + 1)).is_some() {
                        return Err(mismatch());
                    }
                    break;
                }
                if !text.starts_with(&candidate) {
                    break;
                }
            }
        }
        let (start, end) = found.ok_or_else(mismatch)?;
        let glyphs = &trace.glyphs[start..end];
        let first = glyphs.first().ok_or_else(mismatch)?;
        if glyphs.iter().any(|g| {
            trace.font_digests.get(&g.font_key).and_then(Option::as_ref) != Some(expected_program)
        }) {
            return Err(super::refused(
                "overlay_glyph_source_unavailable",
                "The rendered face does not match this source run's embedded program; glyph ids were left unavailable.",
            ));
        }
        if glyphs.iter().any(|g| g.color != first.color) {
            return Err(mismatch());
        }
        let chars=glyphs.iter().flat_map(|g|g.text.chars().map(move|c|json!({"u":u32::from(c),"gid":g.gid,"origin":g.origin.map(rounded),"bbox":g.rect.map(rounded)}))).collect::<Vec<_>>();
        let object = span.as_object_mut().ok_or_else(mismatch)?;
        object.insert("chars".into(), json!(chars));
        object.insert("seqno".into(), Value::Null);
        object.insert("paint_order".into(), json!(first.order));
        object.insert("glyph_id_space".into(), json!("embedded_font"));
        object.insert("font_sha256".into(), json!(expected_program));
        object.insert("color".into(), json!(&first.color[..3]));
        object.insert("opacity".into(), json!(first.color[3]));
        used[start..end].fill(true);
    }
    if used.iter().any(|used| !*used) {
        return Err(mismatch());
    }
    Ok(())
}

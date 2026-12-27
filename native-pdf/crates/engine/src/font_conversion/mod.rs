//! OpenType packaging for name-keyed CFF1 programs already embedded in a PDF.
//! The original CFF bytes, glyph order, charstrings and hints remain unchanged.
//! Only Unicode meanings proven by source glyph names are addressable by cmap.
use super::{MAX_FONT_BYTES, checkpoint, invalid, limit, unsupported};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use skrifa::raw::{
    FontRead,
    model::pen::OutlinePen,
    ps::{cff::CffFontRef, cs::NopFilterSink, type1::Type1Font},
    types::GlyphId,
};
use std::collections::BTreeMap;
mod type1_metadata;

const MAX_GLYPHS: u32 = 4096;
const MAX_COMMANDS: usize = 1_000_000;

/// Names and style come from parsed source metadata, rather than a generated
/// Regular label for every font. Required OpenType numeric fields use the
/// conventional class only for recognized source weight names.
#[derive(Default)]
struct SourceMetadata {
    family: String,
    full: String,
    weight: String,
    italic: i32,
    fixed: bool,
    underline_position: i16,
    underline_thickness: i16,
}
impl SourceMetadata {
    fn weight_class(&self) -> Result<u16, ErrorBody> {
        match self.weight.to_ascii_lowercase().as_str() {
            "thin" => Ok(100),
            "extralight" | "ultralight" => Ok(200),
            "light" => Ok(300),
            "regular" | "normal" | "roman" | "book" | "" => Ok(400),
            "medium" => Ok(500),
            "semibold" | "demibold" => Ok(600),
            "bold" => Ok(700),
            "extrabold" | "ultrabold" => Ok(800),
            "black" | "heavy" => Ok(900),
            _ => Err(unsupported()),
        }
    }
    fn subfamily(&self) -> Result<String, ErrorBody> {
        let weight = self.weight_class()?;
        Ok(match (weight >= 700, self.italic != 0) {
            (true, true) => "Bold Italic",
            (true, false) => "Bold",
            (false, true) => "Italic",
            (false, false) => {
                if self.weight.is_empty() {
                    "Regular"
                } else {
                    &self.weight
                }
            }
        }
        .to_owned())
    }
}

/// A bounded unhinted Type2 pen, analogous to the existing Python reference's
/// T2CharStringPen. Coordinates and widths come only from the parsed source.
#[derive(Default)]
struct Type2Pen {
    bytes: Vec<u8>,
    x: f32,
    y: f32,
    invalid: bool,
    commands: usize,
    bounds: Bounds,
}
impl Type2Pen {
    fn number(&mut self, value: f32) {
        if !value.is_finite() || !(-32768.0..32768.0).contains(&value) {
            self.invalid = true;
            return;
        }
        self.bytes.push(255);
        self.bytes
            .extend_from_slice(&((f64::from(value) * 65536.0).round() as i32).to_be_bytes());
    }
    fn delta(&mut self, x: f32, y: f32) {
        self.number(x - self.x);
        self.number(y - self.y);
        self.x = x;
        self.y = y;
    }
    fn begin(&mut self) -> bool {
        self.commands = self.commands.saturating_add(1);
        if self.commands > MAX_COMMANDS || self.bytes.len() > (1 << 20) {
            self.invalid = true;
            return false;
        }
        !self.invalid
    }
}
impl OutlinePen for Type2Pen {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.begin() {
            self.bounds.move_to(x, y);
            self.delta(x, y);
            self.bytes.push(21)
        }
    }
    fn line_to(&mut self, x: f32, y: f32) {
        if self.begin() {
            self.bounds.line_to(x, y);
            self.delta(x, y);
            self.bytes.push(5)
        }
    }
    fn quad_to(&mut self, _cx: f32, _cy: f32, _x: f32, _y: f32) {
        self.invalid = true;
    }
    fn curve_to(&mut self, cx: f32, cy: f32, dx: f32, dy: f32, x: f32, y: f32) {
        if self.begin() {
            self.bounds.curve_to(cx, cy, dx, dy, x, y);
            self.delta(cx, cy);
            self.delta(dx, dy);
            self.delta(x, y);
            self.bytes.push(8)
        }
    }
    fn close(&mut self) {
        self.bounds.close();
    }
}

fn cff_index(items: &[Vec<u8>]) -> Result<Vec<u8>, ErrorBody> {
    let mut out = Vec::new();
    u16v(&mut out, u16::try_from(items.len()).map_err(|_| limit())?);
    if items.is_empty() {
        return Ok(out);
    }
    out.push(4);
    let mut offset = 1u32;
    u32v(&mut out, offset);
    for item in items {
        offset = offset
            .checked_add(u32::try_from(item.len()).map_err(|_| limit())?)
            .ok_or_else(limit)?;
        u32v(&mut out, offset)
    }
    for item in items {
        out.extend_from_slice(item);
        if out.len() > MAX_FONT_BYTES {
            return Err(limit());
        }
    }
    Ok(out)
}
fn dict_number(out: &mut Vec<u8>, n: usize) -> Result<(), ErrorBody> {
    out.push(29);
    out.extend_from_slice(&i32::try_from(n).map_err(|_| limit())?.to_be_bytes());
    Ok(())
}

pub(super) fn convert_type1(
    data: &[u8],
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    checkpoint(control)?;
    if data.len() > MAX_FONT_BYTES {
        return Err(limit());
    }
    let source = Type1Font::new(data).map_err(|_| unsupported())?;
    if source.upem() != 1000 || source.num_glyphs() < 2 {
        return Err(unsupported());
    }
    if source.num_glyphs() > MAX_GLYPHS {
        return Err(limit());
    }
    let name = source
        .name()
        .filter(|n| !n.is_empty() && n.len() <= 255 && n.bytes().all(|b| b > 32 && b < 127))
        .ok_or_else(unsupported)?;
    if source.matrix() != skrifa::raw::ps::transform::FontMatrix::IDENTITY {
        return Err(unsupported());
    }
    let mut metadata = SourceMetadata {
        family: source.family_name().unwrap_or(name).to_owned(),
        full: source.full_name().unwrap_or(name).to_owned(),
        weight: source.weight().unwrap_or("").to_owned(),
        italic: source
            .italic_angle()
            .checked_mul(65536)
            .ok_or_else(unsupported)?,
        fixed: source.is_fixed_pitch(),
        underline_position: i16::try_from(source.underline_position())
            .map_err(|_| unsupported())?,
        underline_thickness: i16::try_from(source.underline_thickness())
            .map_err(|_| unsupported())?,
    };
    type1_metadata::apply(data, &mut metadata)?;
    let mut names = Vec::new();
    let mut programs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut commands = 0usize;
    let mut bytes = 0usize;
    let mut bounds = Bounds::default();
    for id in 0..source.num_glyphs() {
        checkpoint(control)?;
        let gid = GlyphId::new(id);
        let glyph_name = source
            .glyph_name(gid)
            .filter(|s| s.len() <= 255)
            .ok_or_else(invalid)?;
        if !glyph_name.is_ascii()
            || !seen.insert(glyph_name)
            || (id == 0 && glyph_name != ".notdef")
        {
            return Err(unsupported());
        }
        if id > 0 {
            names.push(glyph_name.as_bytes().to_vec())
        }
        let mut pen = Type2Pen::default();
        let width = source
            .evaluate_charstring(gid, &mut NopFilterSink::new(&mut pen))
            .map_err(|_| invalid())?
            .ok_or_else(unsupported)?
            .to_f32();
        // The public draw convenience method clamps negative advances to zero.
        // Font conversion must refuse those rather than rewrite source metrics.
        if pen.invalid || width < 0.0 {
            return Err(unsupported());
        }
        if pen.bounds.seen {
            bounds.point(pen.bounds.min_x, pen.bounds.min_y);
            bounds.point(pen.bounds.max_x, pen.bounds.max_y)
        }
        commands = commands.saturating_add(pen.commands);
        if commands > MAX_COMMANDS {
            return Err(limit());
        }
        let mut prefix = Type2Pen::default();
        prefix.number(width);
        if prefix.invalid {
            return Err(unsupported());
        }
        prefix.bytes.extend(pen.bytes);
        prefix.bytes.push(14);
        bytes = bytes.saturating_add(prefix.bytes.len());
        if bytes > MAX_FONT_BYTES / 2 {
            return Err(limit());
        }
        programs.push(prefix.bytes);
    }
    let name_index = cff_index(&[name.as_bytes().to_vec()])?;
    let strings = cff_index(&names)?;
    // Each offset is a fixed-width DICT integer. The Top DICT length therefore
    // does not change when final section positions are filled in.
    let top_len = 44usize;
    let top_index_len = 11 + top_len;
    let charset_offset = 4 + name_index.len() + top_index_len + strings.len() + 2;
    let charstrings_offset = charset_offset + 1 + 2 * names.len();
    let mut top = Vec::new();
    for n in bounds.box_i16()? {
        top.push(29);
        top.extend_from_slice(&i32::from(n).to_be_bytes())
    }
    top.push(5);
    dict_number(&mut top, charset_offset)?;
    top.push(15);
    dict_number(&mut top, charstrings_offset)?;
    top.push(17);
    dict_number(&mut top, 0)?;
    dict_number(&mut top, 0)?;
    top.push(18);
    let mut cff = vec![1, 0, 4, 4];
    cff.extend(name_index);
    cff.extend(cff_index(&[top])?);
    cff.extend(strings);
    cff.extend([0, 0]);
    cff.push(0);
    for id in 0..names.len() {
        u16v(&mut cff, u16::try_from(391 + id).map_err(|_| limit())?)
    }
    cff.extend(cff_index(&programs)?);
    wrap_cff_with_metadata(&cff, Some(metadata), control)
}

#[derive(Default)]
struct Bounds {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    seen: bool,
    invalid: bool,
    commands: usize,
    current: [f32; 2],
}
impl Bounds {
    fn point(&mut self, x: impl Into<f64>, y: impl Into<f64>) {
        let x = x.into();
        let y = y.into();
        self.commands = self.commands.saturating_add(1);
        if !x.is_finite() || !y.is_finite() || self.commands > MAX_COMMANDS {
            self.invalid = true;
            return;
        }
        if !self.seen {
            (self.min_x, self.min_y, self.max_x, self.max_y) = (x, y, x, y);
            self.seen = true;
        } else {
            self.min_x = self.min_x.min(x);
            self.min_y = self.min_y.min(y);
            self.max_x = self.max_x.max(x);
            self.max_y = self.max_y.max(y);
        }
    }
    fn box_i16(&self) -> Result<[i16; 4], ErrorBody> {
        if self.invalid {
            return Err(limit());
        }
        let coordinates = [
            self.min_x.floor(),
            self.min_y.floor(),
            self.max_x.ceil(),
            self.max_y.ceil(),
        ];
        if coordinates
            .iter()
            .any(|v| !v.is_finite() || *v < f64::from(i16::MIN) || *v > f64::from(i16::MAX))
        {
            return Err(unsupported());
        }
        Ok(coordinates.map(|v| v as i16))
    }
}
impl OutlinePen for Bounds {
    fn move_to(&mut self, x: f32, y: f32) {
        self.point(x, y);
        self.current = [x, y];
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.point(x, y);
        self.current = [x, y];
    }
    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let [px, py] = self.current;
        self.curve_to(
            px + (cx - px) * 2.0 / 3.0,
            py + (cy - py) * 2.0 / 3.0,
            x + (cx - x) * 2.0 / 3.0,
            y + (cy - y) * 2.0 / 3.0,
            x,
            y,
        );
    }
    fn curve_to(&mut self, cx: f32, cy: f32, dx: f32, dy: f32, x: f32, y: f32) {
        if [cx, cy, dx, dy, x, y].iter().any(|v| !v.is_finite()) {
            self.invalid = true;
            return;
        }
        let p = [self.current, [cx, cy], [dx, dy], [x, y]];
        // Tight cubic extrema: control points generally lie outside the actual
        // outline and must not become a false horizontal side bearing.
        for axis in 0..2 {
            let [p0, p1, p2, p3] = p.map(|v| f64::from(v[axis]));
            let a = -p0 + 3.0 * p1 - 3.0 * p2 + p3;
            let b = 2.0 * (p0 - 2.0 * p1 + p2);
            let c = p1 - p0;
            let mut roots = [f64::NAN; 2];
            if a.abs() < 1e-12 {
                if b.abs() > 1e-12 {
                    roots[0] = -c / b;
                }
            } else {
                let disc = b * b - 4.0 * a * c;
                if disc >= 0.0 {
                    let s = disc.sqrt();
                    roots = [(-b + s) / (2.0 * a), (-b - s) / (2.0 * a)];
                }
            }
            for t in roots.into_iter().filter(|t| *t > 0.0 && *t < 1.0) {
                let u = 1.0 - t;
                let eval = |axis: usize| {
                    u * u * u * f64::from(p[0][axis])
                        + 3.0 * u * u * t * f64::from(p[1][axis])
                        + 3.0 * u * t * t * f64::from(p[2][axis])
                        + t * t * t * f64::from(p[3][axis])
                };
                self.point(eval(0), eval(1));
            }
        }
        self.point(x, y);
        self.current = [x, y];
    }
    fn close(&mut self) {}
}

fn u16v(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn i16v(out: &mut Vec<u8>, value: i16) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn u32v(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}
fn zeros(count: usize) -> Vec<u8> {
    vec![0; count]
}

pub(super) fn wrap_cff(
    data: &[u8],
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    wrap_cff_with_metadata(data, None, control)
}
fn wrap_cff_with_metadata(
    data: &[u8],
    source_metadata: Option<SourceMetadata>,
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    checkpoint(control)?;
    if data.len() > MAX_FONT_BYTES {
        return Err(limit());
    }
    let table = skrifa::raw::tables::cff::Cff::read(data.into()).map_err(|_| invalid())?;
    if table.top_dicts().count() != 1 || table.names().count() != 1 {
        return Err(unsupported());
    }
    let cff = CffFontRef::new_cff(data, 0, None).map_err(|_| invalid())?;
    if cff.is_cid() || cff.num_glyphs() < 2 {
        return Err(unsupported());
    }
    if cff.num_glyphs() > MAX_GLYPHS {
        return Err(limit());
    }
    let upem = u16::try_from(cff.upem())
        .ok()
        .filter(|v| (16..=16_384).contains(v))
        .ok_or_else(unsupported)?;
    // SFNT applies the CFF FontMatrix itself. A non-default matrix could make
    // hmtx metrics disagree with the retained table, so keep such inputs explicit.
    if let Some(matrix) = cff.matrix()
        && (matrix.scale != i32::from(upem)
            || matrix.matrix != skrifa::raw::ps::transform::FontMatrix::IDENTITY)
    {
        return Err(unsupported());
    }
    let charset = cff.charset().ok_or_else(unsupported)?;
    let metadata = cff.metadata().ok_or_else(invalid)?;
    let name = metadata
        .name()
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .ok_or_else(unsupported)?;
    if !name.is_ascii() || name.bytes().any(|b| b <= 32 || b >= 127) {
        return Err(unsupported());
    }
    let style = source_metadata.unwrap_or_else(|| SourceMetadata {
        family: metadata.family_name().unwrap_or(name).to_owned(),
        full: metadata.full_name().unwrap_or(name).to_owned(),
        weight: metadata.weight().unwrap_or("").to_owned(),
        italic: metadata.italic_angle().to_bits(),
        fixed: metadata.is_fixed_pitch(),
        underline_position: metadata
            .underline_position()
            .to_f64()
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
        underline_thickness: metadata
            .underline_thickness()
            .to_f64()
            .round()
            .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
    });
    let subfont = cff.subfont(0, &[]).map_err(|_| invalid())?;
    let mut mappings = BTreeMap::new();
    let mut ambiguous = std::collections::BTreeSet::new();
    let mut widths = Vec::new();
    let mut boxes = Vec::new();
    let mut total_commands = 0usize;
    for id in 0..cff.num_glyphs() {
        checkpoint(control)?;
        let gid = GlyphId::new(id);
        let sid = charset.string_id(gid).map_err(|_| invalid())?;
        let glyph_name = cff
            .string(sid)
            .and_then(|s| std::str::from_utf8(s).ok())
            .filter(|s| s.len() <= 255)
            .ok_or_else(invalid)?;
        if id != 0
            && let Some(ch) = read_fonts::ps::agl::name_to_char(glyph_name)
        {
            let ch = u32::from(ch);
            if mappings.insert(ch, id).is_some() {
                ambiguous.insert(ch);
            }
        }
        let mut bounds = Bounds::default();
        let width = cff
            .evaluate_charstring(&subfont, gid, &[], &mut NopFilterSink::new(&mut bounds))
            .map_err(|_| invalid())?
            .ok_or_else(unsupported)?
            .to_f32();
        if !width.is_finite() || !(0.0..=f32::from(u16::MAX)).contains(&width) {
            return Err(unsupported());
        }
        widths.push(width.round() as u16);
        total_commands = total_commands.saturating_add(bounds.commands);
        if total_commands > MAX_COMMANDS {
            return Err(limit());
        }
        boxes.push(bounds.box_i16()?);
    }
    // A naming alias can prove a character without proving which of two glyph
    // programs the PDF intended. Do not invent a default shape for that slot.
    for ch in ambiguous {
        mappings.remove(&ch);
    }
    if mappings.is_empty() {
        return Err(unsupported());
    }
    build(
        data,
        (name, &style),
        upem,
        &widths,
        &boxes,
        &mappings,
        control,
    )
}

fn build(
    data: &[u8],
    names_and_style: (&str, &SourceMetadata),
    upem: u16,
    widths: &[u16],
    boxes: &[[i16; 4]],
    mappings: &BTreeMap<u32, u32>,
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    let (name, style) = names_and_style;
    let weight = style.weight_class()?;
    let count = u16::try_from(widths.len()).map_err(|_| limit())?;
    let bbox = boxes.iter().fold([0i16; 4], |a, b| {
        [
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ]
    });
    let mut head = Vec::new();
    for v in [0x0001_0000, 0x0001_0000, 0, 0x5f0f_3cf5] {
        u32v(&mut head, v)
    }
    u16v(&mut head, 3);
    u16v(&mut head, upem);
    head.extend(zeros(16));
    for v in bbox {
        i16v(&mut head, v)
    }
    let mac_style = u16::from(weight >= 700) | (u16::from(style.italic != 0) << 1);
    for v in [mac_style, 8, 2, 0, 0] {
        u16v(&mut head, v)
    }
    let ascender = bbox[3].max(1);
    let descender = bbox[1].min(0);
    let mut hhea = Vec::new();
    u32v(&mut hhea, 0x0001_0000);
    for v in [ascender, descender, 0] {
        i16v(&mut hhea, v)
    }
    u16v(&mut hhea, widths.iter().copied().max().unwrap_or(0));
    let mut min_lsb = i16::MAX;
    let mut min_rsb = i32::MAX;
    let mut extent = i32::MIN;
    let mut hmtx = Vec::new();
    for (width, b) in widths.iter().zip(boxes) {
        u16v(&mut hmtx, *width);
        i16v(&mut hmtx, b[0]);
        min_lsb = min_lsb.min(b[0]);
        min_rsb = min_rsb.min(i32::from(*width) - i32::from(b[2]));
        extent = extent.max(i32::from(b[2]));
    }
    for v in [i32::from(min_lsb), min_rsb, extent, 1, 0, 0, 0, 0, 0, 0, 0] {
        i16v(&mut hhea, i16::try_from(v).map_err(|_| unsupported())?)
    }
    u16v(&mut hhea, count);
    let mut maxp = Vec::new();
    u32v(&mut maxp, 0x0000_5000);
    u16v(&mut maxp, count);
    let mut cmap = Vec::new();
    u16v(&mut cmap, 0);
    u16v(&mut cmap, 1);
    u16v(&mut cmap, 3);
    u16v(&mut cmap, 10);
    u32v(&mut cmap, 12);
    u16v(&mut cmap, 12);
    u16v(&mut cmap, 0);
    u32v(&mut cmap, 16 + 12 * mappings.len() as u32);
    u32v(&mut cmap, 0);
    u32v(&mut cmap, mappings.len() as u32);
    for (ch, gid) in mappings {
        u32v(&mut cmap, *ch);
        u32v(&mut cmap, *ch);
        u32v(&mut cmap, *gid)
    }
    let mut post = zeros(32);
    post.get_mut(..4)
        .ok_or_else(invalid)?
        .copy_from_slice(&0x0003_0000u32.to_be_bytes());
    post[4..8].copy_from_slice(&style.italic.to_be_bytes());
    // PostScript stores the underline centre; OpenType post stores its top.
    // https://learn.microsoft.com/en-us/typography/opentype/spec/post
    let underline_top = i16::try_from(
        i32::from(style.underline_position) + i32::from(style.underline_thickness) / 2,
    )
    .map_err(|_| unsupported())?;
    post[8..10].copy_from_slice(&underline_top.to_be_bytes());
    post[10..12].copy_from_slice(&style.underline_thickness.to_be_bytes());
    post[12..16].copy_from_slice(&u32::from(style.fixed).to_be_bytes());
    let mut os2 = Vec::new();
    u16v(&mut os2, 0);
    i16v(
        &mut os2,
        (widths.iter().map(|v| u32::from(*v)).sum::<u32>() / u32::from(count)).min(i16::MAX as u32)
            as i16,
    );
    for v in [weight, 5, 0] {
        u16v(&mut os2, v)
    }
    os2.extend(zeros(22));
    os2.extend(zeros(10));
    os2.extend(zeros(16));
    os2.extend_from_slice(b"DFVP");
    let selection = if weight >= 700 { 0x20 } else { 0 } | if style.italic != 0 { 1 } else { 0 };
    u16v(&mut os2, if selection == 0 { 0x0040 } else { selection });
    let first = mappings
        .first_key_value()
        .map(|(c, _)| *c)
        .ok_or_else(unsupported)?;
    let last = mappings
        .last_key_value()
        .map(|(c, _)| *c)
        .ok_or_else(unsupported)?;
    u16v(&mut os2, first.min(0xffff) as u16);
    u16v(&mut os2, last.min(0xffff) as u16);
    i16v(&mut os2, ascender);
    i16v(&mut os2, descender);
    i16v(&mut os2, 0);
    u16v(&mut os2, ascender as u16);
    u16v(
        &mut os2,
        u16::try_from(-i32::from(descender)).map_err(|_| unsupported())?,
    );
    let mut names = Vec::new();
    u16v(&mut names, 0);
    u16v(&mut names, 4);
    u16v(&mut names, 54);
    let family = style.family.as_str();
    let subfamily = style.subfamily()?;
    let mut storage = Vec::new();
    for (id, value) in [
        (1, family),
        (2, subfamily.as_str()),
        (4, style.full.as_str()),
        (6, name),
    ] {
        for v in [3, 1, 0x0409, id] {
            u16v(&mut names, v)
        }
        let encoded = value
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect::<Vec<_>>();
        u16v(
            &mut names,
            u16::try_from(encoded.len()).map_err(|_| limit())?,
        );
        u16v(
            &mut names,
            u16::try_from(storage.len()).map_err(|_| limit())?,
        );
        storage.extend(encoded);
    }
    names.extend(storage);
    let tables = BTreeMap::from([
        (*b"CFF ", data.to_vec()),
        (*b"OS/2", os2),
        (*b"cmap", cmap),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"maxp", maxp),
        (*b"name", names),
        (*b"post", post),
    ]);
    sfnt(tables, control)
}

fn checksum(data: &[u8]) -> u32 {
    let mut sum = 0u32;
    for bytes in data.chunks(4) {
        let mut word = [0u8; 4];
        for (dst, src) in word.iter_mut().zip(bytes) {
            *dst = *src
        }
        sum = sum.wrapping_add(u32::from_be_bytes(word));
    }
    sum
}
fn sfnt(
    tables: BTreeMap<[u8; 4], Vec<u8>>,
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    let n = u16::try_from(tables.len()).map_err(|_| limit())?;
    let selector = n.ilog2() as u16;
    let range = (1u16 << selector) * 16;
    let mut out = Vec::new();
    out.extend_from_slice(b"OTTO");
    for v in [n, range, selector, n * 16 - range] {
        u16v(&mut out, v)
    }
    let mut payload = Vec::new();
    let mut head_offset = None;
    let base = 12 + 16 * usize::from(n);
    for (tag, bytes) in tables {
        checkpoint(control)?;
        let offset = base.checked_add(payload.len()).ok_or_else(limit)?;
        if tag == *b"head" {
            head_offset = Some(offset)
        }
        out.extend_from_slice(&tag);
        u32v(&mut out, checksum(&bytes));
        u32v(&mut out, u32::try_from(offset).map_err(|_| limit())?);
        u32v(&mut out, u32::try_from(bytes.len()).map_err(|_| limit())?);
        payload.extend(bytes);
        while payload.len() % 4 != 0 {
            payload.push(0)
        }
        if base.saturating_add(payload.len()) > MAX_FONT_BYTES {
            return Err(limit());
        }
    }
    out.extend(payload);
    let adjustment = 0xb1b0_afbau32.wrapping_sub(checksum(&out));
    let offset = head_offset
        .ok_or_else(invalid)?
        .checked_add(8)
        .ok_or_else(limit)?;
    out.get_mut(offset..offset.checked_add(4).ok_or_else(limit)?)
        .ok_or_else(invalid)?
        .copy_from_slice(&adjustment.to_be_bytes());
    checkpoint(control)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use skrifa::raw::TableProvider;

    #[test]
    fn cubic_bounds_use_the_curve_extremum_not_its_control_points() {
        let mut bounds = Bounds::default();
        bounds.move_to(100.0, 0.0);
        bounds.curve_to(-500.0, 400.0, -500.0, 600.0, 100.0, 800.0);
        assert_eq!(bounds.box_i16().unwrap(), [-350, 0, 100, 800]);
    }

    #[test]
    fn literal_type1_metadata_retains_fractional_slant_and_lowercase_fixed_pitch() {
        let mut style = SourceMetadata::default();
        type1_metadata::apply(b"%!PS\n% /ItalicAngle 99\n/Notice (/isFixedPitch false) def\n/Foo {/ItalicAngle 18 def} def\n/isFixedPitch true def\n/ItalicAngle -12.5 def\n/UnderlinePosition -120 def\n/UnderlineThickness 40 def\ncurrentfile eexec ignored",&mut style).unwrap();
        assert!(style.fixed);
        assert_eq!(style.italic, -819200);
        assert_eq!(style.underline_position, -120);
        assert_eq!(style.underline_thickness, 40);
        assert_eq!(style.subfamily().unwrap(), "Italic");
        assert!(
            type1_metadata::apply(b"/ItalicAngle -12 def /ItalicAngle 0 def", &mut style).is_err()
        );
        assert!(type1_metadata::apply(b"/isFixedPitch 1 def", &mut style).is_err());
        assert_eq!(read_fonts::ps::agl::name_to_char("sigma"), Some('σ'));
        assert_eq!(read_fonts::ps::agl::name_to_char("A.alt"), Some('A'));
        assert_eq!(read_fonts::ps::agl::name_to_char("f_f_i"), None);
    }

    fn cff_fixture() -> Vec<u8> {
        let name = cff_index(&[b"NativeTest".to_vec()]).unwrap();
        let charset_offset = 4 + name.len() + 34 + 2 + 2;
        let mut top = Vec::new();
        dict_number(&mut top, charset_offset).unwrap();
        top.push(15);
        dict_number(&mut top, charset_offset + 3).unwrap();
        top.push(17);
        dict_number(&mut top, 0).unwrap();
        dict_number(&mut top, 0).unwrap();
        top.push(18);
        let notdef = vec![248, 136, 14];
        let a = vec![
            248, 136, 139, 139, 21, 239, 139, 139, 239, 39, 139, 139, 39, 5, 14,
        ];
        let mut data = vec![1, 0, 4, 4];
        data.extend(name);
        data.extend(cff_index(&[top]).unwrap());
        data.extend([0, 0, 0, 0, 0, 0, 34]);
        data.extend(cff_index(&[notdef, a]).unwrap());
        data
    }

    #[test]
    fn cff_wrapping_preserves_source_and_proven_unicode_metrics() {
        let source = cff_fixture();
        let data = wrap_cff(&source, None).unwrap();
        assert_eq!(super::super::sfnt_mime(&data).unwrap(), "font/otf");
        assert_eq!(checksum(&data), 0xb1b0_afba);
        let font = skrifa::FontRef::new(&data).unwrap();
        assert_eq!(font.cff().unwrap().offset_data().as_bytes(), source);
        assert_eq!(
            font.cmap()
                .unwrap()
                .map_codepoint('A' as u32)
                .unwrap()
                .to_u32(),
            1
        );
        assert!(font.cmap().unwrap().map_codepoint('B' as u32).is_none());
        assert_eq!(
            font.hmtx().unwrap().h_metrics().get(1).unwrap().advance(),
            500
        );
        assert_eq!(font.maxp().unwrap().num_glyphs(), 2);
        assert_eq!(font.hhea().unwrap().number_of_h_metrics(), 2);
    }

    #[test]
    fn conversion_refuses_invalid_inputs_and_obeys_cancellation() {
        assert!(wrap_cff(&[1, 0, 4, 4], None).is_err());
        assert_eq!(
            convert_type1(b"%!PS not a font", None).unwrap_err().reason,
            "unsupported_font_format"
        );
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            wrap_cff(&cff_fixture(), Some(&control)).unwrap_err().code,
            "CANCELLED"
        );
        let mut pen = Type2Pen::default();
        pen.move_to(f32::NAN, 0.0);
        assert!(pen.invalid);
        let mut pen = Type2Pen::default();
        pen.line_to(40000.0, 0.0);
        assert!(pen.invalid);
        let mut pen = Type2Pen::default();
        pen.quad_to(1.0, 2.0, 3.0, 4.0);
        assert!(pen.invalid);
    }
}

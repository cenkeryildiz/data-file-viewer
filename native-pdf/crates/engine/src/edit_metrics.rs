//! The pinned reader encodes from /ToUnicode alone: it splits mixed-width codes but writes one width,
//! and it follows neither /UseCMap nor the glyph behind a CID. Keep its metrics, and for a Type 0 font
//! with an embedded CMap decide here which literal codes may be written.
use pdfcraft_cos::{Dict, Document, ObjRef, Object, Stream};
use pdfcraft_fonts::pdf::Metrics as ReaderMetrics;
use skrifa::{FontRef, GlyphId, MetadataProvider, raw::TableProvider};

const MAX_DEPTH: usize = 4;
const MAX_RANGES: usize = 1 << 16;
const AMBIGUOUS: &str = "source_encoding_ambiguous";
const USECMAP: &str = "source_cmap_usecmap";
const MIXED: &str = "source_cmap_mixed_codespace";
const VERTICAL: &str = "source_font_vertical";

#[derive(Clone, Debug)]
pub(crate) struct Metrics {
    source: ReaderMetrics,
    write: Write,
}

#[derive(Clone, Debug)]
enum Write {
    Reader,
    /// Mixed widths, or codes that are not their CIDs over a program with a Unicode cmap: each character needs code -> CID -> GID -> Unicode.
    Verified(Box<Proof>),
    Refused(&'static str),
}

#[derive(Clone, Debug)]
struct Proof {
    map: Cmap,
    /// `/CIDToGIDMap` when it is a stream.
    gids: Option<Vec<u8>>,
    program: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
struct Cmap {
    spaces: Vec<(Vec<u8>, Vec<u8>)>,
    /// (code length, first code, last code, first CID); a base's entries precede its overrides.
    ranges: Vec<(usize, u32, u32, u32)>,
    inherits: bool,
    /// Set by the vertical-writing adapter, which alone may read a `/WMode 1` CMap.
    downward: bool,
}

impl std::ops::Deref for Metrics {
    type Target = ReaderMetrics;
    fn deref(&self) -> &ReaderMetrics {
        &self.source
    }
}

impl Metrics {
    pub fn from_dict(doc: &Document, font: &Dict) -> Self {
        let source = ReaderMetrics::from_dict(doc, font);
        let encoding = source.composite.then(|| font.get(b"Encoding").map(|v| doc.resolve(v))).flatten();
        let write = match encoding.as_deref() {
            Some(Object::Stream(stream)) => classify(doc, font, &source, stream).unwrap_or_else(Write::Refused),
            _ => Write::Reader,
        };
        Self { source, write }
    }

    /// Why the embedded CMap does not allow writing at all.
    pub fn refusal(&self) -> Option<&'static str> {
        match self.write {
            Write::Refused(reason) => Some(reason),
            _ => None,
        }
    }

    pub fn encode(&self, text: &str) -> Option<Vec<u8>> {
        let proof = match &self.write {
            Write::Reader => return self.source.encode(text),
            Write::Verified(proof) => proof,
            Write::Refused(_) => return None,
        };
        let face = FontRef::new(&proof.program).ok()?;
        let loca = face.loca(None).ok()?;
        let glyf = face.glyf().ok()?;
        let charmap = face.charmap();
        let mut out = Vec::new();
        for ch in text.chars() {
            let wide = self.source.encode(ch.encode_utf8(&mut [0; 4]))?;
            let code = number(&wide);
            let bytes = if proof.map.mixed() { proof.map.literal(code)? } else { wide };
            let cid = proof.map.cid(bytes.len(), code)?;
            let gid = match &proof.gids {
                Some(map) => {
                    let i = usize::try_from(cid).ok()?.checked_mul(2)?;
                    u16::from_be_bytes(map.get(i..i.checked_add(2)?)?.try_into().ok()?)
                }
                None => u16::try_from(cid).ok()?,
            };
            let glyph = GlyphId::new(u32::from(gid));
            if gid == 0 || charmap.map(ch) != Some(glyph) || (ch != ' ' && loca.get_glyf(glyph, &glyf).ok()?.is_none()) {
                return None;
            }
            out.extend(bytes);
        }
        Some(out)
    }
}

/// The codes of a vertical font: Identity-V, or an embedded two-byte CMap the pinned reader splits and measures
/// as written.
pub(crate) struct VerticalCodes {
    pub metrics: ReaderMetrics,
    map: Option<Cmap>,
}

impl VerticalCodes {
    pub fn cid(&self, code: u32) -> Option<u32> {
        self.map.as_ref().map_or(Some(code), |map| map.cid(2, code))
    }
}

pub(crate) fn vertical_codes(doc: &Document, font: &Dict) -> Result<VerticalCodes, &'static str> {
    let metrics = ReaderMetrics::from_dict(doc, font);
    let map = match font.get(b"Encoding").map(|v| doc.resolve(v)).as_deref() {
        Some(Object::Name(n)) if n == b"Identity-V" => None,
        Some(Object::Name(_)) => return Err("source_cmap_predefined"),
        Some(Object::Stream(stream)) => {
            let mut map = Cmap { downward: true, ..Default::default() };
            map.read(doc, stream, &mut Vec::new(), 0)?;
            if map.inherits {
                return Err(USECMAP);
            }
            if map.spaces.is_empty() || map.spaces.iter().any(|(lo, _)| lo.len() != 2) {
                return Err(MIXED);
            }
            if !map.reader_agrees(doc, font, &metrics) {
                return Err(AMBIGUOUS);
            }
            Some(map)
        }
        _ => return Err(AMBIGUOUS),
    };
    Ok(VerticalCodes { metrics, map })
}

fn number(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |n, b| (n << 8) | u32::from(*b))
}

impl Cmap {
    fn mixed(&self) -> bool {
        self.spaces.windows(2).any(|w| w[0].0.len() != w[1].0.len())
    }

    fn identity(&self) -> bool {
        self.ranges.iter().all(|r| r.1 == r.3)
    }

    fn cid(&self, len: usize, code: u32) -> Option<u32> {
        // Overrides come after the base they override.
        let r = self.ranges.iter().rev().find(|r| r.0 == len && (r.1..=r.2).contains(&code))?;
        r.3.checked_add(code - r.1)
    }

    /// The bytes of `code` as its own codespace writes it.
    fn literal(&self, code: u32) -> Option<Vec<u8>> {
        let all = code.to_be_bytes();
        self.spaces.iter().find_map(|(lo, hi)| {
            let (skip, tail) = all.split_at(4usize.checked_sub(lo.len())?);
            (skip.iter().all(|b| *b == 0) && tail.iter().zip(lo.iter().zip(hi)).all(|(v, (l, h))| l <= v && v <= h))
                .then(|| tail.to_vec())
        })
    }

    fn space(&mut self, lo: &[u8], hi: &[u8]) -> Option<()> {
        if lo.is_empty() || lo.len() > 4 || lo.len() != hi.len() || lo.iter().zip(hi).any(|(l, h)| l > h) || self.spaces.len() >= 256 {
            return None;
        }
        // Spaces of different widths must be told apart by their first byte.
        if self.spaces.iter().any(|(l, h)| l.len() != lo.len() && l[0] <= hi[0] && lo[0] <= h[0]) {
            return None;
        }
        self.spaces.push((lo.to_vec(), hi.to_vec()));
        Some(())
    }

    fn identity_h(&mut self) -> Result<(), &'static str> {
        self.inherits = true;
        self.ranges.push((2, 0, 0xFFFF, 0));
        self.space(&[0, 0], &[0xFF, 0xFF]).ok_or(AMBIGUOUS)
    }

    /// Append an embedded CMap after whatever it builds on. `chain` holds the references already entered.
    fn read(&mut self, doc: &Document, stream: &Stream, chain: &mut Vec<ObjRef>, depth: usize) -> Result<(), &'static str> {
        if stream.dict.int(b"WMode") == Some(1) && !self.downward {
            return Err(VERTICAL);
        }
        let data = stream.decoded_within(1 << 20).map_err(|_| AMBIGUOUS)?;
        let parsed = pdfcraft_content::parse(&data);
        if parsed.skipped != 0 {
            return Err(AMBIGUOUS);
        }
        let mut used = parsed.ops.iter().filter(|op| op.op == b"usecmap");
        let named = match (used.next(), used.next()) {
            (None, _) => None,
            (Some(op), None) => match op.operands.last() {
                Some(Object::Name(name)) => Some(name.as_slice()),
                _ => return Err(USECMAP),
            },
            _ => return Err(USECMAP),
        };
        if let Some(base) = stream.dict.get(b"UseCMap") {
            self.inherits = true;
            if let Object::Ref(r) = base {
                if chain.contains(r) {
                    return Err(USECMAP);
                }
                chain.push(*r);
            }
            match &*doc.resolve(base) {
                Object::Stream(base) if depth < MAX_DEPTH => {
                    if named.is_some_and(|n| base.dict.name(b"CMapName").is_some_and(|b| b != n)) {
                        return Err(USECMAP);
                    }
                    self.read(doc, base, chain, depth + 1)?;
                }
                Object::Name(n) if n == b"Identity-H" && named.is_none_or(|u| u == b"Identity-H") => self.identity_h()?,
                Object::Name(n) if n == b"Identity-V" => return Err(VERTICAL),
                _ => return Err(USECMAP),
            }
        } else {
            match named {
                None => (),
                Some(b"Identity-H") => self.identity_h()?,
                Some(b"Identity-V") => return Err(VERTICAL),
                Some(_) => return Err(USECMAP),
            }
        }
        for op in &parsed.ops {
            let stride = match op.op.as_slice() {
                b"endcodespacerange" | b"endcidchar" => 2,
                b"endcidrange" => 3,
                b"def" if matches!(op.operands.as_slice(), [.., Object::Name(k), Object::Int(1)] if k == b"WMode" && !self.downward) => {
                    return Err(VERTICAL);
                }
                _ => continue,
            };
            if op.operands.len() % stride != 0 {
                return Err(AMBIGUOUS);
            }
            for args in op.operands.chunks_exact(stride) {
                let hex = |o: &Object| match o {
                    Object::String(s) if s.hex && (1..=4).contains(&s.bytes.len()) => Ok(s.bytes.clone()),
                    _ => Err(AMBIGUOUS),
                };
                let lo = hex(&args[0])?;
                if op.op == b"endcodespacerange" {
                    self.space(&lo, &hex(&args[1])?).ok_or(AMBIGUOUS)?;
                    continue;
                }
                let (hi, cid) = match args {
                    [_, Object::Int(cid)] => (lo.clone(), *cid),
                    [_, hi, Object::Int(cid)] => (hex(hi)?, *cid),
                    _ => return Err(AMBIGUOUS),
                };
                let cid = u32::try_from(cid).map_err(|_| AMBIGUOUS)?;
                if hi.len() != lo.len() || number(&hi) < number(&lo) || self.ranges.len() >= MAX_RANGES {
                    return Err(AMBIGUOUS);
                }
                self.ranges.push((lo.len(), number(&lo), number(&hi), cid));
            }
        }
        Ok(())
    }

    /// Whether the pinned reader, which ignores /UseCMap, still splits and measures every mapped code
    /// as the whole chain does; layout relies on its view.
    // shortcut: so a base whose own mappings change widths or code lengths is refused, as is a chain
    // mapping over 65536 codes; teach the reader /UseCMap when such a document is reported.
    fn reader_agrees(&self, doc: &Document, font: &Dict, source: &ReaderMetrics) -> bool {
        let total: u64 = self.ranges.iter().map(|r| u64::from(r.2 - r.1) + 1).sum();
        if total > 1 << 16 {
            return false;
        }
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02X}")).collect::<String>();
        let mut text = format!("{} begincodespacerange\n", self.spaces.len());
        for (lo, hi) in &self.spaces {
            text += &format!("<{}> <{}>\n", hex(lo), hex(hi));
        }
        text += &format!("endcodespacerange\n{} begincidrange\n", self.ranges.len());
        // The reader takes the first match.
        for &(len, lo, hi, cid) in self.ranges.iter().rev() {
            let skip = 4 - len;
            text += &format!("<{}> <{}> {cid}\n", hex(&lo.to_be_bytes()[skip..]), hex(&hi.to_be_bytes()[skip..]));
        }
        text += "endcidrange\n";
        let mut flat = font.clone();
        flat.set(b"Encoding".to_vec(), Object::Stream(Stream::from_raw(Dict::new(), text.into_bytes())));
        let flat = ReaderMetrics::from_dict(doc, &flat);
        self.ranges.iter().all(|&(len, lo, hi, _)| {
            (lo..=hi).all(|code| {
                let bytes = &code.to_be_bytes()[4 - len..];
                source.codes(bytes) == [(code, len)] && flat.codes(bytes) == [(code, len)] && source.width(code) == flat.width(code)
            })
        })
    }
}

fn classify(doc: &Document, font: &Dict, source: &ReaderMetrics, stream: &Stream) -> Result<Write, &'static str> {
    let mut map = Cmap::default();
    map.read(doc, stream, &mut Vec::new(), 0)?;
    if map.inherits && !map.reader_agrees(doc, font, source) {
        return Err(USECMAP);
    }
    let mixed = map.mixed();
    // Codes that are their CIDs are trusted through /ToUnicode, as under Identity-H.
    if !mixed && map.identity() {
        return Ok(Write::Reader);
    }
    let reason = if mixed { MIXED } else if map.inherits { USECMAP } else { AMBIGUOUS };
    // A two-byte code below 256 could not be told from a one-byte one in the reader's numbers.
    if mixed && map.spaces.iter().any(|(lo, _)| lo.len() > 2 || (lo.len() == 2 && lo[0] == 0)) {
        return Err(reason);
    }
    let found = embedded(doc, font);
    // CID subsets often carry no Unicode cmap, and CFF ones none at all: codes of one width that the reader follows
    // are then trusted through /ToUnicode, as under Identity-H.
    let checkable = found.as_ref().is_some_and(|(_, p)| FontRef::new(p).is_ok_and(|f| f.charmap().has_map() && !f.charmap().is_symbol()));
    if !mixed && !map.inherits && !checkable {
        return Ok(Write::Reader);
    }
    let (gids, program) = found.ok_or(reason)?;
    Ok(Write::Verified(Box::new(Proof { map, gids, program })))
}

/// The `/CIDToGIDMap` stream and TrueType program of the one CIDFontType2 descendant.
fn embedded(doc: &Document, font: &Dict) -> Option<(Option<Vec<u8>>, Vec<u8>)> {
    let descendants = doc.resolve(font.get(b"DescendantFonts")?);
    let [desc] = descendants.as_array()?.as_slice() else {
        return None;
    };
    let desc = doc.dict(desc)?;
    if desc.name(b"Subtype") != Some(b"CIDFontType2") {
        return None;
    }
    let gids = match desc.get(b"CIDToGIDMap").map(|v| doc.resolve(v)).as_deref() {
        None => None,
        Some(Object::Name(n)) if n == b"Identity" => None,
        Some(Object::Stream(s)) => Some(s.decoded_within(131072).ok()?),
        _ => return None,
    };
    let descriptor = doc.dict(desc.get(b"FontDescriptor")?)?;
    let Object::Stream(program) = &*doc.resolve(descriptor.get(b"FontFile2")?) else {
        return None;
    };
    let program = program.decoded_within(16 << 20).ok()?;
    FontRef::new(&program).ok()?;
    Some((gids, program))
}

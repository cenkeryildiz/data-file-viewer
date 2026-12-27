//! Bounded, read-only source-font resources. SFNT bytes are returned unchanged;
//! Name-keyed CFF programs are wrapped without changing their source CFF table.
//! Type 1 outlines are converted through the pinned parser; CID-only CFF and
//! web-font containers still require proven adapters.
#[path = "font_conversion/mod.rs"]
mod font_conversion;
use dfv_pdf_protocol::errors::{
    ErrorBody, INVALID_ARGUMENT, NOT_FOUND, REFUSED, RESOURCE_LIMIT, UNAVAILABLE,
};
use dfv_pdf_protocol::{BinaryResult, ExecutionControl};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use skrifa::raw::TableProvider;
use std::collections::HashSet;
use std::sync::Arc;

pub const MAX_FONT_BYTES: usize = 16 << 20;
const MAX_GRAPH_HOPS: usize = 32;
const MAX_FILTERS: usize = 8;

fn invalid() -> ErrorBody {
    ErrorBody::new(
        UNAVAILABLE,
        "The embedded font or its object graph is malformed.",
    )
    .reason("invalid_font")
}
fn missing() -> ErrorBody {
    ErrorBody::new(NOT_FOUND, "The font has no embedded program.").reason("font_program_missing")
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "The embedded font exceeds the native resource budget.",
    )
    .reason("font_limit")
}
fn unsupported() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "This font requires an unavailable conversion or container decoder.",
    )
    .reason("unsupported_font_format")
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

struct Graph<'a> {
    document: &'a Document,
    remaining: usize,
    control: Option<&'a ExecutionControl>,
}
impl Graph<'_> {
    fn resolve(&mut self, object: &Object) -> Result<Arc<Object>, ErrorBody> {
        let mut object = Arc::new(object.clone());
        let mut seen = HashSet::new();
        loop {
            checkpoint(self.control)?;
            let Object::Ref(reference) = object.as_ref() else {
                return Ok(object);
            };
            if self.remaining == 0 || !seen.insert(reference.num) {
                return Err(invalid());
            }
            self.remaining -= 1;
            object = self
                .document
                .try_get(reference.num)
                .map_err(|_| invalid())?;
        }
    }
    fn dictionary(&mut self, object: &Object) -> Result<Dict, ErrorBody> {
        match self.resolve(object)?.as_ref() {
            Object::Dict(dict) => Ok(dict.clone()),
            _ => Err(invalid()),
        }
    }
}

fn decode(graph: &mut Graph<'_>, stream: &Stream) -> Result<Vec<u8>, ErrorBody> {
    if stream.raw.len() > MAX_FONT_BYTES {
        return Err(limit());
    }
    // COS's strict whole-chain decoder uses its generic 1 GiB limit. Normalize
    // these dictionary values, then call the same pinned decoder with our cap.
    let mut stream = stream.clone();
    for key in [b"Filter".as_slice(), b"DecodeParms".as_slice()] {
        if let Some(value) = stream.dict.get(key).cloned() {
            let resolved = graph.resolve(&value)?;
            let normalized = if let Object::Array(items) = resolved.as_ref() {
                if items.len() > MAX_FILTERS {
                    return Err(limit());
                }
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push((*graph.resolve(item)?).clone());
                }
                Object::Array(values)
            } else {
                (*resolved).clone()
            };
            stream.dict.set(key.to_vec(), normalized);
        }
    }
    let valid_filter = |value: &Object| matches!(value, Object::Name(_));
    match stream.dict.get(b"Filter") {
        None | Some(Object::Null) | Some(Object::Name(_)) => {}
        Some(Object::Array(values)) if values.iter().all(valid_filter) => {}
        _ => return Err(invalid()),
    }
    match stream.dict.get(b"DecodeParms") {
        None | Some(Object::Null) | Some(Object::Dict(_)) => {}
        Some(Object::Array(values))
            if values
                .iter()
                .all(|v| matches!(v, Object::Dict(_) | Object::Null)) => {}
        _ => return Err(invalid()),
    }
    checkpoint(graph.control)?;
    let bytes = pdfcraft_filters::decode(&stream.filters(), &stream.raw, MAX_FONT_BYTES).map_err(
        |error| match error {
            pdfcraft_filters::FilterError::LimitExceeded(_) => limit(),
            _ => invalid(),
        },
    )?;
    checkpoint(graph.control)?;
    if bytes.is_empty() {
        return Err(missing());
    }
    Ok(bytes)
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, ErrorBody> {
    let slice = bytes
        .get(offset..offset.checked_add(2).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}
fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, ErrorBody> {
    let slice = bytes
        .get(offset..offset.checked_add(4).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn sfnt_mime(bytes: &[u8]) -> Result<&'static str, ErrorBody> {
    let mime = match bytes.get(..4) {
        Some(b"\0\x01\0\0" | b"true") => "font/ttf",
        Some(b"OTTO") => "font/otf",
        Some(b"wOFF" | b"wOF2" | b"ttcf") => return Err(unsupported()),
        _ => return Err(unsupported()),
    };
    let tables = usize::from(u16_at(bytes, 4)?);
    if tables == 0 || tables > 256 {
        return Err(invalid());
    }
    let directory_end = 12 + tables * 16; // tables is bounded above.
    if bytes.len() < directory_end {
        return Err(invalid());
    }
    let mut tags = HashSet::new();
    for index in 0..tables {
        let entry = 12 + index * 16;
        let tag = bytes.get(entry..entry + 4).ok_or_else(invalid)?;
        if !tags.insert(tag) {
            return Err(invalid());
        }
        let offset = usize::try_from(u32_at(bytes, entry + 8)?).map_err(|_| invalid())?;
        let len = usize::try_from(u32_at(bytes, entry + 12)?).map_err(|_| invalid())?;
        if offset < directory_end
            || bytes
                .get(offset..offset.checked_add(len).ok_or_else(invalid)?)
                .is_none()
        {
            return Err(invalid());
        }
    }
    let font = skrifa::FontRef::new(bytes).map_err(|_| invalid())?;
    let head = font.head().map_err(|_| invalid())?;
    let maxp = font.maxp().map_err(|_| invalid())?;
    if !(16..=16_384).contains(&head.units_per_em())
        || maxp.num_glyphs() == 0
        || font.hhea().is_err()
        || font.hmtx().is_err()
        || font.cmap().is_err()
        || (font.glyf().is_err() && font.cff().is_err() && font.cff2().is_err())
    {
        return Err(invalid());
    }
    Ok(mime)
}

/// `xref` names a font dictionary, including Type0 parents or CID descendants.
/// Session/version ownership is checked by the caller before invoking this helper.
pub fn get_font(
    document: &Document,
    xref: u32,
    version: String,
    control: Option<&ExecutionControl>,
) -> Result<BinaryResult, ErrorBody> {
    checkpoint(control)?;
    if xref == 0 {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "A font xref must be positive.",
        ));
    }
    let object = document.try_get(xref).map_err(|_| invalid())?;
    if matches!(object.as_ref(), Object::Null) {
        return Err(
            ErrorBody::new(NOT_FOUND, "The font object does not exist.").reason("font_not_found")
        );
    }
    let mut graph = Graph {
        document,
        remaining: MAX_GRAPH_HOPS,
        control,
    };
    let mut font = graph.dictionary(&object)?;
    if font.name(b"Type") != Some(b"Font") {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "The xref does not name a font dictionary.",
        )
        .reason("not_a_font"));
    }
    let mut descendants = HashSet::new();
    for _ in 0..MAX_GRAPH_HOPS {
        if font.name(b"Subtype") != Some(b"Type0") {
            break;
        }
        let array = font.get(b"DescendantFonts").ok_or_else(invalid)?;
        let array = graph.resolve(array)?;
        let Object::Array(items) = array.as_ref() else {
            return Err(invalid());
        };
        if items.len() != 1 {
            return Err(invalid());
        }
        let child = items.first().ok_or_else(invalid)?;
        if let Object::Ref(reference) = child
            && !descendants.insert(reference.num)
        {
            return Err(invalid());
        }
        font = graph.dictionary(child)?;
    }
    if font.name(b"Subtype") == Some(b"Type0") {
        return Err(invalid());
    }
    let Some(descriptor) = font.get(b"FontDescriptor") else {
        return if font.name(b"Subtype") == Some(b"Type3") {
            Err(unsupported())
        } else {
            Err(missing())
        };
    };
    let descriptor = graph.dictionary(descriptor)?;
    let program = descriptor
        .get(b"FontFile2")
        .or_else(|| descriptor.get(b"FontFile3"))
        .or_else(|| descriptor.get(b"FontFile"));
    let Some(program) = program else {
        return if descriptor.get(b"FontFile").is_some() {
            Err(unsupported())
        } else {
            Err(missing())
        };
    };
    let program = graph.resolve(program)?;
    let Object::Stream(stream) = program.as_ref() else {
        return Err(invalid());
    };
    let mut bytes = decode(&mut graph, stream)?;
    if descriptor.get(b"FontFile2").is_none()
        && descriptor.get(b"FontFile3").is_none()
        && descriptor.get(b"FontFile").is_some()
    {
        bytes = font_conversion::convert_type1(&bytes, control)?;
    } else if bytes.first() == Some(&1) {
        bytes = font_conversion::wrap_cff(&bytes, control)?;
    }
    let mime = sfnt_mime(&bytes)?.to_owned();
    checkpoint(control)?;
    Ok(BinaryResult {
        data: bytes,
        mime,
        version: Some(version),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::ObjRef;

    fn font(document: &mut Document, subtype: &str) -> ObjRef {
        let mut dictionary = Dict::new();
        dictionary.set(b"Type".to_vec(), Object::name("Font"));
        dictionary.set(b"Subtype".to_vec(), Object::name(subtype));
        document.add(Object::Dict(dictionary))
    }
    fn program(document: &mut Document, bytes: Vec<u8>) -> ObjRef {
        let stream = document.add(Object::Stream(Stream::from_raw(Dict::new(), bytes)));
        let mut descriptor = Dict::new();
        descriptor.set(b"FontFile2".to_vec(), Object::Ref(stream));
        let descriptor = document.add(Object::Dict(descriptor));
        let reference = font(document, "TrueType");
        let mut dictionary = document.get(reference).as_dict().unwrap().clone();
        dictionary.set(b"FontDescriptor".to_vec(), Object::Ref(descriptor));
        document.set(reference, Object::Dict(dictionary));
        reference
    }
    #[test]
    fn preserves_program_bytes_for_simple_and_type0_fonts() {
        // Reuse the dependency's already attributed OFL Inter asset; no font
        // fixture is copied, added, modified or obtained from system fonts.
        let bytes = pdfcraft_fonts::INTER_REGULAR;
        let mut document = Document::new_empty();
        let descendant = program(&mut document, bytes.to_vec());
        let simple = get_font(&document, descendant.num, "test.version".into(), None).unwrap();
        assert_eq!(simple.data, bytes);
        assert_eq!(simple.mime, "font/ttf");
        assert_eq!(simple.version.as_deref(), Some("test.version"));
        let parent = font(&mut document, "Type0");
        let mut dictionary = document.get(parent).as_dict().unwrap().clone();
        dictionary.set(
            b"DescendantFonts".to_vec(),
            Object::Array(vec![Object::Ref(descendant)]),
        );
        document.set(parent, Object::Dict(dictionary));
        assert_eq!(
            get_font(&document, parent.num, "parent.version".into(), None)
                .unwrap()
                .data,
            bytes
        );
    }
    #[test]
    fn refuses_missing_nonfont_and_unembedded() {
        let mut document = Document::new_empty();
        assert_eq!(
            get_font(&document, 0, "v".into(), None).unwrap_err().code,
            INVALID_ARGUMENT
        );
        let nonfont = document.add(Object::Dict(Dict::new()));
        assert_eq!(
            get_font(&document, nonfont.num, "v".into(), None)
                .unwrap_err()
                .reason,
            "not_a_font"
        );
        let builtin = font(&mut document, "Type1");
        assert_eq!(
            get_font(&document, builtin.num, "v".into(), None)
                .unwrap_err()
                .reason,
            "font_program_missing"
        );
    }
    #[test]
    fn bounds_cycles_and_decoding() {
        let mut document = Document::new_empty();
        let parent = font(&mut document, "Type0");
        let mut dictionary = document.get(parent).as_dict().unwrap().clone();
        dictionary.set(
            b"DescendantFonts".to_vec(),
            Object::Array(vec![Object::Ref(parent)]),
        );
        document.set(parent, Object::Dict(dictionary));
        assert_eq!(
            get_font(&document, parent.num, "v".into(), None)
                .unwrap_err()
                .reason,
            "invalid_font"
        );
        let large = program(&mut document, vec![0; MAX_FONT_BYTES + 1]);
        assert_eq!(
            get_font(&document, large.num, "v".into(), None)
                .unwrap_err()
                .reason,
            "font_limit"
        );
        let mut graph = Graph {
            document: &document,
            remaining: MAX_GRAPH_HOPS,
            control: None,
        };
        let compressed = Stream::flate(Dict::new(), &vec![0; MAX_FONT_BYTES + 1]);
        assert_eq!(
            decode(&mut graph, &compressed).unwrap_err().reason,
            "font_limit"
        );
        let mut dict = Dict::new();
        dict.set(b"Filter".to_vec(), Object::name("FlateDecode"));
        assert_eq!(
            decode(&mut graph, &Stream::from_raw(dict, vec![1, 2, 3]))
                .unwrap_err()
                .reason,
            "invalid_font"
        );
    }
    #[test]
    fn refuses_containers_and_malformed_sfnt() {
        assert_eq!(
            sfnt_mime(b"wOFF").unwrap_err().reason,
            "unsupported_font_format"
        );
        assert_eq!(
            sfnt_mime(b"%!PS-AdobeFont").unwrap_err().reason,
            "unsupported_font_format"
        );
        assert_eq!(sfnt_mime(b"\0\x01\0\0").unwrap_err().reason, "invalid_font");
        let mut document = Document::new_empty();
        let reference = program(&mut document, b"OTTO".to_vec());
        assert_eq!(
            get_font(&document, reference.num, "v".into(), None)
                .unwrap_err()
                .reason,
            "invalid_font"
        );
    }
}

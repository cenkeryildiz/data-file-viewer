//! Lossless reachable-object rewrite; the live verified state is never replaced.
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, REFUSED},
};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, SaveOptions, write_full};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

fn refused(message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason("compact_fidelity")
}
fn check(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

pub fn smaller(
    document: &Document,
    control: Option<&ExecutionControl>,
) -> Result<Vec<u8>, ErrorBody> {
    check(control)?;
    // Reject signatures before rewriting bytes covered by their ByteRange.
    equivalent(document, document, control)?;
    let bytes = write_full(document, &SaveOptions::default())
        .map_err(|_| refused("The smaller copy could not be serialized; no export was written."))?;
    check(control)?;
    if bytes.len() >= document.bytes().len() {
        return Err(ErrorBody::new(
            REFUSED,
            "This lossless rewrite would not make a smaller copy; no export was written.",
        )
        .reason("compact_not_smaller"));
    }
    let allowed = crate::verify::AllowedChanges {
        objects: document.object_numbers().into_iter().collect(),
        new_objects: true,
        free_objects: true,
        full_rewrite: true,
        trailer_keys: document.trailer().iter().map(|(k, _)| k.clone()).collect(),
        ..Default::default()
    };
    let semantic = |a: &Document, b: &Document| equivalent(a, b, control);
    let verified = crate::verify::verify(
        document,
        Arc::new(bytes),
        &allowed,
        Some(&semantic),
        control,
    )?;
    Ok(Arc::unwrap_or_clone(verified.bytes))
}

// Compare all reachable document data, preserving reference sharing and exact
// encoded stream bytes; only object numbers and writer infrastructure may differ.
pub(super) fn equivalent(
    before: &Document,
    after: &Document,
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    let mut graph = Graph {
        before,
        forward: HashMap::new(),
        reverse: HashMap::new(),
        pending: VecDeque::new(),
        count: 0,
        control,
    };
    let metadata = |d: &Dict| {
        let mut result = d.clone();
        for key in [
            b"Size".as_slice(),
            b"Prev",
            b"XRefStm",
            b"Type",
            b"W",
            b"Index",
            b"Length",
            b"Filter",
            b"DecodeParms",
        ] {
            result.remove(key);
        }
        result
    };
    let mut new = metadata(after.trailer());
    if before.trailer().get(b"ID").is_none() {
        new.remove(b"ID");
    }
    graph.dict(&metadata(before.trailer()), &new, 0)?;
    while let Some((a, b)) = graph.pending.pop_front() {
        check(control)?;
        let old = before
            .try_get(a.num)
            .map_err(|_| refused("A source object could not be read safely."))?;
        let new = after
            .try_get(b.num)
            .map_err(|_| refused("A smaller-copy object could not be read safely."))?;
        // A reference to an object that does not exist is null.
        if matches!((old.as_ref(), new.as_ref()), (Object::Null, Object::Null)) {
            continue;
        }
        if before.generation(a.num) != a.generation || after.generation(b.num) != b.generation {
            return Err(refused(
                "The document contains an unresolved object generation.",
            ));
        }
        graph.object(&old, &new, 0)?;
    }
    Ok(())
}
struct Graph<'a> {
    before: &'a Document,
    forward: HashMap<ObjRef, ObjRef>,
    reverse: HashMap<ObjRef, ObjRef>,
    pending: VecDeque<(ObjRef, ObjRef)>,
    count: usize,
    control: Option<&'a ExecutionControl>,
}
impl Graph<'_> {
    fn dict(&mut self, a: &Dict, b: &Dict, depth: usize) -> Result<(), ErrorBody> {
        if a.get(b"ByteRange").is_some()
            || a.get(b"Type")
                .and_then(Object::as_name)
                .is_some_and(|n| n == b"Sig" || n == b"DocTimeStamp")
        {
            return Err(refused(
                "Smaller-copy export refuses signed documents because a full rewrite would invalidate their signatures.",
            ));
        }
        if a.iter().count() != b.iter().count() {
            return Err(refused("The smaller copy changed a document dictionary."));
        }
        for (key, value) in a.iter() {
            let other = b
                .get(key)
                .ok_or_else(|| refused("The smaller copy lost document metadata."))?;
            self.object(value, other, depth + 1).map_err(|mut error| {
                error
                    .details
                    .entry("key")
                    .or_insert_with(|| serde_json::json!(String::from_utf8_lossy(key)));
                error
            })?;
        }
        Ok(())
    }
    fn object(&mut self, a: &Object, b: &Object, depth: usize) -> Result<(), ErrorBody> {
        self.count += 1;
        if depth > 128 || self.count > 1_000_000 {
            return Err(refused(
                "The document exceeds the bounded smaller-copy verification limit.",
            ));
        }
        check(self.control)?;
        match (a, b) {
            (Object::Ref(a), Object::Ref(b)) => {
                if let Some(mapped) = self.forward.get(a) {
                    if mapped != b {
                        return Err(refused(
                            "The smaller copy changed shared document references.",
                        ));
                    }
                } else {
                    if self.reverse.contains_key(b) {
                        return Err(refused(
                            "The smaller copy merged distinct document references.",
                        ));
                    }
                    self.forward.insert(*a, *b);
                    self.reverse.insert(*b, *a);
                    self.pending.push_back((*a, *b));
                }
                Ok(())
            }
            // The full writer spells a reference to nothing as null.
            (Object::Ref(a), Object::Null)
                if matches!(self.before.get(*a).as_ref(), Object::Null) =>
            {
                Ok(())
            }
            (Object::Dict(a), Object::Dict(b)) => self.dict(a, b, depth),
            (Object::Stream(a), Object::Stream(b)) if a.raw == b.raw => {
                let mut ad = a.dict.clone();
                let mut bd = b.dict.clone();
                ad.remove(b"Length");
                bd.remove(b"Length");
                self.dict(&ad, &bd, depth)
            }
            (Object::Array(a), Object::Array(b)) if a.len() == b.len() => {
                for (a, b) in a.iter().zip(b) {
                    self.object(a, b, depth + 1)?;
                }
                Ok(())
            }
            (Object::String(a), Object::String(b)) if a.bytes == b.bytes => Ok(()),
            (Object::Real(a), Object::Int(b)) | (Object::Int(b), Object::Real(a))
                if a.is_finite()
                    && a.fract() == 0.0
                    && *a == *b as f64
                    && b.unsigned_abs() <= (1_u64 << 53) =>
            {
                Ok(())
            }
            _ if a == b => Ok(()),
            _ => Err(
                refused("The smaller copy changed document data or encoded stream bytes.")
                    .detail("before", serde_json::json!(kind(a)))
                    .detail("after", serde_json::json!(kind(b))),
            ),
        }
    }
}

fn kind(value: &Object) -> &'static str {
    match value {
        Object::Null => "null",
        Object::Bool(_) => "bool",
        Object::Int(_) => "int",
        Object::Real(_) => "real",
        Object::String(_) => "string",
        Object::Name(_) => "name",
        Object::Array(_) => "array",
        Object::Dict(_) => "dict",
        Object::Stream(_) => "stream",
        Object::Ref(_) => "ref",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Document {
        Document::open(Arc::new(
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../dfv-pdf/tests/fixtures/three_pages.pdf"
            ))
            .to_vec(),
        ))
        .unwrap()
    }
    #[test]
    fn fidelity_guard_rejects_changed_metadata_and_signed_documents() {
        let source = fixture();
        let mut changed = source.clone();
        let root = changed.trailer().reference(b"Root").unwrap();
        changed
            .update_dict(root, |d| d.set(b"Unexpected".to_vec(), Object::Bool(true)))
            .unwrap();
        assert!(equivalent(&source, &changed, None).is_err());
        changed
            .update_dict(root, |d| {
                d.set(b"ByteRange".to_vec(), Object::Array(vec![]))
            })
            .unwrap();
        assert!(
            equivalent(&changed, &changed, None)
                .unwrap_err()
                .message
                .contains("signed")
        );
    }
    #[test]
    fn a_reference_to_a_freed_object_does_not_stop_the_smaller_copy() {
        let mut edited = fixture();
        let root = edited.trailer().reference(b"Root").unwrap();
        let stale = Object::String(pdfcraft_cos::PdfString::literal(b"Deleted page text ".repeat(512)));
        let gone = ObjRef::new(edited.object_numbers().into_iter().max().unwrap() + 1, 0);
        edited.set(gone, stale);
        edited.update_dict(root, |d| d.set(b"DfvGone".to_vec(), Object::Ref(gone))).unwrap();
        let options = SaveOptions::default();
        let mut edited = Document::open(Arc::new(pdfcraft_cos::write_incremental(&edited, &options).unwrap())).unwrap();
        edited.free(gone);
        let edited = Document::open(Arc::new(pdfcraft_cos::write_incremental(&edited, &options).unwrap())).unwrap();
        let bytes = smaller(&edited, None).unwrap();
        assert!(!bytes.windows(18).any(|w| w == b"Deleted page text "));
    }
    #[test]
    fn compact_removes_superseded_incremental_data_and_preserves_current_state() {
        let original = fixture();
        let original_bytes = original.bytes().to_vec();
        let mut edited = original.clone();
        let options = SaveOptions::default();
        let stale = "Superseded edit data ".repeat(512);
        for text in [stale.as_bytes(), b"Current edit data"] {
            let root = edited.trailer().reference(b"Root").unwrap();
            edited
                .update_dict(root, |d| {
                    d.set(
                        b"DfvEditHistoryTest".to_vec(),
                        Object::String(pdfcraft_cos::PdfString::literal(text.to_vec())),
                    )
                })
                .unwrap();
            edited = Document::open(Arc::new(
                pdfcraft_cos::write_incremental(&edited, &options).unwrap(),
            ))
            .unwrap();
        }
        assert!(
            edited
                .bytes()
                .windows(stale.len())
                .any(|w| w == stale.as_bytes())
        );
        let compacted = smaller(&edited, None).unwrap();
        assert!(compacted.len() < edited.bytes().len());
        assert!(
            !compacted
                .windows(stale.len())
                .any(|w| w == stale.as_bytes())
        );
        let reopened = Document::open(Arc::new(compacted)).unwrap();
        equivalent(&edited, &reopened, None).unwrap();
        assert_eq!(original.bytes().as_slice(), original_bytes);
    }
    #[test]
    fn compact_cancellation_preserves_source_and_stops_before_rewrite() {
        let source = fixture();
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            smaller(&source, Some(&control)).unwrap_err().code,
            dfv_pdf_protocol::errors::CANCELLED
        );
    }
}

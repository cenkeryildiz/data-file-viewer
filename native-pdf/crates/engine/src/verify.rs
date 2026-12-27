//! Independent verification of a staged revision before it may become the session's
//! verified state (reference: `pdf_io.EditSession._verify` and `commit`).
//!
//! The in-memory staged document is never evidence. The candidate bytes are reopened by a
//! fresh pinned `pdfcraft_cos::Document`, then compared with the last verified state:
//! the previous bytes must remain an exact prefix (incremental append), the file must open
//! without repair or encryption, the page count must be the declared one, and every object
//! whose stored definition differs must be in the edit's declared allowed-change set. Any
//! trailer change other than writer-managed cross-reference keys is refused. A kind-specific
//! semantic check (the reference's `verify_saved`) runs last, on the reopened document.
//!
//! Not ported here: the reference's pixel-region appearance check and `qpdf --check`. Edit
//! kinds that need an appearance bound supply it through their semantic check (D4.7/D4.10);
//! no qpdf-equivalent structural checker exists in the pinned graph.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INTEGRITY_FAILED};
use pdfcraft_cos::{Dict, Document, Object, XrefEntry};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;

/// Trailer keys the writer itself maintains for a new cross-reference section.
const WRITER_TRAILER_KEYS: [&[u8]; 10] = [
    b"Size",
    b"Prev",
    b"ID",
    b"XRefStm",
    b"Type",
    b"W",
    b"Index",
    b"Length",
    b"Filter",
    b"DecodeParms",
];
/// At most this many object numbers are named in a refusal's details.
const DETAIL_OBJECTS: usize = 16;

/// What one edit declares it may change. Everything else must read back unchanged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AllowedChanges {
    /// Existing object numbers whose definition may change.
    pub objects: BTreeSet<u32>,
    /// Whether previously unused object numbers may be defined.
    pub new_objects: bool,
    /// Whether objects listed in `objects` may be freed.
    pub free_objects: bool,
    /// Page count after the edit; `None` means unchanged.
    pub page_count: Option<usize>,
    /// Pages whose appearance the edit reaches (their `look` tokens move).
    pub pages: BTreeSet<usize>,
    /// The edit may move characters on `pages` (their `geo` tokens move too).
    pub moves_text: bool,
    /// Page order/count/rotation changed: every page-dependent token is replaced.
    pub layout: bool,
    /// Additional trailer keys the edit may change (for example `Root` for a rebuild).
    pub trailer_keys: BTreeSet<Vec<u8>>,
    /// Permit a full rewrite instead of an append-only incremental update.
    pub full_rewrite: bool,
}

/// A semantic check over (last verified, reopened candidate) documents.
pub type SemanticCheck<'a> = &'a dyn Fn(&Document, &Document) -> Result<(), ErrorBody>;

/// A candidate that passed every check, reopened from its own bytes.
pub struct VerifiedCandidate {
    pub document: Document,
    pub bytes: Arc<Vec<u8>>,
    pub digest: String,
    pub changed: Vec<u32>,
    pub added: Vec<u32>,
    pub freed: Vec<u32>,
}

impl std::fmt::Debug for VerifiedCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedCandidate")
            .field("digest", &self.digest)
            .field("changed", &self.changed)
            .field("added", &self.added)
            .field("freed", &self.freed)
            .finish_non_exhaustive()
    }
}

pub fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Dictionaries equal as written: the writer stores an integral real (`200.0`) as the integer `200`, so a rewritten
/// page or annotation must compare by its serialized form, not by object type.
pub(super) fn same_dict_as_written(a: &Dict, b: &Dict) -> bool {
    let bytes = |d: &Dict| { let mut out = Vec::new(); pdfcraft_cos::serialize(&Object::Dict(d.clone()), &mut out); out };
    bytes(a) == bytes(b)
}

/// INTEGRITY_FAILED: verification rejected the result; the last verified state is retained.
pub fn failure(check: &'static str, message: &str) -> ErrorBody {
    ErrorBody::new(
        INTEGRITY_FAILED,
        format!("{message} The edit was not applied; the document is as it was."),
    )
    // The reason names the check, so a refusal says which guard stopped it, not just "edit_refused".
    .reason(check)
    .detail("check", json!(check))
}

fn listed(numbers: &[u32]) -> Value {
    json!(numbers.iter().take(DETAIL_OBJECTS).collect::<Vec<_>>())
}

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

/// Verify `candidate` against the last verified `before` document and its bytes.
pub fn verify(
    before: &Document,
    candidate: Arc<Vec<u8>>,
    allowed: &AllowedChanges,
    semantic: Option<SemanticCheck<'_>>,
    control: Option<&ExecutionControl>,
) -> Result<VerifiedCandidate, ErrorBody> {
    let prior = before.bytes();
    let incremental = candidate.len() > prior.len() && candidate.starts_with(prior);
    if !incremental && !allowed.full_rewrite {
        return Err(failure(
            "prefix",
            "The saved revision did not preserve the previous verified bytes.",
        ));
    }
    checkpoint(control)?;
    // A permissive reader can reopen the preceding revision when the appended
    // update was cut short. Require the writer's complete terminal section and
    // a cross-reference offset belonging to this update before reopening.
    let tail = &candidate[candidate.len().saturating_sub(128)..];
    let mut fields = tail
        .rsplit(|b| b.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    let eof = fields.next();
    let offset = fields
        .next()
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<usize>().ok());
    if eof != Some(b"%%EOF".as_slice())
        || fields.next() != Some(b"startxref".as_slice())
        || !offset.is_some_and(|n| n < candidate.len() && (!incremental || n >= prior.len()))
    {
        return Err(failure(
            "reopen",
            "The saved revision has no complete terminal cross-reference section.",
        ));
    }
    // Reopen independently from the candidate's own bytes; the staged object graph is not used.
    let reopened = Document::open(Arc::clone(&candidate))
        .map_err(|_| failure("reopen", "The saved revision could not be reopened."))?;
    if reopened.revisions().last().map(|r| r.xref_offset) != offset.map(|n| n as u64) {
        return Err(failure(
            "reopen",
            "The reader did not adopt the saved cross-reference section.",
        ));
    }
    if !reopened.repair_log().is_empty() {
        return Err(failure(
            "reopen",
            "The saved revision needed repair on reopen; it is damaged.",
        ));
    }
    if reopened.security().is_some() {
        return Err(failure(
            "reopen",
            "The saved revision is unexpectedly encrypted.",
        ));
    }
    let want_pages = allowed
        .page_count
        .unwrap_or_else(|| pdfcraft_model::pages(before).len());
    let got_pages = pdfcraft_model::pages(&reopened).len();
    if got_pages != want_pages {
        return Err(failure(
            "page_count",
            "The saved revision has an unexpected page count.",
        )
        .detail("expected", json!(want_pages))
        .detail("found", json!(got_pages)));
    }
    checkpoint(control)?;

    let old_numbers: BTreeSet<u32> = before.object_numbers().into_iter().collect();
    let new_numbers: BTreeSet<u32> = reopened.object_numbers().into_iter().collect();
    let added: Vec<u32> = new_numbers.difference(&old_numbers).copied().collect();
    let freed: Vec<u32> = old_numbers.difference(&new_numbers).copied().collect();
    let mut changed = Vec::new();
    for (index, &num) in old_numbers.intersection(&new_numbers).enumerate() {
        if index % 4096 == 0 {
            checkpoint(control)?;
        }
        // Over an identical prefix an unchanged cross-reference entry locates identical bytes.
        let same_entry = incremental
            && entry_unchanged(before.xref_entry(num), reopened.xref_entry(num))
            && before.generation(num) == reopened.generation(num);
        if same_entry {
            continue;
        }
        let old = before.try_get(num);
        let new = reopened.try_get(num);
        match (old, new) {
            (Ok(a), Ok(b)) if a == b && before.generation(num) == reopened.generation(num) => {}
            (_, Err(_)) => {
                return Err(
                    failure("parse", "An object in the saved revision does not parse.")
                        .detail("objects", listed(&[num])),
                );
            }
            _ => changed.push(num),
        }
    }
    for &num in &added {
        if reopened.try_get(num).is_err() {
            return Err(
                failure("parse", "An object in the saved revision does not parse.")
                    .detail("objects", listed(&[num])),
            );
        }
    }
    let outside: Vec<u32> = changed
        .iter()
        .chain(freed.iter())
        .copied()
        .filter(|n| !allowed.objects.contains(n))
        .collect();
    if !outside.is_empty() {
        return Err(failure(
            "outside_allowed",
            "The edit changed objects outside the area it declared.",
        )
        .detail("objects", listed(&outside)));
    }
    if !freed.is_empty() && !allowed.free_objects {
        return Err(failure(
            "freed_objects",
            "The edit removed objects it did not declare.",
        )
        .detail("objects", listed(&freed)));
    }
    let undeclared_added: Vec<u32> = added
        .iter()
        .copied()
        .filter(|num| !is_current_xref_stream(&reopened, *num))
        .collect();
    if !undeclared_added.is_empty() && !allowed.new_objects {
        return Err(
            failure("new_objects", "The edit added objects it did not declare.")
                .detail("objects", listed(&undeclared_added)),
        );
    }
    let trailer_changes = trailer_changes(before, &reopened, allowed);
    if !trailer_changes.is_empty() {
        return Err(failure(
            "trailer",
            "The edit changed the document trailer outside the area it declared.",
        )
        .detail("keys", json!(trailer_changes)));
    }
    checkpoint(control)?;
    if let Some(check) = semantic {
        check(before, &reopened)?;
    }
    // A full rewrite or a new page order renumbers what would be compared; those edits drop content by design.
    if !allowed.layout && !allowed.full_rewrite {
        crate::below::tagging::kept(before, &reopened, &allowed.pages)?;
    }
    Ok(VerifiedCandidate {
        document: reopened,
        digest: digest(&candidate),
        bytes: candidate,
        changed,
        added,
        freed,
    })
}

/// The writer adds one infrastructure object when retaining a stream-based xref
/// layout. Exempt only the stream at the freshly adopted startxref offset, never
/// arbitrary newly added objects bearing a /Type /XRef name.
fn is_current_xref_stream(document: &Document, num: u32) -> bool {
    let Some(section) = document.revisions().last() else {
        return false;
    };
    section.is_stream
        && matches!(document.xref_entry(num), Some(XrefEntry::InFile { offset, .. }) if offset == section.xref_offset)
        && document.try_get(num).is_ok_and(|object| matches!(object.as_ref(), pdfcraft_cos::Object::Stream(stream) if stream.dict.name(b"Type") == Some(b"XRef")))
}

fn entry_unchanged(a: Option<XrefEntry>, b: Option<XrefEntry>) -> bool {
    // An unchanged compressed-object entry may name an object stream that was
    // replaced by this update. Compare those decoded objects rather than assuming
    // that an unchanged stream number/index still denotes identical bytes.
    matches!(a, Some(XrefEntry::InFile { .. })) && a == b
}

fn trailer_changes(before: &Document, after: &Document, allowed: &AllowedChanges) -> Vec<String> {
    let ignored =
        |k: &[u8]| WRITER_TRAILER_KEYS.contains(&k) || allowed.trailer_keys.iter().any(|a| a == k);
    let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (key, value) in before.trailer().iter() {
        if !ignored(key) && after.trailer().get(key) != Some(value) {
            keys.insert(key.clone());
        }
    }
    for (key, _) in after.trailer().iter() {
        if !ignored(key) && before.trailer().get(key).is_none() {
            keys.insert(key.clone());
        }
    }
    keys.into_iter()
        .map(|k| String::from_utf8_lossy(&k).into_owned())
        .collect()
}

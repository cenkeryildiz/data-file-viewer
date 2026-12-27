//! Revisions and verified transactions (reference: `pdf_service._mutation`, `EditorContext`
//! versions/`absorb`/`require`, `pdf_io.EditSession.commit`, `pdf_blocks` preparations).
//!
//! An edit is a [`Mutation`]. It is applied to a staged clone of the last verified document,
//! serialized as an append-only incremental update by the pinned writer, and verified by
//! [`crate::verify`] from a fresh reopen of those bytes. Only a verified candidate is offered
//! for publication. Publication first replaces the session's private working copy atomically
//! (the caller's publisher), then swaps the in-memory verified state, advances the monotonic
//! revision, replaces the affected tokens, spends every held preparation and journals the
//! change. Every failure before that point leaves the last verified state, its bytes, tokens
//! and revision exactly as they were. Nothing here retries or replays a mutation.
//!
//! D4.7/D4.10 edit kinds plug in by implementing [`Mutation`]: `apply` edits the staged
//! document and declares an [`AllowedChanges`] set plus kind-specific response fields; `check`
//! adds the kind's semantic verification over the reopened candidate.
use crate::verify::{self, AllowedChanges, VerifiedCandidate};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{
    CANCELLED, ErrorBody, INTERNAL, REFUSED, STALE_GEOMETRY, STALE_REVISION,
};
use pdfcraft_cos::{Document, SaveOptions};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Commits remembered for outcome queries after a lost acknowledgement.
pub const JOURNAL_ENTRIES: usize = 256;
/// Preparations held per session (oldest evicted first).
pub const MAX_PREPARED: usize = 8;
/// Spent/evicted preparation identities remembered for refusal and outcome queries.
pub const SPENT_TOKENS: usize = 256;

pub fn random_hex(bytes: usize) -> Result<String, ErrorBody> {
    let mut buffer = vec![0_u8; bytes];
    getrandom::fill(&mut buffer)
        .map_err(|_| ErrorBody::new(INTERNAL, "Cannot allocate a revision identity."))?;
    Ok(buffer.iter().map(|b| format!("{b:02x}")).collect())
}

/// Test-only fault injection at fixed transaction checkpoints. Never compiled into a
/// production build (`test-mutations` is a test feature and is not a default).
#[cfg(any(test, feature = "test-mutations"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Flip one byte inside the previous verified prefix after serialization.
    CorruptPrefix,
    /// Cut the appended revision so the candidate cannot be reopened cleanly.
    Truncate,
    /// The private working-copy publication fails before replacement.
    FailPublish,
    /// Cancellation arrives after verification, before the publication point.
    CancelBeforePublication,
    /// Pause before the publication-point cancellation check (wire cancellation tests).
    PauseBeforePublication,
    /// Pause after the publication point (a late cancel must still answer committed).
    PauseAfterPublication,
}

#[cfg(any(test, feature = "test-mutations"))]
const FAULT_PAUSE: std::time::Duration = std::time::Duration::from_millis(400);

/// `commit_edit` named a preparation that is not held (`pdf_service.commit_edit`).
pub fn preparation_gone() -> ErrorBody {
    ErrorBody::new(
        STALE_GEOMETRY,
        "That preview is no longer held: it was replaced, cancelled or used. Nothing was saved; prepare it again.",
    )
    .reason("preparation_gone")
}

/// What a mutation staged: its declared allowed-change set and kind-specific answer fields.
#[derive(Debug, Clone, Default)]
pub struct Staged {
    pub allowed: AllowedChanges,
    pub fields: Map<String, Value>,
}

/// One edit kind. Implementations never touch the verified document or any file.
pub trait Mutation {
    /// The change label (`ChangeRecord.label`), for example `annot.mark`.
    fn label(&self) -> &str;
    /// Edit the staged copy. `Ok(None)` is a successful no-op: no commit, no event.
    fn apply(
        &self,
        staged: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody>;
    /// Kind-specific verification over (last verified, reopened candidate).
    fn check(&self, _before: &Document, _after: &Document) -> Result<(), ErrorBody> {
        Ok(())
    }
    #[cfg(any(test, feature = "test-mutations"))]
    fn fault(&self) -> Fault {
        Fault::None
    }
}

/// The session's last verified state. Its bytes are the document's own source bytes.
pub struct VerifiedState {
    pub document: Document,
    pub digest: String,
    pub state_id: String,
}

impl VerifiedState {
    pub fn bytes(&self) -> &Arc<Vec<u8>> {
        self.document.bytes()
    }
}

/// Version tokens (`EditorContext`): opaque to hosts, bound to document and layout.
#[derive(Debug, Clone)]
pub struct Versions {
    doc: String,
    layout: u64,
    look: HashMap<usize, u64>,
    geo: HashMap<usize, u64>,
    font_epoch: u64,
}

impl Versions {
    pub fn new(doc: String) -> Self {
        Self {
            doc,
            layout: 0,
            look: HashMap::new(),
            geo: HashMap::new(),
            font_epoch: 0,
        }
    }
    pub fn doc(&self) -> &str {
        &self.doc
    }
    pub fn layout_token(&self) -> String {
        format!("{}.{}", self.doc, self.layout)
    }
    pub fn look_token(&self, page: usize) -> String {
        format!(
            "{}.{page}.{}",
            self.layout_token(),
            self.look.get(&page).copied().unwrap_or(0)
        )
    }
    pub fn geo_token(&self, page: usize) -> String {
        format!(
            "{}.{page}.{}",
            self.layout_token(),
            self.geo.get(&page).copied().unwrap_or(0)
        )
    }
    pub fn font_token(&self) -> String {
        format!("{}.{}.0", self.doc, self.font_epoch)
    }

    /// An edit's token against the current one (`EditorContext.require`).
    pub fn require(&self, got: Option<&str>, want: &str) -> Result<(), ErrorBody> {
        let got = got.unwrap_or("");
        if got.is_empty() {
            return Err(ErrorBody::new(
                STALE_GEOMETRY,
                "This request does not say which version of the document it was made against. Reload the page.",
            )
            .reason("missing_version"));
        }
        if got != want {
            if got.split('.').next() != Some(self.doc.as_str()) {
                return Err(ErrorBody::new(
                    STALE_GEOMETRY,
                    "A different document is open now. Reload the page.",
                )
                .reason("document_changed"));
            }
            return Err(ErrorBody::new(
                STALE_GEOMETRY,
                "The page changed after this was measured, so nothing was changed. Try again.",
            )
            .reason("stale_geometry"));
        }
        Ok(())
    }

    /// Fold one committed change into the tokens (`EditorContext.absorb`). Returns the
    /// affected pages, whether the layout changed and the answer's `tokens` member.
    fn absorb(
        &mut self,
        allowed: &AllowedChanges,
        page_count: usize,
    ) -> (Vec<usize>, bool, Option<Map<String, Value>>) {
        if allowed.layout {
            self.layout += 1;
            self.look.clear();
            self.geo.clear();
            self.font_epoch += 1;
            return ((0..page_count).collect(), true, None);
        }
        let pages: Vec<usize> = allowed
            .pages
            .iter()
            .copied()
            .filter(|p| *p < page_count)
            .collect();
        for &page in &pages {
            *self.look.entry(page).or_default() += 1;
            if allowed.moves_text {
                *self.geo.entry(page).or_default() += 1;
            }
        }
        let tokens = pages
            .iter()
            .map(|p| {
                (
                    p.to_string(),
                    json!({"look": self.look_token(*p), "geo": self.geo_token(*p)}),
                )
            })
            .collect();
        (pages, false, Some(tokens))
    }
}

/// One successful change between two verified states (`ChangeRecord`), plus the identities
/// that let a host or a later recovery task query its outcome after a lost acknowledgement.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitRecord {
    pub change_id: String,
    pub label: String,
    pub before_state_id: String,
    pub after_state_id: String,
    pub revision_before: u64,
    pub revision: u64,
    pub pages: Vec<usize>,
    pub layout_changed: bool,
    pub request_id: Option<u64>,
    pub token: Option<String>,
    pub digest: String,
}

impl CommitRecord {
    /// The portable `change_record` shape (D1.10 results.schema.json).
    pub fn change_record(&self) -> Value {
        json!({"change_id": self.change_id, "label": self.label,
            "before_state_id": self.before_state_id, "after_state_id": self.after_state_id,
            "pages": self.pages, "layout_changed": self.layout_changed, "fonts": []})
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenFate {
    Committed(String),
    Superseded,
    Cancelled,
    Failed,
    Evicted,
}

/// A held preparation: the identity a later `commit_edit` must present.
struct Prepared {
    token: String,
    revision: u64,
    state_id: String,
    page: Option<usize>,
    digest: String,
    mutation: Box<dyn Mutation>,
}

pub enum OutcomeKey<'a> {
    Request(u64),
    Change(&'a str),
    Token(&'a str),
}

#[derive(Debug, Clone, PartialEq)]
pub enum CommitOutcome {
    Committed(CommitRecord),
    Prepared {
        revision: u64,
        state_id: String,
    },
    NotCommitted(TokenFate),
    /// Never issued here, or no longer remembered (bounded journal).
    Unknown,
}

impl CommitOutcome {
    pub fn to_value(&self) -> Value {
        match self {
            Self::Committed(r) => json!({"outcome":"committed","change":r.change_record(),
                "revision":r.revision,"request_id":r.request_id}),
            Self::Prepared { revision, state_id } => {
                json!({"outcome":"prepared","revision":revision,"state_id":state_id})
            }
            Self::NotCommitted(fate) => json!({"outcome":"not_committed","fate":match fate {
                TokenFate::Committed(_) => "committed", TokenFate::Superseded => "superseded",
                TokenFate::Cancelled => "cancelled", TokenFate::Failed => "failed",
                TokenFate::Evicted => "evicted"}}),
            Self::Unknown => json!({"outcome":"unknown"}),
        }
    }
}

/// A verified candidate, ready for publication.
pub struct Candidate {
    before_state_id: String,
    revision_before: u64,
    staged: Staged,
    verified: VerifiedCandidate,
    label: String,
    #[cfg(any(test, feature = "test-mutations"))]
    fault: Fault,
}

impl Candidate {
    pub fn digest(&self) -> &str {
        &self.verified.digest
    }
    pub fn bytes(&self) -> &Arc<Vec<u8>> {
        &self.verified.bytes
    }
}

/// Immutable verified bytes and result fields used to draw a held preparation.
pub struct PreparationSnapshot {
    pub token: String,
    pub digest: String,
    pub bytes: Arc<Vec<u8>>,
    pub fields: Map<String, Value>,
}

/// What a successful publication reports to the session.
pub struct Published {
    pub record: CommitRecord,
    pub response: Value,
}

/// Revision, verified state, tokens, preparations and the commit journal of one session.
pub struct Revisions {
    state: VerifiedState,
    versions: Versions,
    revision: u64,
    history: crate::history::History,
    prefix: String,
    next_id: u64,
    commits: u64,
    journal: VecDeque<CommitRecord>,
    prepared: VecDeque<Prepared>,
    spent: VecDeque<(String, TokenFate)>,
}

impl Revisions {
    pub fn new(document: Document, digest: String, doc: String) -> Result<Self, ErrorBody> {
        let prefix = random_hex(4)?;
        let state_id = format!("st_{prefix}_1");
        let history = crate::history::History::new(
            state_id.clone(),
            Arc::clone(document.bytes()),
            digest.clone(),
        );
        Ok(Self {
            state: VerifiedState {
                document,
                digest,
                state_id: state_id.clone(),
            },
            versions: Versions::new(doc),
            revision: 0,
            history,
            prefix,
            next_id: 2,
            commits: 0,
            journal: VecDeque::new(),
            prepared: VecDeque::new(),
            spent: VecDeque::new(),
        })
    }

    pub fn document(&self) -> &Document {
        &self.state.document
    }

    pub fn backup_snapshot(&self) -> Result<crate::backup::Snapshot, ErrorBody> {
        self.history.snapshot()
    }
    pub fn adopt_restored_history(&mut self, history: crate::history::History) {
        self.state.state_id = history.current_id().to_owned();
        self.commits = history.current_ops();
        self.history = history;
    }
    pub fn state(&self) -> &VerifiedState {
        &self.state
    }
    pub fn versions(&self) -> &Versions {
        &self.versions
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn saved_state_id(&self) -> &str {
        self.history.saved()
    }
    pub fn commits(&self) -> u64 {
        self.commits
    }
    pub fn dirty(&self) -> bool {
        self.state.state_id != self.history.saved()
    }

    pub fn set_history_limit(&mut self, limit: u64) {
        self.history.set_limit(limit);
    }
    pub fn history_description(&self) -> Value {
        self.history.describe()
    }
    /// Only a receipt already authenticated by the owning session reaches this check.
    pub fn mark_saved(
        &mut self,
        state: &str,
        length: usize,
        digest: &str,
    ) -> Result<(), ErrorBody> {
        self.history.mark_saved(state, length, digest)
    }
    pub fn retained_state(&self, id: &str) -> Result<(usize, String), ErrorBody> {
        let state = self.history.state(id)?;
        Ok((state.length, state.digest.clone()))
    }
    pub fn restore(
        &mut self,
        direction: crate::history::Direction,
        change_id: Option<&str>,
        publish_bytes: &mut dyn FnMut(&[u8]) -> Result<(), ErrorBody>,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<String>, ErrorBody> {
        if let Some(control) = control {
            control.check()?;
        }
        let restoration = self.history.prepare(direction, change_id)?;
        let document = Document::open(Arc::clone(&restoration.bytes)).map_err(|_| {
            verify::failure("history_reopen", "The stored state cannot be reopened.")
        })?;
        if !document.repair_log().is_empty() || document.security().is_some() {
            return Err(verify::failure(
                "history_reopen",
                "The stored state did not reopen cleanly.",
            ));
        }
        if let Some(control) = control {
            control.check()?;
        }
        publish_bytes(&restoration.bytes)?;
        // Publication succeeded. Stack movement and state adoption are infallible from here.
        let id = restoration.change.as_ref().map(|c| c.change_id.clone());
        self.state = VerifiedState {
            document,
            digest: restoration.state.digest.clone(),
            state_id: restoration.state.id.clone(),
        };
        self.history.restored(&restoration);
        self.commits = self.history.current_ops();
        self.revision += 1;
        self.versions.absorb(
            &AllowedChanges {
                layout: true,
                ..Default::default()
            },
            pdfcraft_model::pages(&self.state.document).len(),
        );
        for held in std::mem::take(&mut self.prepared) {
            self.spend(held.token, TokenFate::Superseded);
        }
        Ok(id)
    }

    fn next_id(&mut self, kind: &str) -> String {
        let id = format!("{kind}_{}_{}", self.prefix, self.next_id);
        self.next_id += 1;
        id
    }

    /// `_live(expected_revision)`: checked on the lane immediately before the mutation runs.
    pub fn check_revision(&self, expected: Option<u64>) -> Result<(), ErrorBody> {
        match expected {
            Some(want) if want != self.revision => Err(ErrorBody::new(
                STALE_REVISION,
                format!(
                    "The document is at revision {}, not {want}: something changed it first. Nothing was changed.",
                    self.revision
                ),
            )
            .detail("revision", json!(self.revision))),
            _ => Ok(()),
        }
    }

    /// Apply `mutation` to a staged clone, serialize it incrementally and verify the bytes.
    /// Nothing about the session changes, whatever the result.
    pub fn stage(
        &self,
        mutation: &dyn Mutation,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Candidate>, ErrorBody> {
        let mut staged = self.state.document.clone();
        let Some(mut declared) = mutation.apply(&mut staged, control)? else {
            return Ok(None);
        };
        crate::below::tagging::follow(&self.state.document, &mut staged, &mut declared.allowed, matches!(mutation.label(), "text.reflow" | "text.replace"))?;
        if let Some(control) = control {
            control.check()?;
        }
        let options = SaveOptions {
            mod_date: None,
            object_streams: false,
            ..SaveOptions::default()
        };
        let written = if declared.allowed.full_rewrite {
            pdfcraft_cos::write_full(&staged, &options)
        } else {
            pdfcraft_cos::write_incremental(&staged, &options)
        }
        .map_err(|_| {
            ErrorBody::new(REFUSED, "The edited revision could not be written.")
                .reason("serialize_failed")
                .detail("stage", json!("serialize"))
        })?;
        drop(staged);
        #[cfg(any(test, feature = "test-mutations"))]
        let written = match mutation.fault() {
            Fault::CorruptPrefix => {
                let mut bytes = written;
                let at = self.state.bytes().len() / 2;
                bytes[at] ^= 0x20;
                bytes
            }
            Fault::Truncate => {
                let mut bytes = written;
                let keep = self.state.bytes().len() + (bytes.len() - self.state.bytes().len()) / 2;
                bytes.truncate(keep);
                bytes
            }
            _ => written,
        };
        let check = |before: &Document, after: &Document| mutation.check(before, after);
        let verified = verify::verify(
            &self.state.document,
            Arc::new(written),
            &declared.allowed,
            Some(&check),
            control,
        )?;
        Ok(Some(Candidate {
            before_state_id: self.state.state_id.clone(),
            revision_before: self.revision,
            staged: declared,
            verified,
            label: mutation.label().to_owned(),
            #[cfg(any(test, feature = "test-mutations"))]
            fault: mutation.fault(),
        }))
    }

    /// The publication point. `publish_bytes` atomically replaces the private working copy;
    /// if it fails nothing has changed. After it succeeds the in-memory swap is infallible.
    pub fn publish(
        &mut self,
        candidate: Candidate,
        publish_bytes: &mut dyn FnMut(&[u8]) -> Result<(), ErrorBody>,
        control: Option<&ExecutionControl>,
        request_id: Option<u64>,
        token: Option<String>,
    ) -> Result<Published, ErrorBody> {
        self.check_revision(Some(candidate.revision_before))?;
        if candidate.before_state_id != self.state.state_id {
            return Err(preparation_gone());
        }
        #[cfg(any(test, feature = "test-mutations"))]
        let fault = candidate.fault;
        #[cfg(any(test, feature = "test-mutations"))]
        if fault == Fault::PauseBeforePublication {
            eprintln!("D46_TEST before_publication");
            std::thread::sleep(FAULT_PAUSE);
        }
        #[cfg(not(any(test, feature = "test-mutations")))]
        let cancelled_by_fault = false;
        #[cfg(any(test, feature = "test-mutations"))]
        let cancelled_by_fault = fault == Fault::CancelBeforePublication;
        if cancelled_by_fault || control.is_some_and(ExecutionControl::is_cancelled) {
            return Err(ErrorBody::new(
                CANCELLED,
                "Cancelled before it was published; the document is as it was.",
            )
            .detail("stage", json!("before_publication")));
        }
        #[cfg(any(test, feature = "test-mutations"))]
        if fault == Fault::FailPublish {
            return Err(ErrorBody::new(
                REFUSED,
                "The verified revision could not be published to the private working copy.",
            )
            .reason("publication_failed")
            .detail("stage", json!("publication")));
        }
        let next_state = format!("st_{}_{}", self.prefix, self.next_id);
        let next_change = format!("ch_{}_{}", self.prefix, self.next_id + 1);
        let next_count = pdfcraft_model::pages(&candidate.verified.document).len();
        let planned_pages = if candidate.staged.allowed.layout {
            (0..next_count).collect()
        } else {
            candidate
                .staged
                .allowed
                .pages
                .iter()
                .copied()
                .filter(|p| *p < next_count)
                .collect()
        };
        let planned_record = CommitRecord {
            change_id: next_change,
            label: candidate.label.clone(),
            before_state_id: self.state.state_id.clone(),
            after_state_id: next_state,
            revision_before: self.revision,
            revision: self.revision + 1,
            pages: planned_pages,
            layout_changed: candidate.staged.allowed.layout,
            request_id,
            token: token.clone(),
            digest: candidate.verified.digest.clone(),
        };
        let pending_history = self.history.plan(
            &planned_record,
            self.state.bytes(),
            &candidate.verified.bytes,
            self.commits + 1,
        )?;
        publish_bytes(candidate.verified.bytes.as_slice())?;
        // Publication point: infallible from here on.
        let Candidate {
            staged,
            verified,
            label,
            ..
        } = candidate;
        let page_count = pdfcraft_model::pages(&verified.document).len();
        let before_state_id = self.state.state_id.clone();
        let after_state_id = self.next_id("st");
        let change_id = self.next_id("ch");
        let revision_before = self.revision;
        self.state = VerifiedState {
            document: verified.document,
            digest: verified.digest,
            state_id: after_state_id.clone(),
        };
        self.revision += 1;
        self.commits += 1;
        let (affected, relaid, tokens) = self.versions.absorb(&staged.allowed, page_count);
        // Every held preparation was measured against the state just replaced.
        for held in std::mem::take(&mut self.prepared) {
            let fate = if token.as_deref() == Some(held.token.as_str()) {
                TokenFate::Committed(change_id.clone())
            } else {
                TokenFate::Superseded
            };
            self.spend(held.token, fate);
        }
        if let Some(t) = &token
            && !self.spent.iter().any(|(s, _)| s == t)
        {
            self.spend(t.clone(), TokenFate::Committed(change_id.clone()));
        }
        let record = CommitRecord {
            change_id: change_id.clone(),
            label,
            before_state_id,
            after_state_id: after_state_id.clone(),
            revision_before,
            revision: self.revision,
            pages: affected.clone(),
            layout_changed: relaid,
            request_id,
            token,
            digest: self.state.digest.clone(),
        };
        self.history.record(pending_history, record.clone());
        self.journal.push_back(record.clone());
        while self.journal.len() > JOURNAL_ENTRIES {
            self.journal.pop_front();
        }
        let mut response = Map::new();
        response.insert("ok".into(), json!(true));
        response.insert("revision".into(), json!(self.revision));
        for (key, value) in staged.fields {
            response.insert(key, value);
        }
        response.insert("ops".into(), json!(self.commits));
        response.insert("affected_pages".into(), json!(affected));
        response.insert("layout_changed".into(), json!(relaid));
        response.insert("doc".into(), json!(self.versions.doc()));
        response.insert("layout".into(), json!(self.versions.layout_token()));
        if let Some(tokens) = tokens {
            response.insert("tokens".into(), Value::Object(tokens));
        }
        response.insert("change_id".into(), json!(change_id));
        response.insert("state_id".into(), json!(after_state_id));
        #[cfg(any(test, feature = "test-mutations"))]
        if fault == Fault::PauseAfterPublication {
            eprintln!("D46_TEST after_publication");
            std::thread::sleep(FAULT_PAUSE);
        }
        Ok(Published {
            record,
            response: Value::Object(response),
        })
    }

    /// A successful mutation that changed nothing: no commit, no event, no token change.
    pub fn no_op(&self, fields: Map<String, Value>) -> Value {
        let mut response = Map::new();
        response.insert("ok".into(), json!(true));
        response.insert("revision".into(), json!(self.revision));
        for (key, value) in fields {
            response.insert(key, value);
        }
        response.insert("ops".into(), json!(self.commits));
        response.insert("affected_pages".into(), json!([]));
        response.insert("layout_changed".into(), json!(false));
        response.insert("doc".into(), json!(self.versions.doc()));
        response.insert("layout".into(), json!(self.versions.layout_token()));
        response.insert("tokens".into(), json!({}));
        Value::Object(response)
    }

    fn spend(&mut self, token: String, fate: TokenFate) {
        self.spent.retain(|(t, _)| *t != token);
        self.spent.push_back((token, fate));
        while self.spent.len() > SPENT_TOKENS {
            self.spent.pop_front();
        }
    }

    /// Stage and verify now; hold the mutation under a fresh token bound to this revision,
    /// verified state and candidate digest. Returns `(token, digest)`.
    pub fn prepare(
        &mut self,
        mutation: Box<dyn Mutation>,
        page: Option<usize>,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<(String, String)>, ErrorBody> {
        Ok(self
            .prepare_snapshot(mutation, page, control)?
            .map(|p| (p.token, p.digest)))
    }

    pub fn prepare_snapshot(
        &mut self,
        mutation: Box<dyn Mutation>,
        page: Option<usize>,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<PreparationSnapshot>, ErrorBody> {
        let Some(candidate) = self.stage(mutation.as_ref(), control)? else {
            return Ok(None);
        };
        let token = format!("pt_{}", random_hex(16)?);
        let snapshot = PreparationSnapshot {
            token: token.clone(),
            digest: candidate.digest().to_owned(),
            bytes: Arc::clone(candidate.bytes()),
            fields: candidate.staged.fields.clone(),
        };
        let digest = candidate.digest().to_owned();
        self.prepared.push_back(Prepared {
            token,
            revision: self.revision,
            state_id: self.state.state_id.clone(),
            page,
            digest,
            mutation,
        });
        while self.prepared.len() > MAX_PREPARED {
            if let Some(old) = self.prepared.pop_front() {
                self.spend(old.token, TokenFate::Evicted);
            }
        }
        Ok(Some(snapshot))
    }

    /// The page a held token was prepared on, without spending it.
    pub fn prepared_page(&self, token: &str) -> Option<Option<usize>> {
        self.prepared
            .iter()
            .find(|p| p.token == token)
            .map(|p| p.page)
    }

    /// Take a held preparation for commit. Refuses a token that is not held, or one bound
    /// to another revision or verified state (`preparation_gone`).
    pub fn take_prepared(&mut self, token: &str) -> Result<(Box<dyn Mutation>, String), ErrorBody> {
        let gone = preparation_gone;
        let index = self
            .prepared
            .iter()
            .position(|p| p.token == token)
            .ok_or_else(gone)?;
        let held = self.prepared.remove(index).ok_or_else(gone)?;
        if held.revision != self.revision || held.state_id != self.state.state_id {
            self.spend(held.token, TokenFate::Superseded);
            return Err(gone());
        }
        Ok((held.mutation, held.digest))
    }

    /// Forget a token after a failed commit or a stale geometry check.
    pub fn retire(&mut self, token: &str, fate: TokenFate) {
        self.prepared.retain(|p| p.token != token);
        self.spend(token.to_owned(), fate);
    }

    /// `cancel_edit`: whether a held preparation was dropped.
    pub fn cancel(&mut self, token: &str) -> bool {
        let held = self.prepared.iter().any(|p| p.token == token);
        if held {
            self.retire(token, TokenFate::Cancelled);
        }
        held
    }

    /// What became of a request, change or preparation (bounded journal).
    pub fn outcome(&self, key: OutcomeKey<'_>) -> CommitOutcome {
        let committed = |pred: &dyn Fn(&CommitRecord) -> bool| {
            self.journal
                .iter()
                .rev()
                .find(|r| pred(r))
                .cloned()
                .map(CommitOutcome::Committed)
        };
        match key {
            OutcomeKey::Request(id) => {
                committed(&|r| r.request_id == Some(id)).unwrap_or(CommitOutcome::Unknown)
            }
            OutcomeKey::Change(id) => {
                committed(&|r| r.change_id == id).unwrap_or(CommitOutcome::Unknown)
            }
            OutcomeKey::Token(token) => {
                if let Some(p) = self.prepared.iter().find(|p| p.token == token) {
                    return CommitOutcome::Prepared {
                        revision: p.revision,
                        state_id: p.state_id.clone(),
                    };
                }
                match self.spent.iter().rev().find(|(t, _)| t == token) {
                    Some((_, TokenFate::Committed(change))) => {
                        committed(&|r| r.change_id == *change).unwrap_or(CommitOutcome::Unknown)
                    }
                    Some((_, fate)) => CommitOutcome::NotCommitted(fate.clone()),
                    None => CommitOutcome::Unknown,
                }
            }
        }
    }

    pub fn journal(&self) -> impl Iterator<Item = &CommitRecord> {
        self.journal.iter()
    }
}

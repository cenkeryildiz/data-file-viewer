//! Autonomous one-page search jobs. The shared lock protects DTOs only: native
//! extraction never runs while it is held, so reads/cancel stay responsive.
use crate::search_index::{CACHE, Needle, PageIndex};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{
    CANCELLED, ErrorBody, INTERNAL, INVALID_ARGUMENT, NOT_FOUND, REFUSED, STALE_REVISION,
    VERSION_GONE,
};
use pdfcraft_cos::Document;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const MAX_MATCHES: usize = 5000;
pub const MAX_RESULT_BYTES: usize = 32 << 20;
const MAX_LIMIT: usize = 200;
const IDLE: Duration = Duration::from_secs(120);
const TOMBSTONES: usize = 64;

/// `formula_source` needs the formula-block reader (the formula line); until it lands the scope is refused.
const SCOPES: [&str; 3] = ["text", "comments", "headings"];

pub fn capabilities() -> Value {
    json!({"version":1,"scopes":SCOPES,"case_sensitive":true,"whole_word":true,
        "max_query":256,"default_limit":100,"max_limit":MAX_LIMIT,"max_matches":MAX_MATCHES,
        "idle_seconds":IDLE.as_secs(),"active_per_session":1,
        "max_retained_match_bytes":MAX_RESULT_BYTES,"max_page_quads":MAX_MATCHES,
        "index_budget_bytes":crate::search_index::INDEX_BUDGET,
        "missing_features":[]})
}

fn bad(message: &str, reason: &'static str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message).reason(reason)
}
fn no_search() -> ErrorBody {
    ErrorBody::new(NOT_FOUND, "There is no such search.").reason("no_search")
}
fn stale(revision: u64) -> ErrorBody {
    ErrorBody::new(
        STALE_REVISION,
        "The document changed after this search started. Search again.",
    )
    .reason("search_stale")
    .detail("revision", json!(revision))
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn search_id(params: &Map<String, Value>) -> Result<&str, ErrorBody> {
    params
        .get("search_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("`search_id` is required.", "invalid_request"))
}
fn ended_error(reason: &'static str, revision: u64) -> ErrorBody {
    match reason {
        "stale" => stale(revision),
        "expired" => ErrorBody::new(VERSION_GONE, "This search expired. Search again.")
            .reason("search_expired"),
        "superseded" => {
            ErrorBody::new(CANCELLED, "This search was superseded.").reason("search_superseded")
        }
        _ => ErrorBody::new(CANCELLED, "This search was cancelled.").reason("search_cancelled"),
    }
}

struct Job {
    id: String,
    doc: String,
    revision: u64,
    needle: Arc<Needle>,
    scope: &'static str,
    pages_total: usize,
    next_page: usize,
    matches: Vec<Value>,
    bytes: usize,
    state: &'static str,
    touched: Instant,
    error: Option<ErrorBody>,
    step_control: Option<ExecutionControl>,
}
#[derive(Default)]
struct JobState {
    active: Option<Job>,
    ended: VecDeque<(String, &'static str)>,
    /// The session's current revision, advanced by each committed change.
    revision: u64,
    /// The session whose pages the shared index cache holds for this state.
    owner: String,
}
impl JobState {
    fn end(&mut self, reason: &'static str) {
        if let Some(job) = self.active.take() {
            if let Some(control) = job.step_control {
                control.cancel();
            }
            self.ended.push_back((job.id, reason));
            while self.ended.len() > TOMBSTONES {
                self.ended.pop_front();
            }
        }
    }
    fn expire(&mut self) {
        if self
            .active
            .as_ref()
            .is_some_and(|j| j.state == "running" && j.touched.elapsed() > IDLE)
        {
            self.end("expired");
        }
    }
    fn find(&self, id: &str, revision: u64) -> Result<&Job, ErrorBody> {
        if let Some(job) = self.active.as_ref().filter(|j| j.id == id) {
            return Ok(job);
        }
        if let Some((_, reason)) = self.ended.iter().find(|(old, _)| old == id) {
            return Err(ended_error(reason, revision));
        }
        Err(no_search())
    }
}

#[derive(Clone, Default)]
pub struct SearchJobs {
    shared: Arc<Mutex<JobState>>,
    /// Heading analysis rides the same background lane, below any search.
    pub outline: crate::outline::OutlineJobs,
}
impl SearchJobs {
    fn lock(&self) -> Result<MutexGuard<'_, JobState>, ErrorBody> {
        self.shared
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "Search state is unavailable."))
    }
    pub fn start(
        &self,
        owner: &str,
        doc: &str,
        layout: &str,
        revision: u64,
        pages_total: usize,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let query = params.get("query").and_then(Value::as_str).unwrap_or("");
        crate::text::validate_query(query)
            .map_err(|_| bad("Search requires between 1 and 256 characters.", "bad_query"))?;
        let flag = |name: &str| match params.get(name) {
            None => Ok(false),
            Some(v) => v
                .as_bool()
                .ok_or_else(|| bad("Search options must be boolean.", "invalid_request")),
        };
        let (case_sensitive, whole_word) = (flag("case_sensitive")?, flag("whole_word")?);
        let scope = params
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("text");
        if scope != "formula_source" && !SCOPES.contains(&scope) {
            return Err(bad("Unknown search scope.", "bad_scope"));
        }
        let Some(scope) = SCOPES.iter().find(|s| **s == scope).copied() else {
            return Err(ErrorBody::new(
                REFUSED,
                "This search scope is not supported. Nothing was searched.",
            )
            .reason("search_option_unsupported")
            .detail("option", json!("scope"))
            .detail("supported", json!(SCOPES)));
        };
        if let Some(expected) = params.get("expected_revision")
            && expected.as_u64() != Some(revision)
        {
            return Err(ErrorBody::new(
                STALE_REVISION,
                "The document revision is no longer current.",
            )
            .detail("revision", json!(revision)));
        }
        let mut identity = [0_u8; 16];
        getrandom::fill(&mut identity)
            .map_err(|_| ErrorBody::new(INTERNAL, "Cannot allocate a search identity."))?;
        if scope == "headings" {
            self.outline.start(revision, layout, pages_total, params)?;
        }
        let id = format!(
            "q{}",
            identity
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let answer = json!({"search_version":1,"search_id":id,"revision":revision,"doc":doc,"layout":layout,
            "pages_total":pages_total,"options":{"case_sensitive":case_sensitive,"whole_word":whole_word,"scope":scope},
            "limits":{"max_limit":MAX_LIMIT,"max_matches":MAX_MATCHES,"idle_seconds":IDLE.as_secs()}});
        let job = Job {
            id,
            doc: doc.into(),
            revision,
            needle: Arc::new(Needle::new(query, case_sensitive, whole_word)),
            scope,
            pages_total,
            next_page: 0,
            matches: Vec::new(),
            bytes: 0,
            state: if pages_total == 0 {
                "complete"
            } else {
                "running"
            },
            touched: Instant::now(),
            error: None,
            step_control: None,
        };
        let mut state = self.lock()?;
        state.end("superseded");
        state.owner = owner.into();
        state.active = Some(job);
        Ok(answer)
    }
    pub fn read(&self, revision: u64, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        let id = search_id(params)?;
        let cursor = match params.get("cursor") {
            None => 0,
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| bad("`cursor` must not be negative.", "bad_cursor"))?,
        };
        let limit = match params.get("limit") {
            None => 100,
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (1..=MAX_LIMIT).contains(n))
                .ok_or_else(|| bad("`limit` must be between 1 and 200.", "bad_limit"))?,
        };
        let mut state = self.lock()?;
        state.expire();
        let revision = revision.max(state.revision);
        let job = state.find(id, revision)?;
        if revision != job.revision {
            state.end("stale");
            return Err(stale(revision));
        }
        if let Some(error) = job.error.as_ref() {
            return Err(error.clone());
        }
        if cursor > job.matches.len() {
            return Err(bad(
                "`cursor` is past the matches found so far.",
                "bad_cursor",
            ));
        }
        let job = state.active.as_mut().ok_or_else(no_search)?;
        job.touched = Instant::now();
        let next = cursor.saturating_add(limit).min(job.matches.len());
        Ok(
            json!({"search_id":job.id,"revision":job.revision,"matches":job.matches[cursor..next],
            "next_cursor":if job.state!="running" && next>=job.matches.len() {None} else {Some(next)},
            "matches_found":job.matches.len(),"pages_scanned":job.next_page,"pages_total":job.pages_total,
            "complete":job.state=="complete","truncated":job.state=="truncated","state":job.state}),
        )
    }
    pub fn cancel(&self, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        let id = search_id(params)?;
        let mut state = self.lock()?;
        if let Some(job) = state.active.as_ref().filter(|j| j.id == id) {
            let result = json!({"cancelled":true,"search_id":id,"pages_scanned":job.next_page,"state_before":job.state});
            state.end("cancelled");
            return Ok(result);
        }
        if let Some((_, reason)) = state.ended.iter().find(|(old, _)| old == id) {
            return Ok(json!({"cancelled":false,"search_id":id,"reason":reason}));
        }
        Err(no_search())
    }
    /// A change was committed: the active search measured the replaced state and ends stale.
    pub fn advance(&self, revision: u64) {
        if let Ok(mut state) = self.lock() {
            state.revision = state.revision.max(revision);
            if state.active.as_ref().is_some_and(|j| j.revision < revision) {
                state.end("stale");
            }
            CACHE.purge(&state.owner);
        }
        self.outline.advance();
    }
    pub fn pending(&self) -> bool {
        let Ok(mut state) = self.lock() else {
            return false;
        };
        state.expire();
        state
            .active
            .as_ref()
            .is_some_and(|j| j.state == "running" && j.error.is_none())
            || self.outline.pending()
    }
    /// Drop this session's cached pages (the session closed).
    pub fn release(&self) {
        if let Ok(state) = self.lock() {
            CACHE.purge(&state.owner);
        }
    }
    /// A single native page, called only on the engine lane. Read/cancel use the
    /// cloned shared state without waiting for this extraction or its renderer.
    pub fn step(
        &self,
        document: &Document,
        renderer: &mut Option<crate::render::Renderer>,
        geo_of: &dyn Fn(usize) -> String,
        control: Option<&ExecutionControl>,
    ) -> Result<bool, ErrorBody> {
        checkpoint(control)?;
        let snapshot = {
            let mut state = self.lock()?;
            state.expire();
            let owner = state.owner.clone();
            let Some(job) = state
                .active
                .as_mut()
                .filter(|j| j.state == "running" && j.error.is_none())
            else {
                drop(state);
                return self.outline.step(document, geo_of, control);
            };
            job.step_control = control.cloned();
            (
                job.id.clone(),
                job.doc.clone(),
                job.revision,
                job.needle.clone(),
                job.scope,
                job.next_page,
                MAX_MATCHES - job.matches.len(),
                owner,
            )
        };
        let (id, doc, revision, needle, scope, page, remaining, owner) = snapshot;
        if scope == "headings" && self.outline.pending() {
            return self.outline.step(document, geo_of, control);
        }
        let geo = geo_of(page);
        let found: Result<(Vec<Value>, bool), ErrorBody> = (|| {
            let mut layer = |control| -> Result<_, ErrorBody> {
                let pages = crate::glyph_repair::pages(document);
                let extracted = if scope == "text" && page < pages.len() {
                    let ahead = (page + 1..pages.len().min(page + crate::render::SEARCH_WINDOW))
                        .filter(|&next| !CACHE.holds(&owner, revision, next));
                    let wanted: Vec<usize> = std::iter::once(page).chain(ahead).collect();
                    crate::render::search_text(document, renderer, &wanted, control)?
                } else {
                    crate::render::extract_text(document, renderer, page, control)?
                };
                let next = page + 1;
                let ahead = crate::render::search_trace(renderer).and_then(|slot| {
                    let begun = slot.take();
                    if scope == "text" && !CACHE.holds(&owner, revision, next) {
                        *slot = pages.get(next).and_then(|p| crate::glyph_repair::Ahead::new(document, p, next));
                    }
                    begun
                });
                match pages.get(page) {
                    Some(selected) => {
                        crate::glyph_repair::repair(document, selected, page, extracted, ahead, control)
                    }
                    None => Ok(extracted),
                }
            };
            let shown = if scope == "comments" {
                // Annotation text is searched per annotation; its quoted page text only when
                // a markup annotation can have one.
                let mut rows = crate::annotations::read_page(
                    document,
                    page,
                    &pdfcraft_render::text::PageText::default(),
                    control,
                )?;
                if rows.iter().any(|r| {
                    r["kind"].as_str().is_some_and(|k| {
                        matches!(k, "Highlight" | "Underline" | "StrikeOut" | "Squiggly")
                    })
                }) {
                    rows =
                        crate::annotations::read_page(document, page, &*layer(control)?, control)?;
                }
                item_hits(
                    &rows,
                    scope,
                    &needle,
                    remaining + 1,
                    (&id, &doc, page, &geo),
                    control,
                )?
            } else if scope == "headings" {
                item_hits(&self.outline.search_page(revision, page)?, scope, &needle,
                    remaining + 1, (&id, &doc, page, &geo), control)?
            } else {
                let index = match CACHE.get(&owner, revision, page) {
                    Some(index) => index,
                    None => {
                        let index = Arc::new(PageIndex::build(&*layer(control)?, control)?);
                        CACHE.put(&owner, revision, page, index.clone());
                        index
                    }
                };
                let mut matches = Vec::new();
                let hits = index.find(&needle, remaining + 1, control)?;
                let truncated = hits.len() > remaining;
                for (first, last) in hits.into_iter().take(remaining) {
                    let (quads, bounds, snippet, range) = index.locate(first, last, control)?;
                    matches.push(json!({"search_id":id,"doc":doc,"page":page,"geo":geo,"scope":"text",
                        "quads":quads,"box":bounds,"snippet":snippet,"range":range,"block":null,"node":null}));
                }
                (matches, truncated)
            };
            checkpoint(control)?;
            Ok(shown)
        })();
        let mut state = self.lock()?;
        let Some(job) = state
            .active
            .as_mut()
            .filter(|j| j.id == id && j.next_page == page && j.state == "running")
        else {
            return Ok(false);
        };
        job.step_control = None;
        let (matches, page_truncated) = match found {
            Ok(found) => found,
            Err(error) if error.code == CANCELLED => return Err(error),
            Err(error) => {
                job.error = Some(error.clone());
                return Err(error);
            }
        };
        if let Err(error) = checkpoint(control) {
            if error.code != CANCELLED {
                job.error = Some(error.clone());
            }
            return Err(error);
        }
        for mut item in matches {
            item["index"] = json!(job.matches.len());
            let bytes = serde_json::to_vec(&item)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize search match."))?
                .len();
            if job.matches.len() >= MAX_MATCHES {
                job.state = "truncated";
                break;
            }
            if job.bytes.saturating_add(bytes) > MAX_RESULT_BYTES {
                let error = ErrorBody::new(
                    dfv_pdf_protocol::errors::RESOURCE_LIMIT,
                    "Search matches exceed the retained-byte budget.",
                )
                .reason("search_result_limit");
                job.error = Some(error.clone());
                return Err(error);
            }
            job.bytes += bytes;
            job.matches.push(item);
        }
        job.next_page = page + 1;
        if page_truncated || (job.matches.len() >= MAX_MATCHES && job.next_page < job.pages_total) {
            job.state = "truncated";
        }
        if job.state == "running" && job.next_page >= job.pages_total {
            job.state = "complete";
        }
        Ok(true)
    }
}

/// Matches within a detected heading or an annotation field, located by its displayed box.
fn item_hits(
    rows: &[Value],
    scope: &str,
    needle: &Needle,
    limit: usize,
    at: (&str, &str, usize, &str),
    control: Option<&ExecutionControl>,
) -> Result<(Vec<Value>, bool), ErrorBody> {
    let (id, doc, page, geo) = at;
    let mut out = Vec::new();
    for row in rows {
        let r: Vec<f64> = (0..4).filter_map(|i| row["rect"][i].as_f64()).collect();
        let Ok([x0, y0, x1, y1]) = <[f64; 4]>::try_from(r) else {
            continue;
        };
        let fields: &[&str] = if scope == "headings" { &["title"] } else { &["contents", "author", "quoted"] };
        for &field in fields {
            let text = row[field].as_str().unwrap_or("");
            let (chars, at_cp) = crate::search_index::normalize_text(text);
            for (s, e) in needle.find(&chars, limit - out.len(), control)? {
                let (from, to) = (at_cp[s] as usize, at_cp[e - 1] as usize + 1);
                let (lo, hi) = (from.saturating_sub(40), (to + 40).min(text.chars().count()));
                let units = |a: usize, b: usize| {
                    text.chars()
                        .skip(a)
                        .take(b - a)
                        .map(char::len_utf16)
                        .sum::<usize>()
                };
                out.push(
                    json!({"search_id":id,"doc":doc,"page":page,"geo":geo,"scope":scope,
                    "quads":[[[x0,y0],[x1,y0],[x0,y1],[x1,y1]]],"box":[x0,y0,x1,y1],
                    "snippet":{"text":text.chars().skip(lo).take(hi-lo).collect::<String>(),
                        "start":units(lo,from),"end":units(lo,to)},
                    "range":[from,to],"block":null,"node":row["id"],
                    "annotation":row["xref"],"field":field}),
                );
                if out.len() == limit {
                    return Ok((out, true));
                }
            }
        }
    }
    Ok((out, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn heading_matches_use_heading_geometry_and_identity() {
        let headings = vec![json!({"id":"o0","title":"İstanbul forecasts","rect":[12,24,90,35]})];
        let needle = Needle::new("istanbul", false, true);
        let (found, truncated) = item_hits(&headings, "headings", &needle, 2, ("q", "doc", 0, "geo"), None).unwrap();
        assert!(!truncated);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["node"], "o0");
        assert_eq!(found[0]["box"], json!([12.0,24.0,90.0,35.0]));
    }

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }
    fn start(jobs: &SearchJobs) -> String {
        jobs.start(
            "s",
            "doc",
            "doc.0",
            0,
            3,
            &params(json!({"query":"example"})),
        )
        .unwrap()["search_id"]
            .as_str()
            .unwrap()
            .into()
    }
    #[test]
    fn start_options_supersession_and_cross_session_ids() {
        let jobs = SearchJobs::default();
        let first = start(&jobs);
        let jobs_opts = SearchJobs::default();
        let mut p = params(json!({"query":"example","scope":"formula_source"}));
        let refused = jobs_opts.start("s", "doc", "doc.0", 0, 3, &p).unwrap_err();
        assert_eq!(refused.reason, "search_option_unsupported");
        assert_eq!(refused.details["supported"], json!(SCOPES));
        p.insert("scope".into(), json!("everything"));
        assert_eq!(
            jobs_opts
                .start("s", "doc", "doc.0", 0, 3, &p)
                .unwrap_err()
                .reason,
            "bad_scope"
        );
        p.insert("scope".into(), json!("comments"));
        p.insert("case_sensitive".into(), json!(true));
        p.insert("whole_word".into(), json!(true));
        let started = jobs_opts.start("s", "doc", "doc.0", 0, 3, &p).unwrap();
        assert_eq!(
            started["options"],
            json!({"case_sensitive":true,"whole_word":true,"scope":"comments"})
        );
        p.insert("whole_word".into(), json!("yes"));
        assert_eq!(
            jobs_opts
                .start("s", "doc", "doc.0", 0, 3, &p)
                .unwrap_err()
                .code,
            INVALID_ARGUMENT
        );
        assert!(jobs.read(0, &params(json!({"search_id":first}))).is_ok());
        let second = start(&jobs);
        assert_ne!(first, second);
        assert_eq!(
            jobs.read(0, &params(json!({"search_id":first})))
                .unwrap_err()
                .reason,
            "search_superseded"
        );
        assert_eq!(
            SearchJobs::default()
                .read(0, &params(json!({"search_id":second})))
                .unwrap_err()
                .reason,
            "no_search"
        );
    }
    #[test]
    fn bounded_cursor_and_cancellation_release_matches() {
        let jobs = SearchJobs::default();
        let id = start(&jobs);
        for p in [
            json!({"search_id":id,"cursor":1}),
            json!({"search_id":id,"cursor":-1}),
            json!({"search_id":id,"limit":0}),
            json!({"search_id":id,"limit":201}),
        ] {
            assert_eq!(jobs.read(0, &params(p)).unwrap_err().code, INVALID_ARGUMENT);
        }
        let shared = jobs.clone();
        assert_eq!(
            shared.cancel(&params(json!({"search_id":id}))).unwrap()["cancelled"],
            true
        );
        assert!(!jobs.pending());
        assert_eq!(
            jobs.read(0, &params(json!({"search_id":id})))
                .unwrap_err()
                .reason,
            "search_cancelled"
        );
        assert_eq!(
            jobs.cancel(&params(json!({"search_id":id}))).unwrap()["cancelled"],
            false
        );
        assert_eq!(
            jobs.lock()
                .unwrap()
                .active
                .as_ref()
                .map(|j| j.matches.len()),
            None
        );
    }
    #[test]
    fn revision_expiry_query_and_tombstones_are_bounded() {
        let jobs = SearchJobs::default();
        for query in ["".to_owned(), "  ".to_owned(), "x".repeat(257)] {
            assert_eq!(
                jobs.start("s", "doc", "doc.0", 0, 3, &params(json!({"query":query})))
                    .unwrap_err()
                    .reason,
                "bad_query"
            );
        }
        assert_eq!(
            jobs.start(
                "s",
                "doc",
                "doc.0",
                0,
                3,
                &params(json!({"query":"x","expected_revision":1}))
            )
            .unwrap_err()
            .code,
            STALE_REVISION
        );
        let id = start(&jobs);
        assert_eq!(
            jobs.read(1, &params(json!({"search_id":id})))
                .unwrap_err()
                .reason,
            "search_stale"
        );
        let id = start(&jobs);
        jobs.lock().unwrap().active.as_mut().unwrap().touched =
            Instant::now() - IDLE - Duration::from_secs(1);
        assert!(!jobs.pending());
        assert_eq!(
            jobs.read(0, &params(json!({"search_id":id})))
                .unwrap_err()
                .reason,
            "search_expired"
        );
        for _ in 0..100 {
            start(&jobs);
        }
        assert_eq!(jobs.lock().unwrap().ended.len(), TOMBSTONES);
    }
    #[test]
    fn pages_read_ahead_answer_in_page_order() {
        let pages = 2 * crate::render::SEARCH_WINDOW + 1;
        let kids: String = (0..pages).map(|p| format!("{} 0 R ", 4 + 2 * p)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {pages} /MediaBox [0 0 300 200] >>"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        for p in 0..pages {
            // Uneven pages, so that workers finish out of order.
            let body = format!("BT /F 12 Tf 10 10 Td (example {p}) Tj ET\n").repeat(1 + 300 * (p % 3 == 1) as usize);
            objects.push(format!("<< /Type /Page /Parent 2 0 R /Contents {} 0 R /Resources << /Font << /F 3 0 R >> >> >>", 5 + 2 * p));
            objects.push(format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()));
        }
        let mut pdf = String::from("%PDF-1.7\n");
        let mut at = Vec::new();
        for object in objects {
            at.push(pdf.len());
            pdf += &format!("{} 0 obj\n{object}\nendobj\n", at.len());
        }
        let table = pdf.len();
        pdf += &format!("xref\n0 {}\n0000000000 65535 f \n", at.len() + 1);
        for offset in &at {
            pdf += &format!("{offset:010} 00000 n \n");
        }
        pdf += &format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF\n", at.len() + 1);
        let document = Document::open(Arc::new(pdf.into_bytes())).unwrap();
        let jobs = SearchJobs::default();
        let start = |query: &str| {
            jobs.start("ahead", "doc", "doc.0", 0, pages, &params(json!({"query":query}))).unwrap()["search_id"].clone()
        };
        let id = start("example");
        let mut renderer = None;
        while jobs.pending() {
            jobs.step(&document, &mut renderer, &|p| format!("doc.0.{p}.0"), None).unwrap();
        }
        let found = jobs.read(0, &params(json!({"search_id":id,"limit":200}))).unwrap();
        let mut order: Vec<u64> = found["matches"].as_array().unwrap().iter().map(|m| m["page"].as_u64().unwrap()).collect();
        order.dedup();
        assert_eq!(order, (0..pages as u64).collect::<Vec<_>>());
        for m in found["matches"].as_array().unwrap() {
            assert!(m["snippet"]["text"].as_str().unwrap().contains(&format!("example {}", m["page"])), "{m}");
        }
        jobs.release();
    }
    #[test]
    fn native_step_failure_is_explicit_and_cancelled_step_does_not_advance() {
        let jobs = SearchJobs::default();
        let id = start(&jobs);
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            jobs.step(
                &Document::new_empty(),
                &mut None,
                &|p| format!("doc.0.{p}.0"),
                Some(&control)
            )
            .unwrap_err()
            .code,
            CANCELLED
        );
        assert_eq!(
            jobs.read(0, &params(json!({"search_id":id}))).unwrap()["pages_scanned"],
            0
        );
        assert!(
            jobs.step(
                &Document::new_empty(),
                &mut None,
                &|p| format!("doc.0.{p}.0"),
                None
            )
            .is_err()
        );
        assert!(!jobs.pending());
        assert!(jobs.read(0, &params(json!({"search_id":id}))).is_err());
    }
}

//! Session ownership around the pinned pdfcraft COS/model APIs. Original files are read only.
//! Verified private-copy publication and bounded history stay session-owned; restart recovery is unavailable.
use crate::capabilities::{MAX_HELD_BYTES, MAX_PAGES, MAX_SESSIONS, MAX_SOURCE_BYTES};
use crate::transaction::{
    Candidate, CommitOutcome, OutcomeKey, Published, Revisions, TokenFate, preparation_gone,
};
use dfv_pdf_protocol::errors::{
    ErrorBody, INTERNAL, INVALID_ARGUMENT, NOT_FOUND, REFUSED, SESSION_CLOSED, UNAVAILABLE,
};
use dfv_pdf_protocol::{BinaryResult, ExecutionControl};
use pdfcraft_cos::{CosError, Document};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn io_error(e: std::io::Error) -> ErrorBody {
    ErrorBody::new(
        if e.kind() == std::io::ErrorKind::NotFound {
            NOT_FOUND
        } else {
            INVALID_ARGUMENT
        },
        "The PDF or its private working copy could not be accessed.",
    )
    .reason("open_failed")
}

fn token() -> Result<String, ErrorBody> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| ErrorBody::new(INTERNAL, "Cannot allocate a session identity."))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Only paths created by this object are cleaned. Never sweep a shared directory.
struct WorkCopy {
    dir: PathBuf,
    file: PathBuf,
}

impl WorkCopy {
    fn create(bytes: &[u8], clean: bool) -> Result<Self, ErrorBody> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        let dir =
            std::env::temp_dir().join(format!(".dfv-pdf-{}-{}", std::process::id(), token()?));
        builder.create(&dir).map_err(io_error)?;
        let work = Self {
            file: dir.join("working.pdf"),
            dir,
        };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&work.file)
            .and_then(|mut file| file.write_all(bytes))
            .map_err(io_error)?;
        crate::owner::write_marker(&work.dir, bytes, clean).map_err(io_error)?;
        Ok(work)
    }

    fn staging(&self) -> PathBuf {
        self.dir.join("working.pdf.staged")
    }

    /// Atomically replace the private working copy with verified bytes: write a new file
    /// beside it, flush, read it back against the expected digest, rename, then sync the
    /// directory. On any failure before the rename the previous copy is untouched and only
    /// this publication's staging file is removed. The original source is never written.
    fn publish(&self, bytes: &[u8]) -> Result<(), ErrorBody> {
        let staging = self.staging();
        let failed = |_| {
            let _ = fs::remove_file(&staging);
            ErrorBody::new(
                REFUSED,
                "The verified revision could not be published to the private working copy.",
            )
            .reason("publication_failed")
            .detail("stage", json!("publication"))
        };
        let _ = fs::remove_file(&staging);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&staging)
            .and_then(|mut file| {
                file.write_all(bytes)?;
                file.sync_all()
            })
            .map_err(failed)?;
        let readback = fs::read(&staging).map_err(failed)?;
        if crate::verify::digest(&readback) != crate::verify::digest(bytes) {
            return Err(failed(std::io::Error::other("readback mismatch")));
        }
        drop(readback);
        fs::rename(&staging, &self.file).map_err(failed)?;
        // The rename is visible; a directory-sync failure cannot undo it, so it is not an error.
        if let Ok(dir) = fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    fn clean(&self) -> Result<(), std::io::Error> {
        let staging = self.staging();
        let marker = self.dir.join("owner.json");
        for (path, directory) in [
            (&staging, false),
            (&self.file, false),
            (&marker, false),
            (&self.dir, true),
        ] {
            let result = if directory {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            };
            if let Err(e) = result
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Drop for WorkCopy {
    fn drop(&mut self) {
        if self.clean().is_err() {
            eprintln!("pdf_worker: WARNING private session cleanup failed");
        }
    }
}

pub struct Session {
    // The verified state owns the parsed document; the source is never reopened to edit it.
    rev: Revisions,
    source_path: PathBuf,
    source_file_identity: Option<crate::export::FileIdentity>,
    renderer: Option<crate::render::Renderer>,
    work: WorkCopy,
    id: String,
    document_id: String,
    source_name: String,
    digest: String,
    bytes: u64,
    page_count: usize,
    searches: crate::search::SearchJobs,
    receipts: VecDeque<Value>,
    source_identity: Value,
    backup_settings: Value,
    recovery_record: Option<PathBuf>,
    recovery_failed: bool,
    drafts: Arc<Mutex<crate::preparation::DraftGate>>,
    prepared_ui: VecDeque<crate::preparation::Held>,
}

impl Session {
    fn open(path: &str, held: u64) -> Result<Self, ErrorBody> {
        if path.is_empty() {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "Give the path of a PDF to open.",
            ));
        }
        let source_path = fs::canonicalize(path).map_err(io_error)?;
        // Opening a FIFO normally blocks before metadata can refuse it. Nonblocking open
        // also covers replacement with a special file between canonicalization and open.
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let source = options.open(&source_path).map_err(io_error)?;
        let before = source.metadata().map_err(io_error)?;
        if !before.is_file() {
            return Err(ErrorBody::new(
                NOT_FOUND,
                "The source is not a regular file.",
            ));
        }
        let cap = MAX_SOURCE_BYTES.min(MAX_HELD_BYTES.saturating_sub(held));
        if before.len() > cap {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "The PDF exceeds this build's source-byte budget.",
            )
            .reason("source_limit"));
        }
        // Bound the actual read too: a file can grow after metadata was sampled.
        let mut bytes = Vec::new();
        let mut reader = (&source).take(cap + 1);
        reader.read_to_end(&mut bytes).map_err(io_error)?;
        let after = source.metadata().map_err(io_error)?;
        if bytes.len() as u64 > cap
            || before.len() != after.len()
            || before.modified().ok() != after.modified().ok()
            || bytes.len() as u64 != before.len()
        {
            return Err(ErrorBody::new(REFUSED, "The source changed while opening.")
                .reason("source_changed"));
        }
        let digest: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let bytes = Arc::new(bytes);
        let document = Document::open(Arc::clone(&bytes)).map_err(|e| match e {
            CosError::NeedsPassword | CosError::WrongPassword => ErrorBody::new(
                REFUSED,
                "This PDF needs a password to open. Opening PDFs with a password is not supported yet.",
            )
            .reason("password_required"),
            CosError::Security(_) => ErrorBody::new(
                REFUSED,
                "This PDF is protected in a way that is not supported.",
            )
            .reason("open_refused"),
            _ => ErrorBody::new(REFUSED, "The file could not be opened as a supported PDF.")
                .reason("open_refused"),
        })?;
        if !document.repair_log().is_empty() {
            return Err(ErrorBody::new(
                REFUSED,
                "The PDF required repair; opening it for editing is refused.",
            )
            .reason("open_refused"));
        }
        let page_count = pdfcraft_model::pages(&document).len();
        if page_count == 0 || page_count > MAX_PAGES {
            return Err(ErrorBody::new(
                REFUSED,
                "The PDF has no pages or exceeds this build's page limit.",
            )
            .reason("open_refused"));
        }
        // Publish a registry entry only after parse and private-copy creation succeed.
        let work = WorkCopy::create(&bytes, true)?;
        let document_id = token()?;
        Ok(Self {
            rev: Revisions::new(document, digest.clone(), document_id.clone())?,
            source_path: source_path.clone(),
            source_file_identity: Some(crate::export::FileIdentity::of(&before)),
            renderer: None,
            work,
            id: format!("s_{}", token()?),
            document_id,
            source_name: Path::new(path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            digest,
            bytes: bytes.len() as u64,
            page_count,
            searches: crate::search::SearchJobs::default(),
            receipts: VecDeque::new(),
            source_identity: json!({"path":source_path,"name":Path::new(path).file_name().unwrap_or_default().to_string_lossy(),"length":bytes.len(),"digest":crate::backup::hash(&bytes),"info":{},"file_identity":crate::export::FileIdentity::of(&before).record()}),
            backup_settings: json!({"options":{}}),
            recovery_record: None,
            recovery_failed: false,
            drafts: Arc::new(Mutex::new(crate::preparation::DraftGate::default())),
            prepared_ui: VecDeque::new(),
        })
    }

    /// Current verified state and bounded undo/redo history descriptor.
    fn state(&self) -> Value {
        let versions = self.rev.versions();
        let pages: Vec<_> = (0..self.page_count)
            .map(|p| json!({"look": versions.look_token(p), "geo": versions.geo_token(p)}))
            .collect();
        let history = self.rev.history_description();
        json!({"session_id": self.id, "document_id": self.document_id,
            "source_name": self.source_name, "revision": self.rev.revision(),
            "layout": versions.layout_token(), "page_count": self.page_count,
            "current_state_id": self.rev.state().state_id, "saved_state_id": self.rev.saved_state_id(),
            "dirty": self.rev.dirty(), "can_undo": history["can_undo"], "can_redo": history["can_redo"],
            "undo_change_id": history["undo_change_id"], "redo_change_id": history["redo_change_id"], "pages": pages,
            "recovery": if self.recovery_failed {"failed"}else{"ok"}, "history_bytes": history["history_bytes"], "undo_label": history["undo_label"], "redo_label": history["redo_label"]})
    }

    fn note_recovery(&mut self, cause: &str) {
        let Some(root) = recovery_root() else {
            return;
        };
        let result = (|| {
            let snapshot = self.rev.backup_snapshot()?;
            let mut body = crate::backup::manifest(
                &snapshot,
                self.source_identity.clone(),
                &self.id,
                self.rev.revision(),
                true,
                cause,
            );
            body["settings"] = self.backup_settings.clone();
            let path = crate::backup::write(&root, &body, &snapshot, true)?;
            if let Some(old) = self.recovery_record.replace(path)
                && let Ok((_, body)) = crate::backup::read_manifest(&old)
            {
                let _ = crate::backup::delete(&old, body["backup_id"].as_str().unwrap_or(""));
            }
            Ok::<(), ErrorBody>(())
        })();
        self.recovery_failed = result.is_err();
        if let Err(error) = result {
            eprintln!(
                "pdf_worker: WARNING recovery checkpoint failed: {}",
                error.message
            );
        }
    }
    fn discard_recovery(&mut self) -> Result<(), ErrorBody> {
        if let Some(path) = &self.recovery_record {
            let (_, body) = crate::backup::read_manifest(path)?;
            crate::backup::delete(path, body["backup_id"].as_str().unwrap_or(""))?;
        }
        self.recovery_record = None;
        Ok(())
    }

    fn look(&self, page: usize) -> String {
        self.rev.versions().look_token(page)
    }

    fn geo(&self, page: usize) -> String {
        self.rev.versions().geo_token(page)
    }

    /// A paragraph edit of the text at the command's point: the page's own paragraph, else one drawn by a form.
    /// With `preview` (the point), also the paragraph as it was and its box, for the prepared preview.
    fn paragraph_edit(
        &mut self,
        page: usize,
        command: &Map<String, Value>,
        preview: Option<[f64; 2]>,
        control: Option<&ExecutionControl>,
    ) -> Result<(Box<dyn crate::transaction::Mutation>, Value, [f64; 4]), ErrorBody> {
        let document = self.rev.document();
        let set = |key: &str| command.get(key).is_some_and(|v| !v.is_null());
        let at = |key: &str| command.get(key).and_then(Value::as_f64);
        // All text deleted: a paragraph of one row goes as that line would.
        if command.get("new_text").and_then(Value::as_str).is_some_and(|t| t.trim().is_empty())
            && !["move", "width", "format"].into_iter().any(set)
            && let Some((x, y)) = at("x").zip(at("y"))
            && let Ok(old) = crate::reflow::describe(document, page, x, y, control)
            && old["lines"] == 1
        {
            let layer = crate::render::extract_text(document, &mut self.renderer, page, control)?;
            let plain = json!({"kind": "text.replace", "page": page, "x": x, "y": y, "new_text": "", "expect_old": old["text"]});
            let line = crate::form_scope::text_mutation(document, plain.as_object().unwrap_or(command), &layer, control)?;
            let shown = json!({"valid": true, "box": old["box"], "lines": 0, "block": false,
                "layout": {"width": old["column_width"], "align": old["align"], "size": old["size"], "lines": 0, "display_align": null}});
            let old_box = std::array::from_fn(|i| old["box"][i].as_f64().unwrap_or(0.));
            return Ok((Box::new(crate::text_edit::Emptied { line, shown }), old, old_box));
        }
        if set("move") {
            let at = |key: &str| command.get(key).and_then(Value::as_f64);
            let found = at("x").zip(at("y")).ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a point or a valid block id."))
                .and_then(|(x, y)| crate::reflow::describe(document, page, x, y, control))
                .and_then(|old| {
                    let mutation = crate::below::translate::Move::parse(document, command, &old, control)?;
                    let old_box = mutation.old_box(document)?;
                    Ok((Box::new(mutation) as Box<dyn crate::transaction::Mutation>, old, old_box))
                });
            return found.or_else(|error| {
                // Name the form case: that paragraph can be edited, but not moved.
                let mut plain = command.clone();
                plain.remove("move");
                let layer = crate::render::extract_text(document, &mut self.renderer, page, control)?;
                if crate::form_scope::reflow(document, &plain, &layer, control, false, error.clone()).is_ok() {
                    return Err(crate::fallback::refused("paragraph_move_form_unsupported", "This paragraph is drawn by a form and cannot be moved on its own; nothing was changed."));
                }
                Err(error)
            });
        }
        if set("width") {
            // Text of a form is not found here; the form path below reads it.
            if let Ok(edit) = crate::below::Moving::parse(document, command, control, false) {
                crate::below::translate::resize_guard(document, page, edit.old_box(document)?)?;
            }
        }
        let on_page = || -> Result<_, ErrorBody> {
            let old = match preview {
                Some([x, y]) => crate::reflow::describe(document, page, x, y, control)?,
                None => Value::Null,
            };
            let mutation = crate::below::Moving::parse(document, command, control, preview.is_some())?;
            let mutation = if preview.is_some() { mutation.for_preview() } else { mutation };
            let old_box = if preview.is_some() { mutation.old_box(document)? } else { [0.; 4] };
            Ok((Box::new(mutation) as Box<dyn crate::transaction::Mutation>, old, old_box))
        };
        match on_page() {
            Ok(found) => Ok(found),
            Err(error) => {
                let layer = crate::render::extract_text(document, &mut self.renderer, page, control)?;
                let form = crate::form_scope::reflow(document, command, &layer, control, preview.is_some(), error)?;
                Ok((form.mutation, form.old, form.old_box))
            }
        }
    }

    fn layout(&self) -> String {
        self.rev.versions().layout_token()
    }

    /// An encrypted source that opens without a password. Its bytes are never decrypted to disk.
    fn protected(&self) -> bool {
        self.rev.document().security().is_some()
    }

    fn document_info(&self) -> Result<Value, ErrorBody> {
        let document = self.rev.document();
        let pages=pdfcraft_model::pages(document).iter().enumerate().map(|(index,page)| {
            let (width,height)=page.display_size(document);
            if !width.is_finite() || !height.is_finite() || width<=0.0 || height<=0.0 {
                return Err(ErrorBody::new(REFUSED,"The document contains invalid displayed page bounds.").reason("page_geometry"));
            }
            Ok(json!({"index":index,"width":width,"height":height,"rotation":page.rotation(document),
                   "look":self.look(index),"geo":self.geo(index)}))
        }).collect::<Result<Vec<_>,ErrorBody>>()?;
        let copy_allowed = document.permissions().is_none_or(|p| p.copy());
        let mut warnings = Vec::new();
        if self.protected() {
            warnings.push(format!(
                "This PDF is protected by its author, so it is view-only: you can read and search it, but not change or export it.{}",
                if copy_allowed { "" } else { " Copying text is not allowed either." }
            ));
        }
        Ok(
            json!({"name":self.source_name,"path":self.source_path,"pages":pages,"revision":self.rev.revision(),
            "doc":self.document_id,"layout":self.layout(),
            "info":{"encrypted":self.protected(),"copy_allowed":copy_allowed,"repaired":false,"pdf_version":document.version()},
            "warnings":warnings,"ops":self.rev.commits(),"source_bytes":self.bytes,"source_digest":self.digest,
            "verified_digest":self.rev.state().digest,"verified_length":self.rev.state().bytes().len(),
            "render_cache":crate::render::cache_report(&self.renderer),
            "labels":crate::navigation::labels(document, None)?,
            "palette":crate::capabilities::DEFAULT_MARK_PALETTE,
            "render":{"view_dpi":crate::render::DEFAULT_DPI,"max_dpi":crate::render::MAX_DPI,
                "max_pixels":crate::render::MAX_PIXELS,"tile":crate::render::TILE_SIDE,"max_side":crate::render::MAX_SIDE}}),
        )
    }

    fn text_read(
        &mut self,
        method: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let page = params
            .get(if method == "probe_text" {
                "page"
            } else {
                "page_no"
            })
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n < self.page_count)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let geo = self.geo(page);
        if method == "probe_text"
            && params
                .get("geo")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.is_empty() && v != geo)
        {
            return Err(ErrorBody::new(
                dfv_pdf_protocol::errors::STALE_GEOMETRY,
                "The page geometry changed.",
            )
            .reason("stale_geometry"));
        }
        if params
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty() && v != geo)
        {
            return Err(ErrorBody::new(
                dfv_pdf_protocol::errors::VERSION_GONE,
                "The page's geometry version is no longer current.",
            ));
        }
        if method == "read_block" {
            return crate::reflow::read(
                self.rev.document(),
                page,
                params.get("block_id").and_then(Value::as_str).unwrap_or(""),
                &geo,
            );
        }
        let revision = self.rev.revision();
        let document = self.rev.document();
        let pages = pdfcraft_model::pages(document);
        let selected = pages
            .get(page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let display = selected.display_size(document);
        let extracted = crate::render::extract_text(document, &mut self.renderer, page, control)?;
        // Edits and source overlays keep the reader's raw glyph text; only reading repairs it.
        let extracted = if matches!(method, "get_page_lines" | "search_page") {
            crate::glyph_repair::repair(document, selected, page, extracted, None, control)?
        } else {
            extracted
        };
        match method {
            "probe_text" => {
                let font = self.rev.versions().font_token();
                let info = crate::text_edit::probe(document, params, &extracted, &geo, &font, control);
                match &info {
                    Ok(info) if info["found"] == json!(false) => {}
                    Err(error) if crate::form_scope::turned(error) => {}
                    _ => return info,
                }
                // Nothing upright on the page itself: the text may be drawn by a form, or turned.
                let scoped = crate::form_scope::probe(document, params, &geo, &font, info.is_err(), control)?;
                scoped.map_or(info, Ok)
            }
            "get_page_text" => crate::overlay::page_overlay(
                document,
                page,
                &extracted,
                &geo,
                params
                    .get("detail")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                control,
            ),
            "get_page_lines" => crate::text::page_lines(&extracted, page, display, &geo, control),
            "search_page" => crate::text::search_page(
                &extracted,
                page,
                params.get("query").and_then(Value::as_str).unwrap_or(""),
                &geo,
                revision,
                control,
            ),
            _ => Err(dfv_pdf_protocol::not_implemented(method)),
        }
    }

    fn render(
        &mut self,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<BinaryResult, ErrorBody> {
        let page = params
            .get("page_no")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n < self.page_count)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let version = self.look(page);
        let document = self.rev.document();
        let pages = pdfcraft_model::pages(document);
        let selected = pages
            .get(page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let (width, height) = selected.display_size(document);
        crate::render::draw_screen(
            document,
            &mut self.renderer,
            page,
            (width, height),
            params,
            &version,
            control,
        )
    }

    /// Publish a verified candidate, then retire everything derived from the replaced state.
    fn commit_candidate(
        &mut self,
        candidate: Candidate,
        control: Option<&ExecutionControl>,
        request_id: Option<u64>,
        token: Option<String>,
    ) -> Result<Published, ErrorBody> {
        if self.recovery_failed {
            return Err(ErrorBody::new(
                REFUSED,
                "Recovery storage failed; back up this state before continuing.",
            )
            .reason("recovery_failed"));
        }
        let work = &self.work;
        let published = self.rev.publish(
            candidate,
            &mut |bytes| work.publish(bytes),
            control,
            request_id,
            token,
        )?;
        // The raster worker and its cache were bound to the replaced bytes.
        self.renderer = None;
        self.prepared_ui.clear();
        self.page_count = pdfcraft_model::pages(self.rev.document()).len();
        self.searches.advance(self.rev.revision());
        Ok(published)
    }

    /// Stage, verify and publish one mutation. A no-op answers without a change. D4.7 edit
    /// kinds call this; until then only the test-only mutation does.
    fn run(
        &mut self,
        mutation: &dyn crate::transaction::Mutation,
        control: Option<&ExecutionControl>,
        request_id: Option<u64>,
    ) -> Result<(Value, Option<Published>), ErrorBody> {
        match self.rev.stage(mutation, control)? {
            None => Ok((self.rev.no_op(Map::new()), None)),
            Some(candidate) => {
                let published = self.commit_candidate(candidate, control, request_id, None)?;
                Ok((published.response.clone(), Some(published)))
            }
        }
    }

    #[cfg(any(test, feature = "test-mutations"))]
    fn prepare(
        &mut self,
        mutation: Box<dyn crate::transaction::Mutation>,
        page: usize,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let prepared = self.rev.prepare(mutation, Some(page), control)?;
        Ok(match prepared {
            Some((token, digest)) => {
                json!({"ok": true, "token": token, "revision": self.rev.revision(),
                "geo": self.geo(page), "prepared_digest": digest})
            }
            None => {
                json!({"ok": true, "token": null, "revision": self.rev.revision(), "geo": self.geo(page)})
            }
        })
    }
}

fn object_preview(snapshot: &crate::transaction::PreparationSnapshot, page: usize, dpi: Option<u64>, control: Option<&ExecutionControl>) -> Result<Value, ErrorBody> {
    let document = Document::open(Arc::clone(&snapshot.bytes))
        .map_err(|_| ErrorBody::new(INTERNAL, "The prepared candidate could not be reopened."))?;
    let region = snapshot.fields.get("region").and_then(Value::as_array).filter(|a| a.len() == 4)
        .ok_or_else(|| ErrorBody::new(INTERNAL, "The prepared object has no bounds."))?;
    let mut area = [0.; 4];
    for (i, v) in area.iter_mut().enumerate() {
        *v = region[i].as_f64().unwrap_or(0.) + if i < 2 { -3. } else { 3. };
    }
    crate::render::preparation_preview(&document, page, area, dpi.unwrap_or(144), control)
}

#[derive(Default)]
pub struct Sessions {
    active: HashMap<String, Session>,
    closed: HashSet<String>,
    search_registry: Arc<SearchControl>,
    background_cursor: usize,
    /// `document_changed` bodies not yet written, in publication order.
    events: Vec<Value>,
    service_seq: u64,
    backups: HashMap<String, BackupEntry>,
}

struct BackupEntry {
    path: PathBuf,
    receipt: Option<Value>,
    deleted: bool,
}
fn recovery_root() -> Option<PathBuf> {
    std::env::var_os("DFV_PDF_RECOVERY_ROOT")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[derive(Default)]
struct SearchControl {
    registry: Mutex<HashMap<String, crate::search::SearchJobs>>,
    drafts: Mutex<HashMap<String, Arc<Mutex<crate::preparation::DraftGate>>>>,
}

impl dfv_pdf_protocol::ConcurrentControl for SearchControl {
    fn call(&self, call: dfv_pdf_protocol::Call<'_>) -> Option<dfv_pdf_protocol::Outcome> {
        if matches!(call.method, "prepare_edit" | "cancel_edit") {
            let observe = (|| {
                let gate = self
                    .drafts
                    .lock()
                    .map_err(|_| ErrorBody::new(INTERNAL, "The draft registry failed."))?
                    .get(call.session_id.unwrap_or(""))
                    .cloned();
                if let Some(gate) = gate {
                    let mut gate = gate
                        .lock()
                        .map_err(|_| ErrorBody::new(INTERNAL, "The draft gate failed."))?;
                    if call.method == "prepare_edit" {
                        if let Some((editor, generation)) = crate::preparation::editor(call.params)?
                            && !gate.admit(editor, generation)
                        {
                            return Err(crate::preparation::superseded());
                        }
                    } else if let Some(editor) = call
                        .params
                        .get("editor")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        gate.close(editor)?;
                    }
                }
                Ok(())
            })();
            if let Err(error) = observe {
                return Some(Err(error));
            }
            return None;
        }
        if call.method == "read_outline_analysis" {
            let job = self.registry.lock().ok()?.get(call.session_id?)?.clone();
            return job.outline.progress(call.params).map(|answer| {
                serde_json::to_vec(&answer?)
                    .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize outline progress."))
            });
        }
        if !matches!(call.method, "read_search" | "cancel_search") {
            return None;
        }
        let result = (|| {
            let job = self
                .registry
                .lock()
                .map_err(|_| ErrorBody::new(INTERNAL, "The search registry failed."))?
                .get(call.session_id.unwrap_or(""))
                .cloned()
                .ok_or_else(|| {
                    ErrorBody::new(SESSION_CLOSED, "No such session.").reason("no_session")
                })?;
            let value = match call.method {
                "read_search" => job.read(0, call.params),
                _ => job.cancel(call.params),
            }?;
            serde_json::to_vec(&value)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize search control."))
        })();
        Some(result)
    }
}

impl Sessions {
    pub fn search_control(&self) -> Arc<dyn dfv_pdf_protocol::ConcurrentControl> {
        self.search_registry.clone()
    }

    pub fn search_call(
        &self,
        id: &str,
        method: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        match method {
            "start_search" => session.searches.start(
                &session.id,
                &session.document_id,
                &session.layout(),
                session.rev.revision(),
                session.page_count,
                params,
            ),
            "read_search" => session.searches.read(session.rev.revision(), params),
            "start_outline_analysis" => session.searches.outline.start(
                session.rev.revision(),
                &session.layout(),
                session.page_count,
                params,
            ),
            "read_outline_analysis" => {
                session
                    .searches
                    .outline
                    .read(session.rev.revision(), &session.layout(), params)
            }
            "cancel_outline_analysis" => {
                session
                    .searches
                    .outline
                    .cancel(session.rev.revision(), &session.layout(), params)
            }
            _ => session.searches.cancel(params),
        }
    }

    pub fn has_background(&self) -> bool {
        self.active
            .values()
            .any(|session| session.searches.pending())
    }

    pub fn background_step(&mut self, control: &ExecutionControl) -> bool {
        // Stable order plus cursor prevents a long document starving another session.
        let mut ids = self.active.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        if ids.is_empty() {
            return false;
        }
        for offset in 0..ids.len() {
            let index = (self.background_cursor + offset) % ids.len();
            let session = self
                .active
                .get_mut(&ids[index])
                .expect("active session key");
            let stepped = session.searches.pending();
            if stepped {
                let versions = session.rev.versions().clone();
                let geo = |page: usize| versions.geo_token(page);
                let _ = session.searches.step(
                    session.rev.document(),
                    &mut session.renderer,
                    &geo,
                    Some(control),
                );
                self.background_cursor = (index + 1) % ids.len();
            }
            // Finished, failed or cancelled: the search's workers have no one left to read for.
            if !session.searches.pending()
                && let Some(renderer) = &mut session.renderer
            {
                renderer.end_search();
            }
            if stepped {
                break;
            }
        }
        self.has_background()
    }
    pub fn navigation_read(
        &self,
        id: &str,
        method: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        let layout = session.layout();
        if method == "list_form_fields" {
            if session.protected() {
                return Err(ErrorBody::new(REFUSED, "Form data is unavailable for a protected document.").reason("document_protected"));
            }
            if let Some(control) = control { control.check()?; }
            return crate::forms::list(session.rev.document(), session.rev.versions().doc(), &layout, session.rev.revision());
        }
        if matches!(method, "list_layers" | "get_structure") {
            if let Some(control) = control { control.check()?; }
            let (doc, token, revision) = (session.rev.document(), session.rev.versions().doc(), session.rev.revision());
            if method == "list_layers" {
                return crate::layers::list(doc, token, &layout, revision);
            }
            let mut tree = crate::structure::read(doc, params, token, &layout, revision)?;
            if params.get("checks").and_then(Value::as_bool) == Some(true) {
                if session.protected() {
                    return Err(ErrorBody::new(REFUSED, "A protected document is not checked.").reason("document_protected"));
                }
                // Edits are appended, so the opened file is still the front of the current one.
                let opened = doc
                    .bytes()
                    .get(..usize::try_from(session.bytes).unwrap_or(usize::MAX))
                    .filter(|b| crate::verify::digest(b) == session.digest)
                    .and_then(|b| Document::open(std::sync::Arc::new(b.to_vec())).ok());
                let (findings, more) = crate::below::tagging::findings(doc, opened.as_ref(), control)?;
                tree["findings"] = json!(findings);
                tree["findings_truncated"] = json!(more);
            }
            return Ok(tree);
        }
        if method == "get_navigation" {
            return crate::navigation::document_navigation(
                session.rev.document(),
                &layout,
                control,
            );
        }
        let page = params
            .get("page_no")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n < session.page_count)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let geo = session.geo(page);
        check_version(params, &geo)?;
        crate::navigation::page_links(session.rev.document(), page, &geo, &layout, control)
    }

    pub fn font(
        &self,
        id: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<BinaryResult, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        let xref = params
            .get("xref")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such font."))?;
        let version = session.rev.versions().font_token();
        check_version(params, &version)?;
        crate::fonts::get_font(session.rev.document(), xref, version, control)
    }

    pub fn annotations(
        &mut self,
        id: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        let wanted = crate::annotations::wanted(params, session.page_count)?;
        let pages = wanted
            .clone()
            .unwrap_or_else(|| (0..session.page_count).collect());
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        let model_pages = pdfcraft_model::pages(session.rev.document());
        for page in pages {
            let layer = crate::render::extract_text(
                session.rev.document(),
                &mut session.renderer,
                page,
                control,
            )?;
            let selected = model_pages
                .get(page)
                .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
            let layer = crate::glyph_repair::repair(
                session.rev.document(),
                selected,
                page,
                layer,
                None,
                control,
            )?;
            let found =
                crate::annotations::read_page(session.rev.document(), page, &layer, control)?;
            for row in found {
                bytes = bytes.saturating_add(row.to_string().len());
                if bytes > 2 << 20 {
                    return Err(ErrorBody::new(
                        dfv_pdf_protocol::errors::RESOURCE_LIMIT,
                        "Annotation output exceeds the native byte budget.",
                    )
                    .reason("annotation_limit"));
                }
                rows.push(row);
                if rows.len() > crate::annotations::MAX_ANNOTS {
                    break;
                }
            }
            if rows.len() > crate::annotations::MAX_ANNOTS {
                break;
            }
        }
        let truncated = rows.len() > crate::annotations::MAX_ANNOTS;
        rows.truncate(crate::annotations::MAX_ANNOTS);
        let mut result = json!({"annots":rows,"truncated":truncated,"revision":session.rev.revision(),"doc":session.document_id,"layout":session.rev.versions().layout_token()});
        if let Some(wanted) = wanted {
            result["pages"] = json!(wanted)
        }
        Ok(result)
    }

    /// Formulas this tool placed and can still edit (records that match their drawing exactly).
    pub fn formulas(&mut self, id: &str) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        let rows: Vec<Value> = crate::formula::list(session.rev.document())
            .iter()
            .map(|f| f.to_json(session.rev.document()))
            .collect();
        Ok(
            json!({"formulas": rows, "revision": session.rev.revision(), "doc": session.document_id,
            "layout": session.rev.versions().layout_token()}),
        )
    }

    pub fn text_read(
        &mut self,
        id: &str,
        method: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        if method == "search_page" {
            crate::text::validate_query(params.get("query").and_then(Value::as_str).unwrap_or(""))?;
        }
        if !self.active.contains_key(id) {
            return Err(self.missing(id));
        }
        self.active
            .get_mut(id)
            .ok_or_else(|| ErrorBody::new(INTERNAL, "The session disappeared."))?
            .text_read(method, params, control)
    }

    pub fn open(&mut self, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        if let Some(options) = params.get("options").and_then(Value::as_object) {
            for (name, value) in options {
                if name != "history_max_bytes" || !value.as_u64().is_some_and(|n| n > 0) {
                    return Err(ErrorBody::new(
                        INVALID_ARGUMENT,
                        "Unknown or invalid open option.",
                    ));
                }
            }
        }
        if self.active.len() >= MAX_SESSIONS {
            return Err(
                ErrorBody::new(UNAVAILABLE, "Close a document before opening another.")
                    .reason("session_limit"),
            );
        }
        let path = params
            .get("source_path")
            .and_then(Value::as_str)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give the path of a PDF to open."))?;
        let held = self.active.values().map(|s| s.bytes).sum();
        let mut session = Session::open(path, held)?;
        if let Some(limit) = params
            .get("options")
            .and_then(Value::as_object)
            .and_then(|v| v.get("history_max_bytes"))
            .and_then(Value::as_u64)
        {
            session.rev.set_history_limit(limit);
        }
        session.note_recovery("open");
        let state = session.state();
        let encoded = serde_json::to_vec(&state)
            .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the initial state."))?;
        if encoded.len() > dfv_pdf_protocol::worker::INLINE_RESULT_BYTES {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "This document's initial state exceeds the inline-result budget.",
            )
            .reason("open_result_limit"));
        }
        self.search_registry
            .registry
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The search registry failed."))?
            .insert(session.id.clone(), session.searches.clone());
        self.search_registry
            .drafts
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The draft registry failed."))?
            .insert(session.id.clone(), Arc::clone(&session.drafts));
        self.active.insert(session.id.clone(), session);
        Ok(state)
    }

    fn missing(&self, id: &str) -> ErrorBody {
        if self.closed.contains(id) {
            ErrorBody::new(SESSION_CLOSED, "That document was closed.").reason("session_closed")
        } else {
            ErrorBody::new(SESSION_CLOSED, "No such session.").reason("no_session")
        }
    }

    pub fn state(&self, id: &str) -> Result<Value, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        Ok(session.state())
    }

    pub fn protected(&self, id: &str) -> bool {
        self.active.get(id).is_some_and(Session::protected)
    }

    pub fn document_info(&self, id: &str) -> Result<Value, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        session.document_info()
    }

    pub fn render(
        &mut self,
        id: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<BinaryResult, ErrorBody> {
        if !self.active.contains_key(id) {
            return Err(self.missing(id));
        }
        let session = self
            .active
            .get_mut(id)
            .ok_or_else(|| ErrorBody::new(INTERNAL, "The session disappeared."))?;
        session.render(params, control)
    }

    pub fn close(&mut self, id: &str, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        let disposition = params
            .get("disposition")
            .and_then(Value::as_str)
            .unwrap_or("require_clean");
        if !["require_clean", "discard", "backup"].contains(&disposition) {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "Unknown close disposition.",
            ));
        }
        if self.closed.contains(id) {
            return Ok(json!({"ok": true, "closed": true, "already": true}));
        }
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        if disposition == "backup" {
            let receipt = params.get("backup_receipt").ok_or_else(|| {
                crate::backup::refused("unknown_receipt", "A backup receipt is required.")
            })?;
            let bid = receipt["backup_id"].as_str().unwrap_or("");
            let entry = self
                .backups
                .get(bid)
                .filter(|e| !e.deleted && e.receipt.as_ref() == Some(receipt))
                .ok_or_else(|| {
                    crate::backup::refused(
                        "unknown_receipt",
                        "The backup receipt was not issued by this editor.",
                    )
                })?;
            if receipt["session_id"] != id {
                return Err(crate::backup::refused(
                    "foreign_receipt",
                    "The backup belongs to another session.",
                ));
            }
            if receipt["state_id"] != session.rev.state().state_id {
                return Err(crate::backup::refused(
                    "backup_stale",
                    "The backup does not contain this session's newest state.",
                ));
            }
            let loaded = crate::backup::load(&entry.path)?;
            if loaded.body["cursor"]["current"] != receipt["state_id"]
                || crate::backup::hash(&loaded.current) != receipt["digest"]
            {
                return Err(crate::backup::refused(
                    "backup_missing",
                    "The backup receipt no longer matches complete storage.",
                ));
            }
        }
        if disposition == "require_clean" && session.rev.dirty() {
            return Err(ErrorBody::new(
                REFUSED,
                "This document has changes that are not saved. Export and mark it saved, or close it with `discard`.",
            )
            .reason("dirty"));
        }
        self.active
            .get_mut(id)
            .ok_or_else(|| ErrorBody::new(INTERNAL, "The session disappeared."))?
            .discard_recovery()?;
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        session.work.clean().map_err(|_| {
            ErrorBody::new(
                INTERNAL,
                "The private working copy could not be removed; session remains open.",
            )
        })?;
        if let Some(gone) = self.active.remove(id) {
            gone.searches.release();
        }
        self.search_registry
            .drafts
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The draft registry failed."))?
            .remove(id);
        self.search_registry
            .registry
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The search registry failed."))?
            .remove(id);
        self.closed.insert(id.to_owned());
        Ok(json!({"ok": true, "closed": true, "already": false}))
    }

    fn live(&mut self, id: &str) -> Result<&mut Session, ErrorBody> {
        if !self.active.contains_key(id) {
            return Err(self.missing(id));
        }
        self.active
            .get_mut(id)
            .ok_or_else(|| ErrorBody::new(INTERNAL, "The session disappeared."))
    }

    /// One publication: emitted once, after the publication point, before the response.
    fn published(&mut self, id: &str, cause: &str, published: &Published) {
        let Some(session) = self.active.get_mut(id) else {
            return;
        };
        session.note_recovery(cause);
        self.service_seq += 1;
        self.events.push(
            json!({"session_id": id, "cause": cause, "state": session.state(),
            "pages": published.record.pages, "change_id": published.record.change_id,
            "service_seq": self.service_seq}),
        );
    }

    pub fn take_events(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.events)
    }

    /// `apply_edit`: the revision is checked on the lane immediately before the edit runs.
    /// No user edit kind is implemented by this build; each refuses after that check.
    pub fn apply_edit(
        &mut self,
        id: &str,
        expected_revision: Option<u64>,
        request_id: Option<u64>,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        session.rev.check_revision(expected_revision)?;
        let command = params
            .get("command")
            .and_then(Value::as_object)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "command must be an object."))?;
        let kind = command.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind == "text.reflow" {
            let page = command
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|p| *p < session.page_count)
                .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
            session.rev.versions().require(
                command.get("geo").and_then(Value::as_str),
                &session.geo(page),
            )?;
            let (mutation, ..) = session.paragraph_edit(page, command, None, control)?;
            let (response, published) = session.run(&*mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if kind == crate::page_objects::KIND {
            let page = command.get("page").and_then(Value::as_u64).and_then(|v|usize::try_from(v).ok()).filter(|p|*p<session.page_count).ok_or_else(||ErrorBody::new(NOT_FOUND,"No such page."))?;
            let geo=session.geo(page);
            session.rev.versions().require(command.get("geo").and_then(Value::as_str),&geo)?;
            let mutation=crate::page_objects::Edit::new(page,command);
            let resizes=matches!(command.get("action").and_then(Value::as_str),Some("transform"|"crop"|"delete"));
            if command.get("action").and_then(Value::as_str)==Some("select") { return mutation.probe(session.rev.document(),control); }
            // What is below the object keeps its distance to it, where the user wants that.
            let mutation:Box<dyn crate::transaction::Mutation>=if resizes&&command.get("move_below").and_then(Value::as_bool)==Some(true){Box::new(crate::below::object::Following::new(mutation))}else{Box::new(mutation)};
            if command.get("prepare").and_then(Value::as_bool)==Some(true) {
                if let Some(token)=command.get("supersedes").and_then(Value::as_str) { session.rev.cancel(token); }
                let snapshot=session.rev.prepare_snapshot(mutation,Some(page),control)?.ok_or_else(||ErrorBody::new(REFUSED,"No object changed.").reason("object_no_change"))?;
                // The candidate's own rendering of everything the change touches.
                let preview=object_preview(&snapshot,page,command.get("dpi").and_then(Value::as_u64),control);
                if preview.is_err() { session.rev.cancel(&snapshot.token); }
                return Ok(json!({"ok":true,"revision":session.rev.revision(),"token":snapshot.token,"geo":geo,"rect":snapshot.fields.get("rect"),"moved_below":snapshot.fields.get("moved_below"),"below_blocked":snapshot.fields.get("below_blocked"),"preview":preview?}));
            }
            let (response,published)=session.run(&*mutation,control,request_id)?;
            if let Some(published)=published{self.published(id,"edit",&published);}
            return Ok(response);
        }
        if crate::insert_text::KINDS.contains(&kind) {
            let page = command
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|p| *p < session.page_count)
                .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
            session.rev.versions().require(
                command.get("geo").and_then(Value::as_str),
                &session.geo(page),
            )?;
            // Into a form's own copy only where the chosen font exists nowhere else; otherwise on the page.
            let mutation: Box<dyn crate::transaction::Mutation> =
                match crate::form_scope::insert(session.rev.document(), command, control)? {
                    Some(scoped) => scoped,
                    None => Box::new(crate::insert_text::InsertText::parse(session.rev.document(), command)?),
                };
            let (response, published) = session.run(&*mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if crate::text_edit::KINDS.contains(&kind) {
            let page = command
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n < session.page_count)
                .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
            session.rev.versions().require(
                command.get("geo").and_then(Value::as_str),
                &session.geo(page),
            )?;
            let layer = crate::render::extract_text(
                session.rev.document(),
                &mut session.renderer,
                page,
                control,
            )?;
            let mutation =
                crate::form_scope::text_mutation(session.rev.document(), command, &layer, control)?;
            let (response, published) = session.run(&*mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if crate::formula::KINDS.contains(&kind) {
            session.rev.versions().require(
                command.get("doc").and_then(Value::as_str),
                session.rev.versions().doc(),
            )?;
            let mutation = crate::formula::FormulaMutation::parse(session.rev.document(), command)?;
            let (mut response, published) = session.run(&mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            if response.get("reason").is_none() {
                response["reason"] = json!("Formula saved.")
            }
            return Ok(response);
        }
        if crate::privacy::KINDS.contains(&kind) {
            session.rev.versions().require(command.get("doc").and_then(Value::as_str), session.rev.versions().doc())?;
            session.rev.versions().require(command.get("layout").and_then(Value::as_str), &session.rev.versions().layout_token())?;
            let mutation=crate::privacy::PrivacyMutation::parse(session.rev.document(),command)?;
            let (response,published)=session.run(&mutation,control,request_id)?;
            if let Some(published)=published {self.published(id,"edit",&published);}
            return Ok(response);
        }
        if crate::page_marks::KINDS.contains(&kind) {
            session.rev.versions().require(command.get("doc").and_then(Value::as_str), session.rev.versions().doc())?;
            session.rev.versions().require(command.get("layout").and_then(Value::as_str), &session.rev.versions().layout_token())?;
            let mutation=crate::page_marks::MarkMutation::parse(command,session.page_count)?;
            let (response,published)=session.run(&mutation,control,request_id)?;
            if let Some(published)=published {self.published(id,"edit",&published);}
            return Ok(response);
        }
        if crate::links::KINDS.contains(&kind) {
            session.rev.versions().require(command.get("doc").and_then(Value::as_str), session.rev.versions().doc())?;
            session.rev.versions().require(command.get("layout").and_then(Value::as_str), &session.rev.versions().layout_token())?;
            let mutation = crate::links::LinkMutation::parse(session.rev.document(), command)?;
            let (response, published) = session.run(&mutation, control, request_id)?;
            if let Some(published) = published { self.published(id, "edit", &published); }
            return Ok(response);
        }
        if crate::layers::KINDS.contains(&kind) || crate::structure::KINDS.contains(&kind) {
            session.rev.versions().require(command.get("doc").and_then(Value::as_str), session.rev.versions().doc())?;
            session.rev.versions().require(command.get("layout").and_then(Value::as_str), &session.rev.versions().layout_token())?;
            let mutation: Box<dyn crate::transaction::Mutation> = match kind {
                "layer.set" => Box::new(crate::layers::LayerSet::parse(command)?),
                "tag.update" => Box::new(crate::structure::Update::parse(command)?),
                "tag.move" => Box::new(crate::structure::Move::parse(command)?),
                _ => Box::new(crate::below::tagging::Tag::parse(command)?),
            };
            let (response, published) = session.run(&*mutation, control, request_id)?;
            if let Some(published) = published { self.published(id, "edit", &published); }
            return Ok(response);
        }
        if crate::forms::KINDS.contains(&kind) {
            session.rev.versions().require(
                command.get("doc").and_then(Value::as_str),
                session.rev.versions().doc(),
            )?;
            session.rev.versions().require(
                command.get("layout").and_then(Value::as_str),
                &session.rev.versions().layout_token(),
            )?;
            let mutation = crate::forms::parse(session.rev.document(), command)?;
            let (response, published) = session.run(&*mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if crate::bookmarks::KINDS.contains(&kind) {
            session.rev.versions().require(
                command.get("doc").and_then(Value::as_str),
                session.rev.versions().doc(),
            )?;
            session.rev.versions().require(
                command.get("layout").and_then(Value::as_str),
                &session.rev.versions().layout_token(),
            )?;
            let mutation = crate::bookmarks::BookmarkMutation::parse(command, session.page_count)?;
            let (response, published) = session.run(&mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if crate::pages::KINDS.contains(&kind) {
            let mutation = crate::pages::PageMutation::parse(command, session.page_count)?;
            session.rev.versions().require(
                command.get("layout").and_then(Value::as_str),
                &session.rev.versions().layout_token(),
            )?;
            let (mut response, published) = session.run(&mutation, control, request_id)?;
            response["pages"] = json!(session.page_count);
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        if crate::annotations::KINDS.contains(&kind) {
            if matches!(
                kind,
                "annot.update"
                    | "annot.delete"
                    | "annot.note"
                    | "annot.draw"
                    | "annot.move"
                    | "annot.resize"
                    | "annot.style"
                    | "annot.reply"
                    | "annot.review"
            ) {
                session.rev.versions().require(
                    command.get("doc").and_then(Value::as_str),
                    session.rev.versions().doc(),
                )?;
            }
            let layer = if matches!(kind, "annot.mark" | "annot.note" | "annot.draw") {
                let page = command
                    .get("page")
                    .and_then(Value::as_u64)
                    .and_then(|p| usize::try_from(p).ok())
                    .filter(|p| *p < session.page_count)
                    .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
                session.rev.versions().require(
                    command.get("geo").and_then(Value::as_str),
                    &session.geo(page),
                )?;
                if kind == "annot.note" && command.get("rects").is_some_and(|v| !v.is_null()) {
                    Some(crate::render::extract_text(
                        session.rev.document(),
                        &mut session.renderer,
                        page,
                        control,
                    )?)
                } else {
                    None
                }
            } else {
                None
            };
            let mutation = crate::annotations::AnnotationMutation::parse(
                session.rev.document(),
                command,
                layer.as_deref(),
            )?;
            let (mut response, published) = session.run(&mutation, control, request_id)?;
            if response.get("reason").is_none() {
                response["reason"] = json!("Comment saved.")
            }
            if let Some(published) = published {
                self.published(id, "edit", &published)
            }
            return Ok(response);
        }
        #[cfg(any(test, feature = "test-mutations"))]
        if kind == crate::test_mutation::KIND {
            let mutation = crate::test_mutation::TestMutation::parse(command, session.page_count)?;
            if command.get("prepare") == Some(&Value::Bool(true)) {
                let page = mutation.page;
                return session.prepare(Box::new(mutation), page, control);
            }
            let (response, published) = session.run(&mutation, control, request_id)?;
            if let Some(published) = published {
                self.published(id, "edit", &published);
            }
            return Ok(response);
        }
        let _ = (request_id, control);
        Err(dfv_pdf_protocol::not_implemented("apply_edit").detail("kind", json!(kind)))
    }

    /// `commit_edit`: publish exactly what a held preparation verified, or refuse without
    /// Prepare a supported paragraph on verified bytes without publishing it.
    pub fn prepare_edit(
        &mut self,
        id: &str,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        if session.recovery_failed {
            return Err(ErrorBody::new(
                REFUSED,
                "Recovery storage failed; back up before preparing edits.",
            )
            .reason("recovery_failed"));
        }
        let page = params
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n < session.page_count)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let geo = session.geo(page);
        session
            .rev
            .versions()
            .require(params.get("geo").and_then(Value::as_str), &geo)?;
        if params
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m != "text")
            || params
                .get("display_align")
                .and_then(Value::as_str)
                .is_some_and(|a| a != "left")
        {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "This native preparation profile supports left-aligned plain text only.",
            )
            .reason("paragraph_source_unsupported"));
        }
        let editor = crate::preparation::editor(params)?;
        if let Some((editor, generation)) = editor
            && !session
                .drafts
                .lock()
                .map_err(|_| ErrorBody::new(INTERNAL, "The draft gate failed."))?
                .admit(editor, generation)
        {
            return Err(crate::preparation::superseded());
        }
        let mut command = params.clone();
        if let Some(block) = params
            .get("block")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let [x, y] = crate::reflow::prepare_point(session.rev.document(), page, block)?;
            command.insert("x".into(), json!(x));
            command.insert("y".into(), json!(y));
        }
        if let Some(token) = params.get("supersedes").and_then(Value::as_str) {
            session.rev.cancel(token);
        }
        session.prepared_ui.retain(|p| {
            if p.control.as_ref().is_some_and(|c| c.check().is_err()) {
                session.rev.cancel(&p.token);
            }
            session.rev.prepared_page(&p.token).is_some()
        });
        let x = command
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a point or a valid block id."))?;
        let y = command
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a point or a valid block id."))?;
        let (mutation, old, old_box) = session.paragraph_edit(page, &command, Some([x, y]), control)?;
        let key = params
            .get("block")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("{page}/{:x}/{:x}", x.to_bits(), y.to_bits()),
                |b| format!("{page}/{b}"),
            );
        let snapshot = match session
            .rev
            .prepare_snapshot(mutation, Some(page), control)
        {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Err(ErrorBody::new(
                    REFUSED,
                    "The unchanged paragraph could not be prepared.",
                )
                .reason("preparation_empty"));
            }
            Err(mut error) => {
                if error.reason == "paragraph_growth_required" {
                    error.reason = "growth_needs_permission".into();
                }
                return Err(error);
            }
        };
        let token = snapshot.token.clone();
        let built = (|| {
            if !session
                .drafts
                .lock()
                .map_err(|_| ErrorBody::new(INTERNAL, "The draft gate failed."))?
                .current(editor)
            {
                return Err(crate::preparation::superseded());
            }
            // The candidate's bytes are let go when this request ends; only what is held is budgeted below.
            if snapshot.bytes.len() > crate::preparation::MAX_CANDIDATE {
                return Err(ErrorBody::new(
                    dfv_pdf_protocol::errors::RESOURCE_LIMIT,
                    "The prepared candidate is larger than the largest document that can be edited.",
                )
                .reason("preparation_limit"));
            }
            let document = Document::open(Arc::clone(&snapshot.bytes)).map_err(|_| {
                ErrorBody::new(INTERNAL, "The prepared candidate could not be reopened.")
            })?;
            let block = snapshot.fields.get("block_id").and_then(Value::as_str);
            // A paragraph rewritten row by row keeps no source record; it describes itself.
            let flow = snapshot.fields.get("flow").cloned();
            let read = match (block, &flow) {
                (Some(block), _) => crate::reflow::read(&document, page, block, &geo)?,
                (None, Some(flow)) => flow.clone(),
                (None, None) => {
                    return Err(ErrorBody::new(
                        INTERNAL,
                        "The prepared paragraph has no source identity.",
                    ));
                }
            };
            if read["valid"] != true {
                return Err(ErrorBody::new(
                    INTERNAL,
                    "The prepared source record is invalid.",
                ));
            }
            let bbox = read["box"]
                .as_array()
                .filter(|a| a.len() == 4)
                .ok_or_else(|| ErrorBody::new(INTERNAL, "The prepared paragraph has no bounds."))?;
            let mut region = old_box;
            for i in 0..4 {
                let n = bbox[i].as_f64().ok_or_else(|| {
                    ErrorBody::new(INTERNAL, "The prepared paragraph has invalid bounds.")
                })?;
                region[i] = if i < 2 {
                    region[i].min(n) - 3.
                } else {
                    region[i].max(n) + 3.
                };
            }
            // Any displaced objects must appear in the preview alongside the paragraph.
            let moved = snapshot.fields.get("moved_below");
            if let Some(bounds) = moved.and_then(|m| m["box"].as_array()).filter(|a| a.len() == 4) {
                for i in 0..4 {
                    let n = bounds[i].as_f64().ok_or_else(|| ErrorBody::new(INTERNAL, "The moved content has invalid bounds."))?;
                    region[i] = if i < 2 { region[i].min(n - 3.) } else { region[i].max(n + 3.) };
                }
            }
            let preview = crate::render::preparation_preview(
                &document,
                page,
                region,
                params.get("dpi").and_then(Value::as_u64).unwrap_or(144),
                control,
            )?;
            // One image for every other page the paragraph changes.
            let mut previews = vec![];
            for other in snapshot.fields.get("continued_pages").and_then(Value::as_array).into_iter().flatten() {
                let Some(index) = other["page"].as_u64().map(|p| p as usize).filter(|p| *p != page) else { continue };
                let mut area = [0.; 4];
                for (i, v) in area.iter_mut().enumerate() {
                    *v = other["box"][i].as_f64().ok_or_else(|| ErrorBody::new(INTERNAL, "A continued page has no bounds."))? + if i < 2 { -3. } else { 3. };
                }
                let shot = crate::render::preparation_preview(&document, index, area, params.get("dpi").and_then(Value::as_u64).unwrap_or(144), control)?;
                previews.push(json!({"page": index, "preview": shot, "added": other["added"] == json!(true)}));
            }
            let mut layout = read["layout"].clone();
            layout["box"] = read["box"].clone();
            layout["leading"] = old["leading"].clone();
            layout["min_width"] = layout["size"].clone();
            let p = pdfcraft_model::pages(&document);
            let (width, _) = p[page].display_size(&document);
            layout["max_width"] = json!(width - bbox[0].as_f64().unwrap());
            if flow.as_ref().is_some_and(|f| f["block"] != true) {
                // Its column is fixed.
                (layout["min_width"], layout["max_width"]) =
                    (layout["width"].clone(), layout["width"].clone());
            }
            layout["was"] = old["lines"].clone();
            let charge = serde_json::to_vec(&(&preview, &previews))
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot account for preview bytes."))?
                .len();
            if charge > crate::preparation::MAX_BYTES {
                return Err(ErrorBody::new(
                    dfv_pdf_protocol::errors::RESOURCE_LIMIT,
                    "The candidate and preview exceed the preparation byte budget.",
                )
                .reason("preparation_limit"));
            }
            if !session
                .drafts
                .lock()
                .map_err(|_| ErrorBody::new(INTERNAL, "The draft gate failed."))?
                .current(editor)
            {
                return Err(crate::preparation::superseded());
            }
            if let Some(control) = control {
                control.check()?;
            }
            session.prepared_ui.retain(|held| {
                let replaced = held.page == page && held.key == key
                    || editor.is_some_and(|(e, _)| held.editor.as_deref() == Some(e));
                if replaced {
                    session.rev.cancel(&held.token);
                }
                !replaced
            });
            while session.prepared_ui.len() >= crate::transaction::MAX_PREPARED
                || session.prepared_ui.iter().map(|p| p.bytes).sum::<usize>()
                    > crate::preparation::MAX_BYTES - charge
            {
                if let Some(held) = session.prepared_ui.pop_front() {
                    session.rev.cancel(&held.token);
                } else {
                    break;
                }
            }
            let fallback = snapshot
                .fields
                .get("fallback")
                .cloned()
                .unwrap_or(Value::Null);
            session.prepared_ui.push_back(crate::preparation::Held {
                token: token.clone(),
                editor: editor.map(|(e, _)| e.to_owned()),
                page,
                key,
                bytes: charge,
                fallback_id: fallback["id"].as_str().map(str::to_owned),
                control: control.cloned(),
            });
            Ok(
                json!({"ok":true,"token":token,"revision":session.rev.revision(),"geo":geo,"block":block,"mode":"text","generation":editor.map(|(_,g)|g),"reason":snapshot.fields.get("reason"),"info":if moved.is_some() { "Preview includes content moved below the paragraph." } else { "Prepared in the source paragraph's verified native layout." },"moved_below":moved,"fitted":snapshot.fields.get("fitted"),"lines":read["lines"],"was":old["lines"],"layout":layout,"fonts":[],"warnings":[],"fallback":fallback,"preview":preview,"previews":previews,"prepared":{"count":session.prepared_ui.len(),"bytes":session.prepared_ui.iter().map(|p|p.bytes).sum::<usize>(),"max_count":crate::transaction::MAX_PREPARED,"max_bytes":crate::preparation::MAX_BYTES}}),
            )
        })();
        if built.is_err() {
            session.rev.cancel(&token);
        }
        built
    }

    /// writing when the document changed since or the preparation is gone.
    pub fn commit_edit(
        &mut self,
        id: &str,
        expected_revision: Option<u64>,
        request_id: Option<u64>,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        session.rev.check_revision(expected_revision)?;
        let token = params.get("token").and_then(Value::as_str).unwrap_or("");
        let page = session
            .rev
            .prepared_page(token)
            .ok_or_else(preparation_gone)?;
        if let Some(page) = page {
            let current = session.geo(page);
            if let Err(error) = session
                .rev
                .versions()
                .require(params.get("geo").and_then(Value::as_str), &current)
            {
                session.rev.retire(token, TokenFate::Cancelled);
                return Err(error);
            }
        }
        if session
            .prepared_ui
            .iter()
            .find(|p| p.token == token)
            .is_some_and(|p| p.control.as_ref().is_some_and(|c| c.check().is_err()))
        {
            session.rev.cancel(token);
            session.prepared_ui.retain(|p| p.token != token);
            return Err(preparation_gone());
        }
        if let Some(required) = session
            .prepared_ui
            .iter()
            .find(|p| p.token == token)
            .and_then(|p| p.fallback_id.as_deref())
            && params.get("accept_fallback").and_then(Value::as_str) != Some(required)
        {
            return Err(ErrorBody::new(
                REFUSED,
                "Accept the exact font offer shown by this preview before saving.",
            )
            .reason("fallback_not_accepted")
            .detail("fallback", json!({"id":required})));
        }
        session.prepared_ui.retain(|p| p.token != token);
        let (mutation, digest) = session.rev.take_prepared(token)?;
        let candidate = match session.rev.stage(mutation.as_ref(), control) {
            Ok(Some(candidate)) if candidate.digest() == digest => candidate,
            Ok(_) => {
                session.rev.retire(token, TokenFate::Failed);
                return Err(crate::verify::failure(
                    "prepared_identity",
                    "The revision prepared under this token could not be reproduced.",
                ));
            }
            Err(error) => {
                session.rev.retire(token, TokenFate::Failed);
                return Err(error);
            }
        };
        let published = match session.commit_candidate(
            candidate,
            control,
            request_id,
            Some(token.to_owned()),
        ) {
            Ok(published) => published,
            Err(error) => {
                let fate = if error.code == dfv_pdf_protocol::errors::CANCELLED {
                    TokenFate::Cancelled
                } else {
                    TokenFate::Failed
                };
                session.rev.retire(token, fate);
                return Err(error);
            }
        };
        let response = published.response.clone();
        self.published(id, "edit", &published);
        Ok(response)
    }

    pub fn restore_history(
        &mut self,
        id: &str,
        method: &str,
        expected_revision: Option<u64>,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        session.rev.check_revision(expected_revision)?;
        let direction = match method {
            "undo" => crate::history::Direction::Undo,
            "redo" => crate::history::Direction::Redo,
            _ => crate::history::Direction::Revert,
        };
        if session.recovery_failed {
            return Err(
                ErrorBody::new(REFUSED, "Recovery storage failed.").reason("recovery_failed")
            );
        }
        let work = &session.work;
        let change_id = session.rev.restore(
            direction,
            params.get("change_id").and_then(Value::as_str),
            &mut |bytes| work.publish(bytes),
            control,
        )?;
        session.renderer = None;
        session.prepared_ui.clear();
        session.page_count = pdfcraft_model::pages(session.rev.document()).len();
        session.searches.advance(session.rev.revision());
        session.note_recovery(method);
        let state = session.state();
        let pages: Vec<_> = (0..session.page_count).collect();
        self.service_seq += 1;
        self.events.push(json!({"session_id":id,"cause":if method=="revert_to_saved"{"revert"}else{method},"state":state,"pages":pages,"change_id":change_id,"service_seq":self.service_seq}));
        Ok(json!({"ok":true,"revision":state["revision"],"change_id":change_id,"state":state}))
    }

    /// Copy the verified revision without changing the saved checkpoint. The
    /// receipt is allocated before publication and registered only after a
    /// bounded independent readback confirms the destination.
    pub fn export_verified(
        &mut self,
        id: &str,
        expected_revision: Option<u64>,
        params: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        // Resolve membership before gathering identities; closed/unknown sessions
        // must retain the standard error semantics.
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        session.rev.check_revision(expected_revision)?;
        let compact = match params.get("compact") {
            None | Some(Value::Bool(false)) => false,
            Some(Value::Bool(true)) => true,
            _ => {
                return Err(ErrorBody::new(
                    INVALID_ARGUMENT,
                    "The compact option must be a boolean.",
                )
                .reason("compact_argument"));
            }
        };
        let requested = match params.get("destination") {
            None | Some(Value::Null) => None,
            Some(Value::String(value)) => Some(value.as_str()),
            _ => {
                return Err(ErrorBody::new(
                    INVALID_ARGUMENT,
                    "The export destination must be a path.",
                ));
            }
        };
        let default_compact = compact.then(|| {
            let mut name = std::ffi::OsString::from("smaller_");
            name.push(session.source_path.file_name().unwrap_or_default());
            if session.source_path.extension().is_none() {
                name.push(".pdf");
            }
            session.source_path.with_file_name(name)
        });
        let requested = if compact && requested.is_none_or(|s| s.trim().is_empty()) {
            default_compact.as_ref().and_then(|p| p.to_str())
        } else {
            requested
        };
        let target = crate::export::destination(&session.source_path, requested)?;
        let protection = crate::export::Protection {
            paths: self
                .active
                .values()
                .flat_map(|s| [s.source_path.clone(), s.work.dir.clone()])
                .chain(self.export_protected_paths())
                .chain(recovery_root())
                .collect(),
            identities: self
                .active
                .values()
                .filter_map(|s| s.source_file_identity.clone())
                .collect(),
        };
        let verified = session.rev.state();
        let (length, digest) = session.rev.retained_state(&verified.state_id)?;
        if length != verified.bytes().len() || digest != verified.digest {
            return Err(ErrorBody::new(
                dfv_pdf_protocol::errors::INTEGRITY_FAILED,
                "The verified bytes do not match their history state; no export was written.",
            )
            .reason("state_mismatch"));
        }
        crate::export::verify_file(&session.work.file, length, &digest)?;
        // The receipt names the verified history state; a smaller copy is an equivalent
        // rewrite of it (compact::smaller refuses otherwise), so mark_saved accepts both.
        let mut receipt = json!({"receipt_id":format!("er_{}",token()?),"session_id":id,"state_id":verified.state_id,"destination":target,"digest":digest,"length":length});
        let (mut result, published) = if compact {
            protection.check(&target)?;
            let bytes = crate::compact::smaller(&verified.document, control)?;
            let file_digest = crate::verify::digest(&bytes);
            let published =
                crate::export::publish(&target, &bytes, &file_digest, &protection, control)?;
            receipt["compact"] = json!(true);
            receipt["file_digest"] = json!(file_digest);
            receipt["file_length"] = json!(bytes.len());
            (
                json!({"ok":true,"path":target,"ops":session.rev.commits(),"compact":true,"length":bytes.len(),"verified_length":length,"source_bytes":session.bytes,"receipt":receipt}),
                published,
            )
        } else {
            let published =
                crate::export::publish(&target, verified.bytes(), &digest, &protection, control)?;
            (
                json!({"ok":true,"path":target,"ops":session.rev.commits(),"length":length,"receipt":receipt}),
                published,
            )
        };
        if let Some(note) = published.note {
            result["note"] = json!(note);
        }
        // The native lane keeps the session alive and fixed throughout export.
        if let Some(session) = self.active.get_mut(id) {
            session.receipts.push_back(receipt);
            while session.receipts.len() > 64 {
                session.receipts.pop_front();
            }
        }
        Ok(result)
    }

    /// The verified exporter calls this only after publication. This method
    /// independently reads the destination before authenticating its receipt.
    /// It does not export files and is deliberately absent from the wire API.
    pub fn register_verified_export(
        &mut self,
        id: &str,
        destination: &str,
        state_id: &str,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        let (length, hash) = session.rev.retained_state(state_id)?;
        let path = Path::new(destination);
        if !path.is_absolute() {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "An export destination must be absolute.",
            ));
        }
        let mut open = OpenOptions::new();
        open.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.custom_flags(libc::O_NONBLOCK);
        }
        let mut file = open.open(path).map_err(io_error)?;
        let metadata = file.metadata().map_err(io_error)?;
        if !metadata.is_file() || metadata.len() != length as u64 {
            return Err(ErrorBody::new(
                REFUSED,
                "The destination does not contain the verified state.",
            )
            .reason("export_mismatch"));
        }
        let mut hasher = Sha256::new();
        let mut total = 0usize;
        let mut buffer = [0u8; 65536];
        loop {
            let n = file.read(&mut buffer).map_err(io_error)?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n);
            if total > length {
                return Err(ErrorBody::new(
                    REFUSED,
                    "The destination changed during verification.",
                )
                .reason("export_mismatch"));
            }
            hasher.update(&buffer[..n]);
        }
        let actual: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let after = file.metadata().map_err(io_error)?;
        let named = fs::metadata(path).map_err(io_error)?;
        #[cfg(unix)]
        let same_identity = {
            use std::os::unix::fs::MetadataExt;
            after.dev() == named.dev() && after.ino() == named.ino()
        };
        #[cfg(not(unix))]
        let same_identity =
            after.len() == named.len() && after.modified().ok() == named.modified().ok();
        if total != length
            || actual != hash
            || !same_identity
            || metadata.len() != after.len()
            || metadata.modified().ok() != after.modified().ok()
        {
            return Err(ErrorBody::new(
                REFUSED,
                "The destination does not contain the verified state.",
            )
            .reason("export_mismatch"));
        }
        let receipt = json!({"receipt_id":format!("er_{}",token()?),"session_id":id,"state_id":state_id,"destination":destination,"digest":hash,"length":length});
        session.receipts.push_back(receipt.clone());
        while session.receipts.len() > 64 {
            session.receipts.pop_front();
        }
        Ok(receipt)
    }

    pub fn mark_saved(
        &mut self,
        id: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        let receipt = params
            .get("receipt")
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "An export receipt is required."))?;
        if !session.receipts.iter().any(|known| known == receipt) {
            return Err(ErrorBody::new(
                REFUSED,
                "That is not an export receipt this session issued.",
            )
            .reason("unknown_receipt"));
        }
        let state_id = receipt["state_id"]
            .as_str()
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Invalid receipt state."))?;
        let length = receipt["length"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Invalid receipt length."))?;
        let hash = receipt["digest"]
            .as_str()
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Invalid receipt digest."))?;
        session.rev.mark_saved(state_id, length, hash)?;
        session.note_recovery("saved");
        let state = session.state();
        self.service_seq += 1;
        self.events.push(json!({"session_id":id,"cause":"saved","state":state,"pages":[],"change_id":null,"service_seq":self.service_seq}));
        Ok(state)
    }

    /// `cancel_edit`: let a held preparation go.
    pub fn cancel_edit(
        &mut self,
        id: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        let token = params.get("token").and_then(Value::as_str).unwrap_or("");
        let editor = params
            .get("editor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(editor) = editor {
            session
                .drafts
                .lock()
                .map_err(|_| ErrorBody::new(INTERNAL, "The draft gate failed."))?
                .close(editor)?;
        }
        let mut cancelled = !token.is_empty() && session.rev.cancel(token);
        session.prepared_ui.retain(|held| {
            let drop =
                held.token == token || editor.is_some_and(|e| held.editor.as_deref() == Some(e));
            if drop {
                cancelled |= session.rev.cancel(&held.token);
            }
            !drop
        });
        Ok(json!({"ok": true, "cancelled": cancelled}))
    }

    /// What became of a request, change or preparation in one open session.
    pub fn outcome(&self, id: &str, key: OutcomeKey<'_>) -> Result<CommitOutcome, ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        Ok(session.rev.outcome(key))
    }

    /// The private working copy's bytes and the last verified state's bytes (tests/recovery).
    pub fn export_protected_paths(&self) -> Vec<PathBuf> {
        self.backups
            .values()
            .filter(|e| !e.deleted)
            .map(|e| e.path.clone())
            .chain(
                self.active
                    .values()
                    .filter_map(|s| s.recovery_record.clone()),
            )
            .collect()
    }

    pub fn create_backup(
        &mut self,
        id: &str,
        revision: Option<u64>,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let session = self.live(id)?;
        session.rev.check_revision(revision)?;
        let given = params
            .get("destination")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let root = if given.is_empty() {
            std::env::temp_dir().join("pdfstudio_backups")
        } else {
            let p = PathBuf::from(given);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().map_err(io_error)?.join(p)
            }
        };
        if root.starts_with(&session.work.dir) || root == session.source_path {
            return Err(crate::backup::refused(
                "bad_destination",
                "A backup must be outside its source and private working directory.",
            ));
        }
        let snapshot = session.rev.backup_snapshot()?;
        let mut body = crate::backup::manifest(
            &snapshot,
            session.source_identity.clone(),
            id,
            session.rev.revision(),
            false,
            "backup",
        );
        body["settings"] = session.backup_settings.clone();
        let path = crate::backup::write(&root, &body, &snapshot, false)?;
        let current = body["states"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["state_id"] == body["cursor"]["current"])
            .unwrap();
        let receipt = json!({"backup_id":body["backup_id"],"session_id":id,"state_id":body["cursor"]["current"],"path":path,"revision":session.rev.revision(),"digest":current["digest"],"length":current["length"]});
        let result = json!({"ok":true,"backup_id":body["backup_id"],"path":path,"state_id":body["cursor"]["current"],"dirty":body["dirty"],"states":snapshot.states.len(),"receipt":receipt});
        self.backups.insert(
            body["backup_id"].as_str().unwrap().to_owned(),
            BackupEntry {
                path,
                receipt: Some(receipt),
                deleted: false,
            },
        );
        Ok(result)
    }

    pub fn restore_backup(&mut self, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        if self.active.len() >= MAX_SESSIONS {
            return Err(
                ErrorBody::new(UNAVAILABLE, "The session limit has been reached.")
                    .reason("session_limit"),
            );
        }
        let path = params
            .get("backup_path")
            .and_then(Value::as_str)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a backup path."))?;
        let loaded = crate::backup::load(Path::new(path))?;
        let source = loaded.body["source"].clone();
        let held: u64 = self.active.values().map(|s| s.bytes).sum();
        let length = source["length"].as_u64().unwrap_or(u64::MAX);
        if length > MAX_SOURCE_BYTES.min(MAX_HELD_BYTES.saturating_sub(held)) {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "The restored source exceeds this build's source budget.",
            )
            .reason("source_limit"));
        }
        let document = Document::open(Arc::clone(&loaded.current)).map_err(|_| {
            crate::backup::refused("restore_refused", "Cannot reopen the current backup PDF.")
        })?;
        let work = WorkCopy::create(&loaded.current, loaded.body["dirty"] == false)?;
        let doc_id = token()?;
        let digest = crate::verify::digest(&loaded.current);
        let page_count = pdfcraft_model::pages(&document).len();
        let mut rev = Revisions::new(document, digest.clone(), doc_id.clone())?;
        rev.adopt_restored_history(loaded.history);
        if let Some(limit) = params
            .get("options")
            .and_then(|o| o.get("history_max_bytes"))
            .and_then(Value::as_u64)
        {
            rev.set_history_limit(limit);
        }
        let mut session = Session {
            rev,
            source_path: PathBuf::from(source["path"].as_str().unwrap()),
            renderer: None,
            work,
            id: format!("s_{}", token()?),
            document_id: doc_id,
            source_name: source["name"]
                .as_str()
                .unwrap_or("Recovered.pdf")
                .to_owned(),
            digest,
            bytes: length,
            page_count,
            searches: crate::search::SearchJobs::default(),
            receipts: VecDeque::new(),
            source_file_identity: crate::export::FileIdentity::from_record(
                &source["file_identity"],
            )
            .or_else(|| {
                fs::metadata(source["path"].as_str().unwrap())
                    .ok()
                    .map(|m| crate::export::FileIdentity::of(&m))
            }),
            source_identity: source.clone(),
            backup_settings: loaded.body["settings"].clone(),
            recovery_record: None,
            recovery_failed: false,
            drafts: Arc::new(Mutex::new(crate::preparation::DraftGate::default())),
            prepared_ui: VecDeque::new(),
        };
        session.note_recovery("restore");
        let state = session.state();
        if serde_json::to_vec(&state)
            .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize restored state."))?
            .len()
            > dfv_pdf_protocol::worker::INLINE_RESULT_BYTES
        {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "The restored state exceeds the result budget.",
            )
            .reason("open_result_limit"));
        }
        self.search_registry
            .registry
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The search registry failed."))?
            .insert(session.id.clone(), session.searches.clone());
        self.backups.insert(
            loaded.body["backup_id"].as_str().unwrap().to_owned(),
            BackupEntry {
                path: loaded.path.clone(),
                receipt: None,
                deleted: false,
            },
        );
        self.search_registry
            .drafts
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "The draft registry failed."))?
            .insert(session.id.clone(), Arc::clone(&session.drafts));
        self.active.insert(session.id.clone(), session);
        Ok(
            json!({"ok":true,"session_id":state["session_id"],"backup_id":loaded.body["backup_id"],"kind":loaded.body["kind"],"source":crate::backup::source_status(&source),"reopened":loaded.body["states"].as_array().unwrap().len(),"state":state}),
        )
    }

    pub fn delete_backup(&mut self, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        let id = params
            .get("backup_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a backup id."))?;
        let entry = self.backups.get_mut(id).ok_or_else(|| {
            ErrorBody::new(
                NOT_FOUND,
                "No backup with that id was made, restored or listed by this editor.",
            )
            .reason("unknown_backup")
        })?;
        if entry.deleted {
            return Ok(json!({"ok":true,"deleted":false,"already":true}));
        }
        let deleted = if let Some(approved) = params.get("cleanup") {
            crate::backup::delete_obsolete(&entry.path, id, approved)?
        } else {
            crate::backup::delete(&entry.path, id)?
        };
        entry.deleted = true;
        // The confirmed size (re-checked against the files by `delete_obsolete`) is what was freed.
        let reclaimed = params.get("cleanup").filter(|_| deleted).map(|a| a["bytes"].clone());
        Ok(json!({"ok":true,"deleted":deleted,"already":!deleted,"bytes_reclaimed":reclaimed}))
    }

    pub fn list_recoveries(&mut self, params: &Map<String, Value>) -> Result<Value, ErrorBody> {
        let mut records = Vec::new();
        let sweep = params.get("sweep").and_then(Value::as_bool).unwrap_or(true);
        let mut swept = 0usize;
        let mut unsure = false;
        if let Some(root) = recovery_root()
            && let Ok(entries) = fs::read_dir(root)
        {
            for entry in entries.take(256).flatten() {
                let name = entry.file_name();
                let Some(pid) = crate::owner::recovery_owner(&name.to_string_lossy()) else {
                    continue;
                };
                match crate::owner::life(pid) {
                    crate::owner::Life::Dead => {}
                    crate::owner::Life::Unknown => {
                        unsure = true;
                        continue;
                    }
                    crate::owner::Life::Alive => continue,
                }
                let Ok((path, body)) = crate::backup::read_manifest(&entry.path()) else {
                    unsure = true;
                    continue;
                };
                if body["kind"] != "recovery" {
                    unsure = true;
                    continue;
                }
                if body["dirty"] != true {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs_f64();
                    if sweep
                        && body["created"]
                            .as_f64()
                            .is_some_and(|t| t >= 0.0 && now - t > 24.0 * 3600.0)
                        && crate::backup::load(&path).is_ok()
                        && crate::backup::delete(&path, body["backup_id"].as_str().unwrap_or(""))
                            .is_ok()
                    {
                        swept += 1;
                    }
                    continue;
                }
                let bytes = crate::backup::stored_bytes(&path, &body).ok();
                records.push(json!({"backup_id":body["backup_id"],"path":path,"source_name":body["source"]["name"],"source_path":body["source"]["path"],"created":body["created"],"bytes":bytes,"fingerprint":crate::backup::manifest_fingerprint(&body),"cause":body["cause"],"current_state_id":body["cursor"]["current"],"saved_state_id":body["cursor"]["saved"],"can_undo":!body["cursor"]["undo"].as_array().unwrap().is_empty(),"can_redo":!body["cursor"]["redo"].as_array().unwrap().is_empty()}));
                self.backups.insert(
                    body["backup_id"].as_str().unwrap().to_owned(),
                    BackupEntry {
                        path,
                        receipt: None,
                        deleted: false,
                    },
                );
            }
        }
        if sweep && !unsure {
            let mut roots: HashSet<PathBuf> = self
                .backups
                .values()
                .filter_map(|b| b.path.parent().map(Path::to_path_buf))
                .collect();
            roots.insert(std::env::temp_dir());
            if let Some(root) = recovery_root() {
                roots.insert(root);
            }
            for root in roots {
                swept += crate::backup::sweep_partials(&root);
            }
            swept += crate::owner::sweep_work(&std::env::temp_dir());
        }
        records.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(json!({"ok":true,"recoveries":records,"swept":swept}))
    }

    pub fn verified_bytes(&self, id: &str) -> Result<(Vec<u8>, Arc<Vec<u8>>), ErrorBody> {
        let session = self.active.get(id).ok_or_else(|| self.missing(id))?;
        let on_disk = fs::read(&session.work.file).map_err(io_error)?;
        Ok((on_disk, Arc::clone(session.rev.state().bytes())))
    }

    pub fn clear(&mut self) {
        for session in self.active.values_mut() {
            if session.rev.dirty() {
                session.note_recovery("shutdown");
            } else {
                let _ = session.discard_recovery();
            }
        }
        self.active.clear();
        if let Ok(mut drafts) = self.search_registry.drafts.lock() {
            drafts.clear();
        }
        if let Ok(mut registry) = self.search_registry.registry.lock() {
            registry.clear();
        }
    }
}

fn check_version(params: &Map<String, Value>, current: &str) -> Result<(), ErrorBody> {
    if params
        .get("version")
        .and_then(Value::as_str)
        .is_some_and(|version| !version.is_empty() && version != current)
    {
        return Err(ErrorBody::new(
            dfv_pdf_protocol::errors::VERSION_GONE,
            "The requested resource version is no longer current.",
        ));
    }
    Ok(())
}

//! Native PDF command adapters over the individually pinned pdfcraft crates.
//! Native lifecycle, rendering, page/comment edits and bounded verified history.
//! Export publication and restart recovery remain separate, unavailable capabilities.
#![forbid(unsafe_code)]

mod annotations;
mod backup;
mod below;
#[cfg(test)]
mod below_tests;
#[cfg(test)]
mod para_format_tests;
mod bookmarks;
mod forms;
mod layers;
mod line_breaks;
mod structure;
mod forms_author;
mod insert_text;
mod form_copy;
mod form_scope;
mod page_objects;
#[cfg(test)]
mod insert_text_tests;
#[cfg(test)]
mod logical_tests;
mod links;
mod local_fonts;
pub mod capabilities;
mod compact;
mod drawing;
mod export;
#[cfg(test)]
mod export_tests;
mod extend;
mod extend_tables;
mod fallback;
mod edit_metrics;
mod flow;
mod para_format;
mod fonts;
mod formula;
#[cfg(test)]
mod formula_tests;
#[cfg(test)]
mod note_tests;
#[cfg(test)]
mod reedit_tests;
mod glyph_repair;
mod history;
mod navigation;
mod outline;
mod overlay;
mod owner;
mod pages;
mod page_marks;
mod privacy;
mod partial;
mod subset_extend;
mod preparation;
mod reflow;
mod render;
mod search;
mod search_index;
mod session;
mod sim_style;
mod source_formula;
#[cfg(any(test, feature = "test-mutations"))]
mod test_mutation;
mod text;
mod text_edit;
pub mod transaction;
#[cfg(test)]
mod transaction_tests;
pub mod verify;

use dfv_pdf_protocol::errors::{ErrorBody, INTERNAL};
use dfv_pdf_protocol::{
    BinaryResult, Call, Engine, EngineResult, ExecutionControl, Outcome, not_implemented,
};
use serde_json::Value;

pub const PDFCRAFT_REV: &str = "50f261d70c8e199600a82dbaa6912c6fbc4b4612";

pub const fn available() -> bool {
    true
}

#[derive(Default)]
pub struct PdfcraftEngine {
    sessions: session::Sessions,
}

impl PdfcraftEngine {
    /// What became of a request, change or preparation of an open session, after a lost
    /// acknowledgement (bounded journal; `Unknown` once forgotten). Never replays anything.
    pub fn outcome(
        &self,
        session_id: &str,
        key: transaction::OutcomeKey<'_>,
    ) -> Result<transaction::CommitOutcome, ErrorBody> {
        self.sessions.outcome(session_id, key)
    }

    pub fn register_verified_export(
        &mut self,
        session_id: &str,
        destination: &str,
        state_id: &str,
    ) -> Result<Value, ErrorBody> {
        self.sessions
            .register_verified_export(session_id, destination, state_id)
    }

    pub fn protected_storage_paths(&self) -> Vec<std::path::PathBuf> {
        self.sessions.export_protected_paths()
    }

    /// The private working copy and the last verified state's bytes of an open session.
    pub fn verified_bytes(
        &self,
        session_id: &str,
    ) -> Result<(Vec<u8>, std::sync::Arc<Vec<u8>>), ErrorBody> {
        self.sessions.verified_bytes(session_id)
    }
}

impl Engine for PdfcraftEngine {
    fn concurrent_control(
        &self,
    ) -> Option<std::sync::Arc<dyn dfv_pdf_protocol::ConcurrentControl>> {
        Some(self.sessions.search_control())
    }
    fn has_background(&self) -> bool {
        self.sessions.has_background()
    }
    fn take_events(&mut self) -> Vec<Value> {
        self.sessions.take_events()
    }
    fn background_step(&mut self, control: &ExecutionControl) -> bool {
        self.sessions.background_step(control)
    }
    fn available(&self) -> bool {
        available()
    }
    fn capabilities(&self) -> Value {
        capabilities::capabilities()
    }
    fn call(&mut self, call: Call<'_>) -> Outcome {
        self.refuse_protected(&call)?;
        let value = match call.method {
            "create_backup" => self.sessions.create_backup(
                call.session_id.unwrap_or(""),
                call.expected_revision,
                call.params,
            ),
            "restore_backup" => self.sessions.restore_backup(call.params),
            "delete_backup" => self.sessions.delete_backup(call.params),
            "list_recoveries" => self.sessions.list_recoveries(call.params),
            "open_document" => self.sessions.open(call.params),
            "get_state" => self.sessions.state(call.session_id.unwrap_or("")),
            "get_document_info" => self.sessions.document_info(call.session_id.unwrap_or("")),
            "list_annotations" => {
                self.sessions
                    .annotations(call.session_id.unwrap_or(""), call.params, None)
            }
            "list_formulas" => self.sessions.formulas(call.session_id.unwrap_or("")),
            "start_search"
            | "read_search"
            | "cancel_search"
            | "start_outline_analysis"
            | "read_outline_analysis"
            | "cancel_outline_analysis" => {
                self.sessions
                    .search_call(call.session_id.unwrap_or(""), call.method, call.params)
            }
            "list_form_fields" | "list_layers" | "get_structure" | "get_navigation" | "get_page_links" => self.sessions.navigation_read(
                call.session_id.unwrap_or(""),
                call.method,
                call.params,
                None,
            ),
            "get_page_text" | "get_page_lines" | "search_page" | "probe_text" | "read_block" => {
                self.sessions.text_read(
                    call.session_id.unwrap_or(""),
                    call.method,
                    call.params,
                    None,
                )
            }
            "close_document" => self
                .sessions
                .close(call.session_id.unwrap_or(""), call.params),
            "apply_edit" | "commit_edit" => self.mutate(call, None),
            "undo" | "redo" | "revert_to_saved" => self.sessions.restore_history(
                call.session_id.unwrap_or(""),
                call.method,
                call.expected_revision,
                call.params,
                None,
            ),
            "mark_saved" => self
                .sessions
                .mark_saved(call.session_id.unwrap_or(""), call.params),
            "export_verified" => self.sessions.export_verified(
                call.session_id.unwrap_or(""),
                call.expected_revision,
                call.params,
                None,
            ),
            "prepare_edit" => {
                self.sessions
                    .prepare_edit(call.session_id.unwrap_or(""), call.params, None)
            }
            "cancel_edit" => self
                .sessions
                .cancel_edit(call.session_id.unwrap_or(""), call.params),
            _ => return Err(not_implemented(call.method)),
        }?;
        serde_json::to_vec(&value)
            .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the engine result."))
    }
    fn shutdown(&mut self) {
        self.sessions.clear();
    }
    fn call_binary(&mut self, call: Call<'_>) -> Option<Result<BinaryResult, ErrorBody>> {
        match call.method {
            "render_page" => Some(self.sessions.render(
                call.session_id.unwrap_or(""),
                call.params,
                None,
            )),
            "get_font" => Some(self.sessions.font(
                call.session_id.unwrap_or(""),
                call.params,
                None,
            )),
            _ => None,
        }
    }
    fn execute(
        &mut self,
        call: Call<'_>,
        control: &ExecutionControl,
    ) -> Result<EngineResult, ErrorBody> {
        control.check()?;
        self.refuse_protected(&call)?;
        let _forget = text_edit::Forget;
        if call.method == "export_verified" {
            let value = self.sessions.export_verified(
                call.session_id.unwrap_or(""),
                call.expected_revision,
                call.params,
                Some(control),
            )?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the export result."));
        }
        if call.method == "list_annotations" {
            let value = self.sessions.annotations(
                call.session_id.unwrap_or(""),
                call.params,
                Some(control),
            )?;
            control.check()?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the annotation result."));
        }
        if matches!(call.method, "undo" | "redo" | "revert_to_saved") {
            let value = self.sessions.restore_history(
                call.session_id.unwrap_or(""),
                call.method,
                call.expected_revision,
                call.params,
                Some(control),
            )?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the history result."));
        }
        if matches!(call.method, "apply_edit" | "commit_edit") {
            // A mutation decides its own outcome: cancellation is honoured only before its
            // publication point, and a published change is never reported as cancelled.
            let value = self.mutate(call, Some(control))?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the edit result."));
        }
        if call.method == "get_font" {
            let result =
                self.sessions
                    .font(call.session_id.unwrap_or(""), call.params, Some(control))?;
            control.check()?;
            return Ok(EngineResult::Binary(result));
        }
        if matches!(call.method, "list_form_fields" | "list_layers" | "get_structure" | "get_navigation" | "get_page_links") {
            let value = self.sessions.navigation_read(
                call.session_id.unwrap_or(""),
                call.method,
                call.params,
                Some(control),
            )?;
            control.check()?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize navigation."));
        }
        if call.method == "render_page" {
            return self
                .sessions
                .render(call.session_id.unwrap_or(""), call.params, Some(control))
                .map(EngineResult::Binary);
        }
        if call.method == "prepare_edit" {
            let result = self.sessions.prepare_edit(
                call.session_id.unwrap_or(""),
                call.params,
                Some(control),
            )?;
            return serde_json::to_vec(&result)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize preparation."));
        }
        if matches!(
            call.method,
            "get_page_text" | "get_page_lines" | "search_page" | "probe_text" | "read_block"
        ) {
            let value = self.sessions.text_read(
                call.session_id.unwrap_or(""),
                call.method,
                call.params,
                Some(control),
            )?;
            control.check()?;
            return serde_json::to_vec(&value)
                .map(EngineResult::Json)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot serialize the text result."));
        }
        let result = self.call(call)?;
        // Controls may have completed a publication (opening/closing a session). Preserve
        // their successful answer even if cancellation arrived while they ran. The scheduler
        // cleans all sessions on EOF; it must not hide a successful open behind CANCELLED.
        if dfv_pdf_protocol::methods::lookup(call.method)
            .is_some_and(|method| method.kind == dfv_pdf_protocol::methods::Kind::Read)
        {
            control.check()?;
        }
        Ok(EngineResult::Json(result))
    }
}

/// All a protected document allows. Anything else, including methods added later, is refused.
const VIEW_ONLY: &[&str] = &[
    "get_state",
    "get_document_info",
    "list_annotations",
    "list_formulas",
    "start_search",
    "read_search",
    "cancel_search",
    "start_outline_analysis",
    "read_outline_analysis",
    "cancel_outline_analysis",
    "list_form_fields",
    "list_layers",
    "get_structure",
    "get_navigation",
    "get_page_links",
    "get_page_text",
    "get_page_lines",
    "search_page",
    "probe_text",
    "read_block",
    "render_page",
    "get_font",
    "cancel_edit",
    "close_document",
];

impl PdfcraftEngine {
    fn refuse_protected(&self, call: &Call<'_>) -> Result<(), ErrorBody> {
        match call.session_id {
            Some(id) if self.sessions.protected(id) && !VIEW_ONLY.contains(&call.method) => {
                Err(ErrorBody::new(
                    dfv_pdf_protocol::errors::REFUSED,
                    "This PDF is protected by its author and is view-only. Nothing was changed.",
                )
                .reason("document_protected"))
            }
            _ => Ok(()),
        }
    }

    fn mutate(
        &mut self,
        call: Call<'_>,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let id = call.session_id.unwrap_or("");
        if call.method == "commit_edit" {
            self.sessions.commit_edit(
                id,
                call.expected_revision,
                call.request_id,
                call.params,
                control,
            )
        } else {
            self.sessions.apply_edit(
                id,
                call.expected_revision,
                call.request_id,
                call.params,
                control,
            )
        }
    }
}

// Link the already pinned graph; later adapters implement its remaining capabilities.
use pdfcraft_annot as _;
use pdfcraft_audit as _;
use pdfcraft_content as _;
use pdfcraft_edit as _;
use pdfcraft_fonts as _;
use pdfcraft_optimize as _;
use pdfcraft_organize as _;
use pdfcraft_redact as _;
use pdfcraft_render as _;

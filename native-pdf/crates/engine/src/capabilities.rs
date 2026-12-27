//! Implemented operations, distinct from the protocol's complete wire allowlist.
use serde_json::{Value, json};

pub const MAX_SESSIONS: usize = 4;
pub const MAX_SOURCE_BYTES: u64 = 64 << 20;
pub const MAX_HELD_BYTES: u64 = 128 << 20;
pub const MAX_PAGES: usize = 10_000;
/// The highlight colours of macOS Preview: yellow, green, blue, pink and purple.
pub const DEFAULT_MARK_PALETTE: [[f64; 3]; 5] = [
    [250. / 255., 205. / 255., 90. / 255.],
    [124. / 255., 200. / 255., 104. / 255.],
    [105. / 255., 176. / 255., 241. / 255.],
    [251. / 255., 91. / 255., 136. / 255.],
    [200. / 255., 133. / 255., 218. / 255.],
];

pub fn capabilities() -> Value {
    json!({
        "operations": ["open_document", "get_state", "get_capabilities", "close_document", "shutdown", "get_document_info", "render_page", "get_page_lines", "search_page", "list_form_fields", "list_layers", "get_structure", "get_navigation", "get_page_links", "get_font", "get_page_text", "probe_text", "read_block", "prepare_edit", "commit_edit", "cancel_edit", "start_search", "read_search", "cancel_search", "start_outline_analysis", "read_outline_analysis", "cancel_outline_analysis", "apply_edit", "list_annotations", "list_formulas", "export_verified", "create_backup", "restore_backup", "delete_backup", "list_recoveries", "undo", "redo", "revert_to_saved", "mark_saved"],
        "edit_kinds": crate::annotations::KINDS.into_iter().chain(crate::bookmarks::KINDS).chain(crate::links::KINDS).chain(crate::page_marks::KINDS).chain(crate::privacy::KINDS).chain(crate::pages::KINDS).chain(crate::text_edit::KINDS).chain(crate::formula::KINDS).chain(["text.reflow"]).chain(crate::insert_text::KINDS).chain(crate::forms::KINDS).chain([crate::page_objects::KIND]).chain(crate::layers::KINDS).chain(crate::structure::KINDS).collect::<Vec<_>>(), "source_write_supported": false,
        "paragraph_format": {"align": ["left", "center", "right", "justify"], "indent": ["left_indent", "first_indent"], "spacing": ["leading", "space_before", "space_after"], "list": ["none", "bullet", "number"]},
        "history": true, "export": true, "compact_export": true, "backup": true, "recovery": std::env::var_os("DFV_PDF_RECOVERY_ROOT").is_some_and(|p|std::path::Path::new(&p).is_absolute()),
        "rendering": true, "render_tiles": true, "editing": true,
        "text_lines": true, "page_search": true, "text_overlay": true, "font_resources": true,
        "text_overlay_detail": true,
        "text_overlay_detail_scope": "Source-proven embedded SFNT filled horizontal glyphs; seqno unavailable and paint_order is native ordinal.",
        "text_overlay_scope": "Matched native runs in supported top-level and bounded Form content; unsupported content refuses explicitly.",
        "search": crate::search::capabilities(),
        "char_style": {"command": "text.style", "probe": "probe_text with rects",
            "attributes": ["size", "color", "bold", "italic", "underline", "script", "rise", "char_spacing", "h_scale"],
            "scripts": ["super", "sub", "normal"], "keep_positions": true,
            "faces": "a bold or italic face of the same family already in the document; bold is otherwise drawn by outlining; italic without a face is refused"},
        "font_formats": ["ttf", "otf"], "navigation": true, "page_links": true,
        "cooperative_render_cancellation": true,
        "hard_native_deadlines": false,
        "limits": {"max_sessions": MAX_SESSIONS, "max_source_bytes": MAX_SOURCE_BYTES,
                   "max_held_source_bytes": MAX_HELD_BYTES, "max_pages": MAX_PAGES,
                   "max_initial_state_bytes": dfv_pdf_protocol::worker::INLINE_RESULT_BYTES,
                   "default_history_max_bytes": crate::history::DEFAULT_MAX_BYTES,
                   "max_history_states": crate::history::MAX_STATES,
                   "max_render_pixels": crate::render::MAX_PIXELS,
                   "render_cache_entries": crate::render::MAX_CACHE_ENTRIES,
                   "render_cache_png_bytes": crate::render::MAX_CACHE_BYTES,
                   "max_encoded_image_bytes": crate::render::MAX_PNG_BYTES}
    })
}

//! The wire method table and parameter schemas: `pdf_worker.METHODS`, `EDIT_KINDS` (from
//! `pdf_contracts.COMMANDS`) and the Phase 8 bodies (`pdf_contracts.REQUESTS`), ported field by
//! field and in the same order, so the first refused field and its message match the reference.

use crate::errors::{ErrorBody, INVALID_ARGUMENT};
use crate::pyfmt::str_repr;
use serde_json::{Map, Value, json};

/// A JSON type check, strict as the reference's: an integer is not a boolean, a number is finite.
#[derive(Debug, Clone, Copy)]
pub enum Check {
    Int,
    Num,
    Str,
    Bool,
    Obj,
    /// null or the inner check (the reference's `_opt`).
    OptInt,
    OptNum,
    OptStr,
    OptBool,
    OptObj,
    /// lists, optionally null
    Nums,
    Ints,
    Rects,
    AnyList,
    OptNums,
    OptInts,
    OptRects,
    OptAnyList,
    /// `list_annotations.pages`: null, a string, or a list of integers.
    Pages,
}

fn is_int(v: &Value) -> bool {
    v.is_i64() || v.is_u64()
}

fn is_num(v: &Value) -> bool {
    v.is_number()
}

fn list_of(v: &Value, f: fn(&Value) -> bool) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(f))
}

fn is_nums(v: &Value) -> bool {
    list_of(v, is_num)
}

impl Check {
    pub fn accepts(self, v: &Value) -> bool {
        use Check::*;
        let null = v.is_null();
        match self {
            Int => is_int(v),
            Num => is_num(v),
            Str => v.is_string(),
            Bool => v.is_boolean(),
            Obj => v.is_object(),
            OptInt => null || is_int(v),
            OptNum => null || is_num(v),
            OptStr => null || v.is_string(),
            OptBool => null || v.is_boolean(),
            OptObj => null || v.is_object(),
            Nums => is_nums(v),
            Ints => list_of(v, is_int),
            Rects => list_of(v, is_nums),
            AnyList => v.is_array(),
            OptNums => null || is_nums(v),
            OptInts => null || list_of(v, is_int),
            OptRects => null || list_of(v, is_nums),
            OptAnyList => null || v.is_array(),
            Pages => null || v.is_string() || list_of(v, is_int),
        }
    }

    /// The reference names only its bare scalar checks (`_TYPE_NAMES`).
    fn type_name(self) -> Option<&'static str> {
        match self {
            Check::Int => Some("an integer"),
            Check::Num => Some("a finite number"),
            Check::Str => Some("a string"),
            Check::Bool => Some("true or false"),
            Check::Obj => Some("an object"),
            _ => None,
        }
    }
}

/// `(field, check, required)`, in the reference's order.
pub type Field = (&'static str, Check, bool);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Read,
    Mutation,
    Control,
    Inline,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extra {
    None,
    Resource,
    Tile,
    Close,
    Command,
}

#[derive(Debug, Clone, Copy)]
pub struct Method {
    pub name: &'static str,
    pub kind: Kind,
    pub session: bool,
    pub schema: &'static [Field],
    pub priority: &'static str,
    pub extra: Extra,
}

pub const PRIORITIES: [&str; 5] = ["edit", "visible", "prepare", "adjacent", "thumb"];

/// Mutations that carry and check the document revision (`_NEEDS_REVISION`).
pub const NEEDS_REVISION: [&str; 7] = [
    "apply_edit",
    "commit_edit",
    "undo",
    "redo",
    "export_verified",
    "revert_to_saved",
    "create_backup",
];

pub const DISPOSITIONS: [&str; 3] = ["require_clean", "discard", "backup"];

use Check::*;

const PREPARE_EDIT: &[Field] = &[
    ("page", Int, true),
    ("x", OptNum, false),
    ("y", OptNum, false),
    ("block", OptStr, false),
    ("new_text", Str, true),
    ("width", OptNum, false),
    ("move", OptNums, false),
    ("allow_growth", OptBool, false),
    ("allow_move_below", OptBool, false),
    ("allow_next_page", OptBool, false),
    ("allow_fit_text", OptBool, false),
    ("allow_fit_pictures", OptBool, false),
    ("format", OptObj, false),
    ("mode", OptStr, false),
    ("display_align", OptStr, false),
    ("dpi", OptInt, false),
    ("geo", OptStr, false),
    ("supersedes", OptStr, false),
    ("editor", OptStr, false),
    ("generation", OptInt, false),
];
const COMMIT_EDIT: &[Field] = &[
    ("token", Str, true),
    ("geo", OptStr, false),
    ("accept_fallback", OptStr, false),
];
const CANCEL_EDIT: &[Field] = &[("token", OptStr, false), ("editor", OptStr, false)];
const ANALYZE_FORMULA: &[Field] = &[
    ("page", Int, true),
    ("rect", Nums, true),
    ("geo", OptStr, false),
    ("dpi", OptInt, false),
];
const PREPARE_FORMULA: &[Field] = &[
    ("page", Int, true),
    ("selection", Str, true),
    ("source", Str, true),
    ("size", OptNum, false),
    ("dpi", OptInt, false),
    ("geo", OptStr, false),
    ("supersedes", OptStr, false),
    ("editor", OptStr, false),
    ("generation", OptInt, false),
];
const PROBE: &[Field] = &[
    ("page", Int, true),
    ("x", Num, true),
    ("y", Num, true),
    ("geo", OptStr, false),
    ("style_only", Bool, false),
    ("capabilities", Bool, false),
    ("rects", OptRects, false),
];
const PROBE_STYLE: &[Field] = &[
    ("page", Int, true),
    ("x", Num, true),
    ("y", Num, true),
    ("geo", OptStr, false),
];

const fn m(
    name: &'static str,
    kind: Kind,
    session: bool,
    schema: &'static [Field],
    priority: &'static str,
    extra: Extra,
) -> Method {
    Method {
        name,
        kind,
        session,
        schema,
        priority,
        extra,
    }
}

use Extra as E;
use Kind::*;

/// Every wire method of protocol v1 (ENGINE_HOST_CONTRACT.md §6).
pub const METHODS: &[Method] = &[
    m("get_capabilities", Control, false, &[], "edit", E::None),
    m(
        "cancel_request",
        Inline,
        false,
        &[("request_id", Int, true)],
        "edit",
        E::None,
    ),
    m(
        "read_resource",
        Inline,
        true,
        &[
            ("handle", Str, true),
            ("offset", Int, false),
            ("length", Int, false),
        ],
        "edit",
        E::Resource,
    ),
    m(
        "release_resource",
        Inline,
        true,
        &[("handle", Str, true)],
        "edit",
        E::None,
    ),
    m("shutdown", Shutdown, false, &[], "edit", E::None),
    m(
        "open_document",
        Control,
        false,
        &[("source_path", Str, true), ("options", Obj, false)],
        "edit",
        E::None,
    ),
    m(
        "restore_backup",
        Control,
        false,
        &[("backup_path", Str, true), ("options", Obj, false)],
        "edit",
        E::None,
    ),
    m(
        "close_document",
        Control,
        true,
        &[("disposition", Str, false), ("backup_receipt", Obj, false)],
        "edit",
        E::Close,
    ),
    m(
        "delete_backup",
        Control,
        false,
        &[("backup_id", Str, true), ("cleanup", Obj, false)],
        "edit",
        E::None,
    ),
    m(
        "list_recoveries",
        Control,
        false,
        &[("sweep", Bool, false)],
        "edit",
        E::None,
    ),
    m(
        "mark_saved",
        Mutation,
        true,
        &[("receipt", Obj, true)],
        "edit",
        E::None,
    ),
    m("get_state", Read, true, &[], "edit", E::None),
    m("get_document_info", Read, true, &[], "edit", E::None),
    m(
        "render_page",
        Read,
        true,
        &[
            ("page_no", Int, true),
            ("dpi", Int, false),
            ("version", Str, false),
            ("tile", OptInts, false),
            ("thumb", Bool, false),
        ],
        "visible",
        E::Tile,
    ),
    m(
        "get_page_text",
        Read,
        true,
        &[
            ("page_no", Int, true),
            ("version", Str, false),
            ("detail", Bool, false),
        ],
        "visible",
        E::None,
    ),
    m(
        "search_page",
        Read,
        true,
        &[
            ("page_no", Int, true),
            ("query", Str, true),
            ("version", Str, false),
        ],
        "adjacent",
        E::None,
    ),
    m("list_form_fields", Read, true, &[], "adjacent", E::None),
    m("list_layers", Read, true, &[], "adjacent", E::None),
    m("get_structure", Read, true, &[("cursor", OptInt, false), ("limit", OptInt, false), ("checks", OptBool, false)], "adjacent", E::None),
    m("get_navigation", Read, true, &[], "adjacent", E::None),
    m(
        "start_outline_analysis",
        Control,
        true,
        &[("expected_revision", Int, false)],
        "edit",
        E::None,
    ),
    m(
        "read_outline_analysis",
        Read,
        true,
        &[
            ("analysis_id", Str, true),
            ("generation", Int, false),
            ("cursor", Int, false),
            ("limit", Int, false),
        ],
        "adjacent",
        E::None,
    ),
    m(
        "cancel_outline_analysis",
        Control,
        true,
        &[("analysis_id", Str, true)],
        "edit",
        E::None,
    ),
    m(
        "get_page_links",
        Read,
        true,
        &[("page_no", Int, true), ("version", Str, false)],
        "adjacent",
        E::None,
    ),
    // Document search (SEARCH_PROTOCOL.md): read-scheduled in the reference, run by the
    // engine's own background page tasks.
    m(
        "start_search",
        Read,
        true,
        &[
            ("query", Str, true),
            ("expected_revision", Int, false),
            ("case_sensitive", Bool, false),
            ("whole_word", Bool, false),
            ("scope", Str, false),
        ],
        "edit",
        E::None,
    ),
    m(
        "read_search",
        Read,
        true,
        &[
            ("search_id", Str, true),
            ("cursor", Int, false),
            ("limit", Int, false),
        ],
        "edit",
        E::None,
    ),
    m(
        "cancel_search",
        Control,
        true,
        &[("search_id", Str, true)],
        "edit",
        E::None,
    ),
    m(
        "get_page_lines",
        Read,
        true,
        &[("page_no", Int, true), ("version", Str, false)],
        "visible",
        E::None,
    ),
    m(
        "get_font",
        Read,
        true,
        &[("xref", Int, true), ("version", Str, false)],
        "visible",
        E::None,
    ),
    m(
        "list_annotations",
        Read,
        true,
        &[("pages", Pages, false)],
        "visible",
        E::None,
    ),
    m("list_formulas", Read, true, &[], "visible", E::None),
    m("probe_text", Read, true, PROBE, "edit", E::None),
    m("probe_style", Read, true, PROBE_STYLE, "edit", E::None),
    m(
        "apply_edit",
        Mutation,
        true,
        &[("command", Obj, true)],
        "edit",
        E::Command,
    ),
    m(
        "undo",
        Mutation,
        true,
        &[("change_id", Str, true)],
        "edit",
        E::None,
    ),
    m(
        "redo",
        Mutation,
        true,
        &[("change_id", Str, true)],
        "edit",
        E::None,
    ),
    m(
        "export_verified",
        Mutation,
        true,
        &[("destination", OptStr, false), ("compact", Bool, false)],
        "edit",
        E::None,
    ),
    m("revert_to_saved", Mutation, true, &[], "edit", E::None),
    m("commit_edit", Mutation, true, COMMIT_EDIT, "edit", E::None),
    m("prepare_edit", Read, true, PREPARE_EDIT, "prepare", E::None),
    m(
        "prepare_formula",
        Read,
        true,
        PREPARE_FORMULA,
        "prepare",
        E::None,
    ),
    m(
        "analyze_formula",
        Read,
        true,
        ANALYZE_FORMULA,
        "edit",
        E::None,
    ),
    m(
        "read_block",
        Read,
        true,
        &[
            ("page_no", Int, true),
            ("block_id", Str, true),
            ("version", Str, false),
        ],
        "visible",
        E::None,
    ),
    m("cancel_edit", Control, true, CANCEL_EDIT, "edit", E::None),
    m(
        "math_capabilities",
        Control,
        false,
        &[("refresh", Bool, false)],
        "edit",
        E::None,
    ),
    m(
        "create_backup",
        Mutation,
        true,
        &[("destination", OptStr, false)],
        "edit",
        E::None,
    ),
];

/// The worker's transport methods: the only ones a worker without an engine serves.
pub const TRANSPORT_METHODS: [&str; 5] = [
    "cancel_request",
    "get_capabilities",
    "read_resource",
    "release_resource",
    "shutdown",
];

pub fn lookup(name: &str) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name)
}

/// `apply_edit` command kinds (`pdf_contracts.COMMANDS`), each led by `kind`.
pub const COMMANDS: &[(&str, &[Field])] = &[
    (
        "text.replace",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("new_text", Str, true),
            ("expect_old", OptStr, false),
            ("allow_shift", OptBool, false),
            ("accept_fallback", OptStr, false),
            ("geo", OptStr, false),
        ],
    ),
    (
        "text.style",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", OptNum, false),
            ("y", OptNum, false),
            ("rects", OptRects, false),
            ("bold", OptBool, false),
            ("italic", OptBool, false),
            ("color", OptNums, false),
            ("allow_shift", OptBool, false),
            ("geo", OptStr, false),
            ("size", OptNum, false),
            ("underline", OptBool, false),
            ("script", OptStr, false),
            ("rise", OptNum, false),
            ("char_spacing", OptNum, false),
            ("h_scale", OptNum, false),
            ("keep_positions", OptBool, false),
        ],
    ),
    (
        "text.reflow",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("new_text", Str, true),
            ("allow_growth", OptBool, false),
            ("allow_move_below", OptBool, false),
            ("allow_next_page", OptBool, false),
            ("allow_fit_text", OptBool, false),
            ("allow_fit_pictures", OptBool, false),
            ("format", OptObj, false),
            ("geo", OptStr, false),
            ("width", OptNum, false),
            ("move", OptNums, false),
        ],
    ),
    (
        "list.remove_marker",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("geo", OptStr, false),
            ("style_only", OptBool, false),
        ],
    ),
    (
        "annot.mark",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("mark", Str, true),
            ("rects", OptRects, false),
            ("color", OptNums, false),
            ("note", OptStr, false),
            ("geo", OptStr, false),
        ],
    ),
    (
        "annot.note",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("contents", Str, true),
            ("rects", OptRects, false),
            ("x", OptNum, false),
            ("y", OptNum, false),
            ("color", OptNums, false),
            ("doc", OptStr, false),
            ("geo", OptStr, false),
            ("selection_kind", OptStr, false),
        ],
    ),
    ("privacy.metadata", &[("kind", Str, true), ("fields", Obj, true), ("doc", Str, true), ("layout", Str, true)]),
    ("privacy.remove_hidden", &[("kind", Str, true), ("categories", AnyList, true), ("doc", Str, true), ("layout", Str, true)]),
    ("privacy.redact", &[("kind", Str, true), ("regions", AnyList, true), ("doc", Str, true), ("layout", Str, true)]),
    ("page.header_footer", &[("kind", Str, true), ("pages", Nums, true), ("text", AnyList, false), ("font_size", Num, false), ("color", Nums, false), ("margins", Nums, false), ("start_number", Int, false), ("opacity", Num, false), ("rotation", Num, false), ("doc", Str, true), ("layout", Str, true)]),
    ("page.watermark", &[("kind", Str, true), ("pages", Nums, true), ("text", Str, false), ("font_size", Num, false), ("color", Nums, false), ("margins", Nums, false), ("start_number", Int, false), ("opacity", Num, false), ("rotation", Num, false), ("doc", Str, true), ("layout", Str, true)]),
    ("page.remove_header_footer", &[("kind", Str, true), ("pages", Nums, true), ("text", Str, false), ("font_size", Num, false), ("color", Nums, false), ("margins", Nums, false), ("start_number", Int, false), ("opacity", Num, false), ("rotation", Num, false), ("doc", Str, true), ("layout", Str, true)]),
    ("page.remove_watermark", &[("kind", Str, true), ("pages", Nums, true), ("text", Str, false), ("font_size", Num, false), ("color", Nums, false), ("margins", Nums, false), ("start_number", Int, false), ("opacity", Num, false), ("rotation", Num, false), ("doc", Str, true), ("layout", Str, true)]),
    ("link.add", &[("kind", Str, true), ("page", Int, true), ("xref", Int, false), ("rect", Nums, true), ("destination", Obj, true), ("style", Obj, false), ("doc", Str, true), ("layout", Str, true)]),
    ("link.set", &[("kind", Str, true), ("page", Int, true), ("xref", Int, true), ("rect", Nums, false), ("destination", Obj, false), ("style", Obj, false), ("doc", Str, true), ("layout", Str, true)]),
    ("link.delete", &[("kind", Str, true), ("page", Int, true), ("xref", Int, true), ("rect", Nums, false), ("destination", Obj, false), ("style", Obj, false), ("doc", Str, true), ("layout", Str, true)]),
    (
        "bookmark.add",
        &[
            ("kind", Str, true),
            ("parent", Nums, true),
            ("index", Int, false),
            ("title", Str, true),
            ("page", Int, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.rename",
        &[
            ("kind", Str, true),
            ("path", Nums, true),
            ("title", Str, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.target",
        &[
            ("kind", Str, true),
            ("path", Nums, true),
            ("page", Int, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.move",
        &[
            ("kind", Str, true),
            ("path", Nums, true),
            ("parent", Nums, true),
            ("index", Int, false),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.delete",
        &[
            ("kind", Str, true),
            ("path", Nums, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.open",
        &[
            ("kind", Str, true),
            ("path", Nums, true),
            ("open", Bool, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "bookmark.promote",
        &[
            ("kind", Str, true),
            ("title", Str, true),
            ("entries", AnyList, true),
            ("doc", Str, true),
            ("layout", Str, true),
        ],
    ),
    (
        "annot.draw",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("shape", Str, true),
            ("rect", OptNums, false),
            ("from", OptNums, false),
            ("to", OptNums, false),
            ("knee", OptNums, false),
            ("point", OptNums, false),
            ("strokes", OptAnyList, false),
            ("contents", OptStr, false),
            ("stamp", OptStr, false),
            ("font_size", OptNum, false),
            ("color", OptNums, false),
            ("fill", OptNums, false),
            ("opacity", OptNum, false),
            ("width", OptNum, false),
            ("doc", OptStr, false),
            ("geo", OptStr, false),
        ],
    ),
    (
        "annot.move",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("delta", Nums, true),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.resize",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("rect", Nums, true),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.style",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("color", OptNums, false),
            ("fill", OptNums, false),
            ("opacity", OptNum, false),
            ("width", OptNum, false),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.reply",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("contents", Str, true),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.review",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("state", Str, true),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.update",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("contents", OptStr, false),
            ("doc", OptStr, false),
        ],
    ),
    (
        "annot.delete",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("doc", OptStr, false),
        ],
    ),
    (
        "formula.insert",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("source", Str, true),
            ("display", OptBool, false),
            ("size", OptNum, false),
            ("space", OptStr, false),
            ("doc", OptStr, false),
        ],
    ),
    (
        "formula.replace_pdftex",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("source", Str, true),
            ("display", OptBool, false),
            ("size", OptNum, false),
            ("space", OptStr, false),
            ("doc", OptStr, false),
        ],
    ),
    (
        "formula.replace",
        &[
            ("kind", Str, true),
            ("xref", Int, true),
            ("source", Str, true),
            ("display", OptBool, false),
            ("size", OptNum, false),
            ("doc", OptStr, false),
        ],
    ),
    (
        "page.rotate",
        &[
            ("kind", Str, true),
            ("pages", OptInts, false),
            ("degrees", OptInt, false),
            ("layout", OptStr, false),
        ],
    ),
    (
        "page.delete",
        &[
            ("kind", Str, true),
            ("pages", OptInts, false),
            ("layout", OptStr, false),
        ],
    ),
    (
        "page.reorder",
        &[
            ("kind", Str, true),
            ("order", OptInts, false),
            ("layout", OptStr, false),
        ],
    ),
    ("form.fill", &[("kind", Str, true), ("name", Str, true), ("values", AnyList, true), ("doc", Str, true), ("layout", Str, true)]),
    ("form.reset", &[("kind", Str, true), ("name", Str, true), ("doc", Str, true), ("layout", Str, true)]),
    ("form.create", &[("kind", Str, true), ("page", Int, true), ("rect", OptNums, false), ("box", OptNums, false), ("type", Str, true),
        ("name", OptStr, false), ("options", OptAnyList, false), ("multi", OptBool, false), ("editable", OptBool, false),
        ("group", OptStr, false), ("export", OptStr, false), ("caption", OptStr, false), ("props", OptObj, false),
        ("doc", Str, true), ("layout", Str, true)]),
    ("form.update", &[("kind", Str, true), ("name", Str, true), ("props", Obj, true), ("doc", Str, true), ("layout", Str, true)]),
    ("form.bulk", &[("kind", Str, true), ("names", AnyList, true), ("props", OptObj, false), ("alignment", OptStr, false), ("doc", Str, true), ("layout", Str, true)]),
    ("form.duplicate", &[("kind", Str, true), ("name", Str, true), ("doc", Str, true), ("layout", Str, true)]),
    ("form.delete", &[("kind", Str, true), ("name", Str, true), ("doc", Str, true), ("layout", Str, true)]),
    ("form.tab_order", &[("kind", Str, true), ("pages", OptInts, false), ("order", OptStr, false), ("name", OptStr, false),
        ("earlier", OptBool, false), ("doc", Str, true), ("layout", Str, true)]),
    ("form.flatten", &[("kind", Str, true), ("pages", OptInts, false), ("doc", Str, true), ("layout", Str, true)]),
    (
        "text.insert",
        &[
            ("kind", Str, true),
            ("page", Int, true),
            ("x", Num, true),
            ("y", Num, true),
            ("text", Str, true),
            ("font_size", OptNum, false),
            ("color", OptNums, false),
            ("font", OptStr, false),
            ("font_class", OptStr, false),
            ("accept_fallback", OptStr, false),
            ("doc", OptStr, false),
            ("geo", OptStr, false),
        ],
    ),
    ("object.edit", &[("kind", Str, true), ("page", Int, true), ("geo", Str, true),
        ("action", Str, true), ("point", OptNums, false), ("rect", OptNums, false),
        ("image", OptStr, false), ("anchor", OptNums, false), ("edge", OptStr, false),
        ("stretch", OptBool, false), ("flip_h", OptBool, false), ("flip_v", OptBool, false),
        ("quarters", OptInt, false), ("move_below", OptBool, false), ("prepare", OptBool, false), ("dpi", OptInt, false), ("supersedes", OptStr, false)]),
    ("layer.set", &[("kind", Str, true), ("id", Int, true), ("name", OptStr, false), ("visible", OptBool, false), ("doc", Str, true), ("layout", Str, true)]),
    ("tag.update", &[("kind", Str, true), ("id", Int, true), ("alt", OptStr, false), ("actual_text", OptStr, false), ("title", OptStr, false),
        ("lang", OptStr, false), ("role", OptStr, false), ("doc", Str, true), ("layout", Str, true)]),
    ("tag.move", &[("kind", Str, true), ("id", Int, true), ("anchor", Int, true), ("placement", Str, true), ("doc", Str, true), ("layout", Str, true)]),
    ("tag.make", &[("kind", Str, true), ("page", Int, true), ("rects", Rects, true), ("role", Str, true), ("alt", OptStr, false),
        ("confirm", OptBool, false), ("doc", Str, true), ("layout", Str, true)]),
    ("tag.artifact", &[("kind", Str, true), ("page", Int, true), ("rects", Rects, true), ("confirm", OptBool, false),
        ("doc", Str, true), ("layout", Str, true)]),
];

/// Test builds only: the internal framework mutation. Not an edit kind, never in `COMMANDS`
/// or in the capabilities' `edit_kinds`.
#[cfg(feature = "test-mutations")]
pub const TEST_MUTATION_KIND: &str = "test.mutation";
#[cfg(feature = "test-mutations")]
const TEST_MUTATION: &[Field] = &[
    ("kind", Str, true),
    ("action", Str, true),
    ("page", Int, true),
    ("prepare", OptBool, false),
];

fn refuse(message: String) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}

/// `_check_fields`: unknown fields first (alphabetically), then each field in schema order.
pub fn check_fields(
    schema: &[Field],
    values: &Map<String, Value>,
    place: &str,
) -> Result<(), ErrorBody> {
    let mut unknown: Vec<&String> = values
        .keys()
        .filter(|k| !schema.iter().any(|(n, _, _)| n == k))
        .collect();
    unknown.sort();
    if let Some(first) = unknown.first() {
        let mut allowed: Vec<&str> = schema.iter().map(|(n, _, _)| *n).collect();
        allowed.sort();
        return Err(refuse(format!("{place} has no field {}.", str_repr(first)))
            .detail("field", json!(first))
            .detail("allowed", json!(allowed)));
    }
    for (name, check, required) in schema {
        match values.get(*name) {
            None if *required => {
                return Err(refuse(format!("{place} needs {}.", str_repr(name)))
                    .detail("field", json!(name)));
            }
            None => {}
            Some(v) if !check.accepts(v) => {
                let message = match check.type_name() {
                    Some(t) => format!("{place} field {} is not {t}.", str_repr(name)),
                    None => format!("{place} field {} has the wrong type.", str_repr(name)),
                };
                return Err(refuse(message).detail("field", json!(name)));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// The method-specific check that runs after the schema (`spec.check`).
pub fn check_extra(extra: Extra, params: &Map<String, Value>) -> Result<(), ErrorBody> {
    match extra {
        Extra::None => Ok(()),
        Extra::Resource => {
            if params.get("offset").and_then(Value::as_i64).unwrap_or(0) < 0 {
                return Err(refuse("offset must not be negative.".into()));
            }
            if let Some(len) = params.get("length")
                && len.as_i64().is_some_and(|l| l < 1)
            {
                return Err(refuse("length must be positive.".into()));
            }
            Ok(())
        }
        Extra::Tile => match params.get("tile").and_then(Value::as_array) {
            Some(t) if t.len() != 2 => Err(refuse("tile must be two integers, [col, row].".into())
                .detail("field", json!("tile"))),
            _ => Ok(()),
        },
        Extra::Close => {
            let d = params
                .get("disposition")
                .and_then(Value::as_str)
                .unwrap_or("require_clean");
            if DISPOSITIONS.contains(&d) {
                Ok(())
            } else {
                Err(refuse(format!(
                    "disposition must be one of {}.",
                    DISPOSITIONS.join(", ")
                ))
                .detail("allowed", json!(DISPOSITIONS)))
            }
        }
        Extra::Command => {
            let command = params
                .get("command")
                .and_then(Value::as_object)
                .ok_or_else(|| refuse("command must be an object.".into()))?;
            let kind = command.get("kind");
            let schema = kind
                .and_then(Value::as_str)
                .and_then(|k| COMMANDS.iter().find(|(n, _)| *n == k));
            #[cfg(feature = "test-mutations")]
            if kind.and_then(Value::as_str) == Some(TEST_MUTATION_KIND) {
                return check_fields(TEST_MUTATION, command, "test.mutation command");
            }
            match schema {
                None => {
                    let mut allowed: Vec<&str> = COMMANDS.iter().map(|(n, _)| *n).collect();
                    allowed.sort();
                    let shown = kind.map_or("None".to_owned(), crate::pyfmt::repr);
                    Err(refuse(format!("Unknown edit kind {shown}."))
                        .reason("unknown_command")
                        .detail(
                            "kind",
                            kind.filter(|k| k.is_string())
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                        .detail("allowed", json!(allowed)))
                }
                Some((name, fields)) => check_fields(fields, command, &format!("{name} command")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_matches_reference_inventory() {
        // pdf_contracts.OPERATIONS plus the worker's three inline transport methods.
        let mut names: Vec<&str> = METHODS.iter().map(|m| m.name).collect();
        names.sort();
        let mut want = vec![
            "open_document",
            "get_state",
            "get_capabilities",
            "close_document",
            "shutdown",
            "get_document_info",
            "search_page",
            "list_form_fields",
            "list_layers",
            "get_structure",
            "get_navigation",
            "get_page_links",
            "start_outline_analysis",
            "read_outline_analysis",
            "cancel_outline_analysis",
            "start_search",
            "read_search",
            "cancel_search",
            "render_page",
            "get_page_text",
            "get_page_lines",
            "get_font",
            "list_annotations",
            "list_formulas",
            "probe_text",
            "probe_style",
            "apply_edit",
            "prepare_edit",
            "commit_edit",
            "cancel_edit",
            "analyze_formula",
            "prepare_formula",
            "read_block",
            "math_capabilities",
            "undo",
            "redo",
            "export_verified",
            "mark_saved",
            "revert_to_saved",
            "create_backup",
            "restore_backup",
            "delete_backup",
            "list_recoveries",
            "cancel_request",
            "read_resource",
            "release_resource",
        ];
        want.sort();
        assert_eq!(names, want);
        assert_eq!(COMMANDS.len(), 53);
        for t in TRANSPORT_METHODS {
            assert!(lookup(t).is_some(), "{t}");
        }
    }

    #[test]
    fn field_messages() {
        let p: Map<String, Value> = serde_json::from_str(r#"{"zz":1,"aa":2}"#).unwrap();
        let e = check_fields(METHODS[5].schema, &p, "open_document params").unwrap_err();
        assert_eq!(e.message, "open_document params has no field 'aa'.");
        let p: Map<String, Value> = serde_json::from_str(r#"{"source_path":3}"#).unwrap();
        let e = check_fields(METHODS[5].schema, &p, "open_document params").unwrap_err();
        assert_eq!(
            e.message,
            "open_document params field 'source_path' is not a string."
        );
        let p: Map<String, Value> = serde_json::from_str(r#"{}"#).unwrap();
        let e = check_fields(METHODS[5].schema, &p, "open_document params").unwrap_err();
        assert_eq!(e.message, "open_document params needs 'source_path'.");
    }
}

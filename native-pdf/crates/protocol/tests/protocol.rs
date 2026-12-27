//! Framing and envelope behaviour of protocol v1, driven in memory.

use dfv_pdf_protocol::framing::{Frame, FrameReader};
use dfv_pdf_protocol::{Limits, NoEngine, Worker};
use serde_json::{Value, json};
use std::io::{BufReader, Read};

/// Hands out the input in the given chunk sizes (cycled), to test arbitrary byte splits.
struct Chunked {
    data: Vec<u8>,
    pos: usize,
    sizes: Vec<usize>,
    turn: usize,
}

impl Read for Chunked {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let want = self.sizes[self.turn % self.sizes.len()].max(1);
        self.turn += 1;
        let n = want.min(buf.len()).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

fn run_with(input: &[u8], sizes: Vec<usize>, limits: Limits) -> (Vec<Value>, i32) {
    let reader = BufReader::with_capacity(
        7,
        Chunked {
            data: input.to_vec(),
            pos: 0,
            sizes,
            turn: 0,
        },
    );
    let mut w = Worker::new(NoEngine, Vec::new(), limits);
    let status = w.serve(reader);
    let out = w.into_output();
    let text = String::from_utf8(out).expect("stdout is UTF-8");
    assert!(
        text.is_empty() || text.ends_with('\n'),
        "every frame ends in a newline"
    );
    let frames = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("every output line is one JSON frame"))
        .collect();
    (frames, status)
}

fn run(input: &[u8]) -> Vec<Value> {
    let (f, status) = run_with(input, vec![usize::MAX], Limits::default());
    assert_eq!(status, 0);
    f
}

fn req(id: u64, method: &str) -> String {
    format!("{{\"protocol_version\":1,\"request_id\":{id},\"method\":\"{method}\"}}\n")
}

fn reason(f: &Value) -> &str {
    f["error"]["reason"].as_str().unwrap_or("")
}

/// The protocol v1 wire allowlist, sorted: D1.10 results.schema.json#/$defs/capabilities
/// `methods` const (the reference's `sorted(METHODS)`).
const ALLOWLIST: [&str; 46] = [
    "analyze_formula",
    "apply_edit",
    "cancel_edit",
    "cancel_outline_analysis",
    "cancel_request",
    "cancel_search",
    "close_document",
    "commit_edit",
    "create_backup",
    "delete_backup",
    "export_verified",
    "get_capabilities",
    "get_document_info",
    "get_font",
    "get_navigation",
    "get_page_lines",
    "get_page_links",
    "get_page_text",
    "get_state",
    "get_structure",
    "list_annotations",
    "list_form_fields",
    "list_formulas",
    "list_layers",
    "list_recoveries",
    "mark_saved",
    "math_capabilities",
    "open_document",
    "prepare_edit",
    "prepare_formula",
    "probe_style",
    "probe_text",
    "read_block",
    "read_outline_analysis",
    "read_resource",
    "read_search",
    "redo",
    "release_resource",
    "render_page",
    "restore_backup",
    "revert_to_saved",
    "search_page",
    "shutdown",
    "start_outline_analysis",
    "start_search",
    "undo",
];

#[test]
fn capabilities_advertise_no_pdf_capability() {
    let f = run(req(1, "get_capabilities").as_bytes());
    assert_eq!(f.len(), 1);
    let caps = &f[0]["result"];
    assert_eq!(f[0]["protocol_version"], 1);
    assert_eq!(f[0]["request_id"], 1);
    assert_eq!(caps["protocol_version"], 1);
    assert_eq!(caps["supported_versions"], json!([1]));
    // Truthfulness lives here, as in the reference's no-service mode: no service, no engine.
    assert_eq!(caps["service_available"], false);
    assert_eq!(caps["engine"], Value::Null);
    assert_eq!(caps["source_write_supported"], false);
    // The wire allowlist and command kinds are protocol constants, not engine claims.
    assert_eq!(caps["methods"], json!(ALLOWLIST.to_vec()));
    assert_eq!(
        caps["edit_kinds"],
        json!([
            "text.replace",
            "text.style",
            "text.reflow",
            "list.remove_marker",
            "annot.mark",
            "annot.note",
            "privacy.metadata",
            "privacy.remove_hidden",
            "privacy.redact",
            "page.header_footer",
            "page.watermark",
            "page.remove_header_footer",
            "page.remove_watermark",
            "link.add",
            "link.set",
            "link.delete",
            "bookmark.add",
            "bookmark.rename",
            "bookmark.target",
            "bookmark.move",
            "bookmark.delete",
            "bookmark.open",
            "bookmark.promote",
            "annot.draw",
            "annot.move",
            "annot.resize",
            "annot.style",
            "annot.reply",
            "annot.review",
            "annot.update",
            "annot.delete",
            "formula.insert",
            "formula.replace_pdftex",
            "formula.replace",
            "page.rotate",
            "page.delete",
            "page.reorder",
            "form.fill",
            "form.reset",
            "form.create",
            "form.update",
            "form.bulk",
            "form.duplicate",
            "form.delete",
            "form.tab_order",
            "form.flatten",
            "text.insert",
            "object.edit",
            "layer.set",
            "tag.update",
            "tag.move",
            "tag.make",
            "tag.artifact"
        ])
    );
    assert_eq!(
        caps["priorities"],
        json!(["edit", "visible", "prepare", "adjacent", "thumb"])
    );
    assert_eq!(caps["limits"]["max_frame_bytes"], 8 * 1024 * 1024);
    assert_eq!(caps["limits"]["max_chunk_bytes"], 256 * 1024);
}

/// Every advertised engine method is accepted at the wire and refused `no_service`.
#[test]
fn every_allowlisted_engine_method_is_refused_no_service() {
    // Minimal valid envelopes come from the method table so the refusal is the admit step's.
    let mut id = 0;
    for m in ALLOWLIST {
        let spec = dfv_pdf_protocol::methods::lookup(m).expect(m);
        if matches!(
            m,
            "get_capabilities"
                | "shutdown"
                | "cancel_request"
                | "read_resource"
                | "release_resource"
        ) {
            continue;
        }
        if !spec.schema.iter().all(|(_, _, required)| !required)
            || spec.extra != dfv_pdf_protocol::methods::Extra::None
        {
            continue;
        }
        id += 1;
        let mut env = serde_json::Map::new();
        env.insert("protocol_version".into(), json!(1));
        env.insert("request_id".into(), json!(1));
        env.insert("method".into(), json!(m));
        if spec.session {
            env.insert("session_id".into(), json!("s"));
        }
        if dfv_pdf_protocol::methods::NEEDS_REVISION.contains(&m) {
            env.insert("expected_revision".into(), json!(0));
        }
        let line = format!("{}\n", Value::Object(env));
        let f = run(line.as_bytes());
        assert_eq!(f[0]["error"]["code"], "UNAVAILABLE", "{m}: {}", f[0]);
        assert_eq!(reason(&f[0]), "no_service", "{m}");
    }
    assert!(id >= 10, "only {id} methods had parameter-free envelopes");
}

#[test]
fn engine_methods_are_unavailable_and_unknown_methods_refused() {
    let input = [
        "{\"protocol_version\":1,\"request_id\":1,\"method\":\"open_document\",\"params\":{\"source_path\":\"/x.pdf\"}}\n",
        "{\"protocol_version\":1,\"request_id\":2,\"method\":\"frobnicate\"}\n",
        "{\"protocol_version\":1,\"request_id\":3,\"method\":7}\n",
        "{\"protocol_version\":1,\"request_id\":4,\"method\":\"__class__\"}\n",
        "{\"protocol_version\":1,\"request_id\":5}\n",
    ]
    .concat();
    let f = run(input.as_bytes());
    assert_eq!(f[0]["error"]["code"], "UNAVAILABLE");
    assert_eq!(reason(&f[0]), "no_service");
    for (i, m) in [
        (1, json!("frobnicate")),
        (2, Value::Null),
        (3, json!("__class__")),
        (4, Value::Null),
    ] {
        assert_eq!(f[i]["error"]["code"], "PROTOCOL_ERROR");
        assert_eq!(reason(&f[i]), "unknown_method");
        assert_eq!(f[i]["error"]["details"]["method"], m);
        assert_eq!(f[i]["request_id"], i as u64 + 1);
    }
}

#[test]
fn version_negotiation() {
    let input = [
        "{\"protocol_version\":2,\"request_id\":1,\"method\":\"open_document\",\"params\":{\"source_path\":\"/a.pdf\"}}\n",
        "{\"protocol_version\":true,\"request_id\":2,\"method\":\"get_capabilities\"}\n",
        "{\"protocol_version\":1.0,\"request_id\":3,\"method\":\"get_capabilities\"}\n",
        "{\"request_id\":4,\"method\":\"get_capabilities\"}\n",
        "{\"protocol_version\":\"1\",\"request_id\":5,\"method\":\"get_capabilities\"}\n",
    ]
    .concat();
    let f = run(input.as_bytes());
    let got = [json!(2), json!(true), json!(1.0), Value::Null, json!("1")];
    for (i, g) in got.iter().enumerate() {
        assert_eq!(f[i]["protocol_version"], 1);
        assert_eq!(f[i]["error"]["code"], "PROTOCOL_ERROR");
        assert_eq!(reason(&f[i]), "unsupported_version");
        assert_eq!(f[i]["error"]["message"], "Unsupported protocol_version.");
        assert_eq!(
            f[i]["error"]["details"],
            json!({"supported": [1], "got": g})
        );
    }
}

#[test]
fn error_envelope_shape() {
    let f = run(req(1, "nope").as_bytes());
    let keys: Vec<&String> = f[0].as_object().unwrap().keys().collect();
    assert_eq!(keys, ["protocol_version", "request_id", "error"]);
    let ekeys: Vec<&String> = f[0]["error"].as_object().unwrap().keys().collect();
    assert_eq!(ekeys, ["code", "reason", "message", "details"]);
}

#[test]
fn malformed_frames_answered_with_null_id_and_stream_survives() {
    let mut input = Vec::new();
    input.extend_from_slice(b"not json\n");
    input.extend_from_slice(b"[1]\n");
    input.extend_from_slice(
        b"{\"protocol_version\":1,\"request_id\":0,\"method\":\"get_capabilities\"}\n",
    );
    input.extend_from_slice(
        b"{\"protocol_version\":1,\"request_id\":-1,\"method\":\"get_capabilities\"}\n",
    );
    input.extend_from_slice(
        b"{\"protocol_version\":1,\"request_id\":1.0,\"method\":\"get_capabilities\"}\n",
    );
    input.extend_from_slice(b"{\"protocol_version\":1,\"request_id\":9007199254740992,\"method\":\"get_capabilities\"}\n");
    input.extend_from_slice(b"{\"a\":NaN}\n");
    input.extend_from_slice(b"\xff\xfe{}\n");
    input.extend_from_slice(b"{\"s\":\"\xc3\x28\"}\n"); // invalid UTF-8 inside a string
    input.extend_from_slice(b"   \r\n\n"); // blank lines are skipped
    input.extend_from_slice(req(10, "get_capabilities").as_bytes());
    let f = run(&input);
    assert_eq!(f.len(), 10);
    let reasons: Vec<&str> = f[..9].iter().map(reason).collect();
    assert_eq!(
        reasons,
        [
            "malformed_frame",
            "malformed_frame",
            "bad_request_id",
            "bad_request_id",
            "bad_request_id",
            "bad_request_id",
            "malformed_frame",
            "malformed_frame",
            "malformed_frame"
        ]
    );
    assert!(
        f[..9]
            .iter()
            .all(|x| x["request_id"].is_null() && x["error"]["code"] == "PROTOCOL_ERROR")
    );
    assert_eq!(f[7]["error"]["message"], "Frame is not valid UTF-8.");
    assert_eq!(f[9]["result"]["protocol_version"], 1);
}

#[test]
fn oversize_frames_are_discarded_without_holding_them() {
    let limit = 8 * 1024 * 1024;
    let mut input = Vec::new();
    input.extend(std::iter::repeat_n(b'x', limit + 1));
    input.push(b'\n');
    // Exactly at the limit is a frame (here: valid JSON padded with spaces).
    let mut at = req(2, "get_capabilities").into_bytes();
    at.pop();
    at.resize(limit, b' ');
    input.extend_from_slice(&at);
    input.push(b'\n');
    // \r counts toward the limit before it is stripped.
    let mut cr = req(3, "get_capabilities").into_bytes();
    cr.pop();
    cr.resize(limit, b' ');
    input.extend_from_slice(&cr);
    input.extend_from_slice(b"\r\n");
    input.extend_from_slice(req(4, "get_capabilities").as_bytes());
    let f = run(&input);
    assert_eq!(f.len(), 4);
    assert_eq!(reason(&f[0]), "frame_too_large");
    assert!(f[0]["request_id"].is_null());
    assert_eq!(f[0]["error"]["details"]["limit"], limit);
    assert_eq!(f[1]["request_id"], 2);
    assert!(f[1]["result"].is_object());
    assert_eq!(reason(&f[2]), "frame_too_large");
    assert_eq!(f[3]["request_id"], 4);
}

#[test]
fn oversize_at_end_of_input_ends_the_stream() {
    let lim = Limits {
        max_frame: 64,
        ..Limits::default()
    };
    let mut input = req(1, "get_capabilities").into_bytes();
    input.extend(std::iter::repeat_n(b'y', 200));
    let (f, status) = run_with(&input, vec![5, 1, 13], lim);
    assert_eq!(status, 0);
    assert_eq!(f.len(), 2);
    assert_eq!(reason(&f[1]), "frame_too_large");
}

#[test]
fn truncated_final_frame_is_reported_and_ends_the_connection() {
    let mut input = req(1, "get_capabilities").into_bytes();
    input.extend_from_slice(b"{\"protocol_version\":1,\"request_id\":2,\"meth");
    let f = run(&input);
    assert_eq!(f.len(), 2);
    assert!(f[1]["request_id"].is_null());
    assert_eq!(reason(&f[1]), "truncated_frame");
    assert_eq!(
        f[1]["error"]["message"],
        "Input ended in the middle of a frame."
    );
}

#[test]
fn concatenated_frames_in_one_write() {
    let input: String = (1..=50).map(|i| req(i, "get_capabilities")).collect();
    let f = run(input.as_bytes());
    assert_eq!(f.len(), 50);
    for (i, x) in f.iter().enumerate() {
        assert_eq!(x["request_id"], i as u64 + 1);
    }
}

#[test]
fn arbitrary_byte_splits_give_identical_answers() {
    let mut input = Vec::new();
    for i in 1..=6 {
        input.extend_from_slice(
            req(
                i,
                if i % 2 == 0 {
                    "nope"
                } else {
                    "get_capabilities"
                },
            )
            .as_bytes(),
        );
    }
    input.extend_from_slice("{\"protocol_version\":1,\"request_id\":7,\"method\":\"open_document\",\"params\":{\"source_path\":\"/ünï/çödé İ.pdf\"}}\r\n".as_bytes());
    input.extend_from_slice(b"garbage\n");
    let (want, _) = run_with(&input, vec![usize::MAX], Limits::default());
    // Deterministic pseudo-random split patterns, including single bytes inside UTF-8 sequences.
    let mut seed: u64 = 0x9e3779b97f4a7c15;
    for _ in 0..200 {
        let sizes: Vec<usize> = (0..17)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % 23) as usize + 1
            })
            .collect();
        let (got, status) = run_with(&input, sizes.clone(), Limits::default());
        assert_eq!(status, 0);
        assert_eq!(got, want, "split pattern {sizes:?}");
    }
    for n in 1..=3 {
        let (got, _) = run_with(&input, vec![n], Limits::default());
        assert_eq!(got, want);
    }
}

#[test]
fn frame_reader_bounds() {
    let mut r = FrameReader::new(BufReader::new(&b"ab\r\r\ncd\n\nlong-line\nx"[..]), 4);
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Line(b"ab".to_vec())));
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Line(b"cd".to_vec())));
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Line(Vec::new())));
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Oversized));
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Truncated));
    assert_eq!(r.next_frame().unwrap(), None);
    // "ab\r\r" is 4 bytes before the newline: at the limit, a frame.
    let mut r = FrameReader::new(BufReader::new(&b"abcd\r\n"[..]), 4);
    assert_eq!(r.next_frame().unwrap(), Some(Frame::Oversized));
    assert_eq!(r.next_frame().unwrap(), None);
}

#[test]
fn envelope_rules() {
    let lines = [
        r#"{"protocol_version":1,"request_id":1,"method":"get_capabilities","sesion_id":"x"}"#,
        r#"{"protocol_version":1,"request_id":2,"method":"get_capabilities","session_id":"s"}"#,
        r#"{"protocol_version":1,"request_id":3,"method":"read_resource","params":{"handle":"r_1"}}"#,
        r#"{"protocol_version":1,"request_id":4,"method":"apply_edit","session_id":"s","params":{"command":{}}}"#,
        r#"{"protocol_version":1,"request_id":5,"method":"get_capabilities","expected_revision":0}"#,
        r#"{"protocol_version":1,"request_id":6,"method":"apply_edit","session_id":"s","expected_revision":0,"priority":"visible","params":{"command":{}}}"#,
        r#"{"protocol_version":1,"request_id":7,"method":"get_capabilities","params":[]}"#,
        r#"{"protocol_version":1,"request_id":8,"method":"get_capabilities","params":{"x":1}}"#,
        r#"{"protocol_version":1,"request_id":9,"method":"apply_edit","session_id":"s","expected_revision":0,"params":{"command":{"kind":"bogus"}}}"#,
        r#"{"protocol_version":1,"request_id":10,"method":"apply_edit","session_id":"s","expected_revision":0,"params":{"command":{"kind":"text.replace","page":0,"x":1,"y":true,"new_text":"a"}}}"#,
        r#"{"protocol_version":1,"request_id":11,"method":"apply_edit","session_id":"s","expected_revision":0,"params":{"command":{"kind":"page.rotate","pages":[0],"degrees":90,"layout":"L"}}}"#,
        r#"{"protocol_version":1,"request_id":12,"method":"read_resource","session_id":"s","params":{"handle":"r_1"}}"#,
        r#"{"protocol_version":1,"request_id":13,"method":"release_resource","session_id":"s","params":{"handle":"r_1"}}"#,
        r#"{"protocol_version":1,"request_id":14,"method":"cancel_request","params":{"request_id":12}}"#,
        r#"{"protocol_version":1,"request_id":15,"method":"cancel_request","params":{"request_id":999}}"#,
        r#"{"protocol_version":1,"request_id":16,"method":"render_page","session_id":"s","params":{"page_no":0,"tile":[1]}}"#,
        r#"{"protocol_version":1,"request_id":17,"method":"close_document","session_id":"s","params":{"disposition":"keep"}}"#,
        r#"{"protocol_version":1,"request_id":18,"method":"read_resource","session_id":"s","params":{"handle":"r_1","offset":-1}}"#,
        r#"{"protocol_version":1,"request_id":19,"method":"get_state","session_id":""}"#,
    ];
    let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let f = run(input.as_bytes());
    let e = |i: usize| {
        (
            f[i]["error"]["code"].as_str().unwrap_or("-"),
            reason(&f[i]),
            f[i]["error"]["message"].as_str().unwrap_or("-"),
        )
    };
    assert_eq!(
        e(0),
        (
            "PROTOCOL_ERROR",
            "protocol_error",
            "Unknown envelope field 'sesion_id'."
        )
    );
    assert_eq!(
        e(1),
        (
            "PROTOCOL_ERROR",
            "protocol_error",
            "get_capabilities does not take a session_id."
        )
    );
    assert_eq!(
        e(2),
        (
            "PROTOCOL_ERROR",
            "protocol_error",
            "read_resource needs a session_id."
        )
    );
    assert_eq!(
        e(3).2,
        "apply_edit needs expected_revision, a non-negative integer."
    );
    assert_eq!(e(4).2, "get_capabilities does not take expected_revision.");
    assert_eq!(
        e(5).2,
        "priority is accepted only on reads, as one of edit, visible, prepare, adjacent, thumb."
    );
    assert_eq!(e(6).2, "params must be an object.");
    assert_eq!(
        e(7),
        (
            "INVALID_ARGUMENT",
            "invalid_request",
            "get_capabilities params has no field 'x'."
        )
    );
    assert_eq!(
        e(8),
        (
            "INVALID_ARGUMENT",
            "unknown_command",
            "Unknown edit kind 'bogus'."
        )
    );
    assert_eq!(
        e(9),
        (
            "INVALID_ARGUMENT",
            "invalid_request",
            "text.replace command field 'y' is not a finite number."
        )
    );
    assert_eq!(
        e(10),
        (
            "UNAVAILABLE",
            "no_service",
            "No editor service is available in this worker."
        )
    );
    assert_eq!(
        e(11),
        (
            "VERSION_GONE",
            "resource_expired",
            "That resource is no longer held; request the data again."
        )
    );
    assert_eq!(f[12]["result"], json!({"released": false}));
    assert_eq!(
        f[13]["result"],
        json!({"request_id": 12, "state": "finished"})
    );
    assert_eq!(
        f[14]["result"],
        json!({"request_id": 999, "state": "unknown"})
    );
    assert_eq!(e(15).2, "tile must be two integers, [col, row].");
    assert_eq!(
        e(16).2,
        "disposition must be one of require_clean, discard, backup."
    );
    assert_eq!(e(17).2, "offset must not be negative.");
    assert_eq!(e(18).2, "get_state needs a session_id.");
}

#[test]
fn request_id_retries() {
    let a = r#"{"protocol_version":1,"request_id":5,"method":"get_capabilities"}"#;
    let a_reordered = r#"{"method":"get_capabilities","request_id":5,"protocol_version":1}"#;
    let changed = r#"{"protocol_version":1,"request_id":5,"method":"nope"}"#;
    let lower = r#"{"protocol_version":1,"request_id":3,"method":"get_capabilities"}"#;
    let input = format!("{a}\n{a_reordered}\n{changed}\n{lower}\n");
    let f = run(input.as_bytes());
    assert_eq!(f.len(), 4);
    assert!(f[0].get("replayed").is_none());
    assert_eq!(f[1]["replayed"], true);
    assert_eq!(f[1]["result"], f[0]["result"]);
    assert_eq!(reason(&f[2]), "changed_payload");
    assert_eq!(f[2]["error"]["details"]["duplicate"], true);
    assert_eq!(reason(&f[3]), "expired_request_id");
    assert_eq!(
        f[3]["error"]["details"],
        json!({"high_water": 5, "duplicate": true})
    );
}

#[test]
fn result_cache_is_bounded() {
    let lim = Limits {
        result_cache: 2,
        ..Limits::default()
    };
    let input = [
        req(1, "nope"),
        req(2, "nope"),
        req(3, "nope"),
        req(1, "nope"),
        req(3, "nope"),
    ]
    .concat();
    let (f, _) = run_with(input.as_bytes(), vec![usize::MAX], lim);
    assert_eq!(reason(&f[3]), "expired_request_id");
    assert_eq!(f[4]["replayed"], true);
}

#[test]
fn shutdown_is_answered_last_and_stops_reading() {
    let input = [
        req(1, "get_capabilities"),
        req(2, "shutdown"),
        req(3, "get_capabilities"),
    ]
    .concat();
    let f = run(input.as_bytes());
    assert_eq!(f.len(), 2);
    assert_eq!(
        f[1],
        json!({"protocol_version": 1, "request_id": 2, "result": {"ok": true}})
    );
}

#[test]
fn clean_eof_without_frames() {
    assert!(run(b"").is_empty());
    assert!(run(b"\n\n  \n").is_empty());
}

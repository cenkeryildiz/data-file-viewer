//! The command layer seam: what the worker hands to `Engine::call`, replayed from the D1.10
//! reference fixtures (`tests/migration/schema/fixtures`). An available recording engine
//! stands in for the native one, so the routing is tested without any PDF operation.

use dfv_pdf_protocol::methods::{Kind, lookup};
use dfv_pdf_protocol::{Call, Engine, Limits, Outcome, Worker};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::io::BufReader;
use std::path::PathBuf;

/// One `Engine::call`, as received.
#[derive(Debug, PartialEq)]
struct Seen {
    method: String,
    session_id: Option<String>,
    expected_revision: Option<u64>,
    params: Map<String, Value>,
}

struct Recording {
    calls: Vec<Seen>,
}

impl Engine for Recording {
    fn available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({"name": "recording"})
    }
    fn call(&mut self, call: Call<'_>) -> Outcome {
        self.calls.push(Seen {
            method: call.method.to_owned(),
            session_id: call.session_id.map(str::to_owned),
            expected_revision: call.expected_revision,
            params: call.params.clone(),
        });
        Ok(br#"{"recorded":true}"#.to_vec())
    }
}

/// The D1.10 fixtures, from the Kod checkout this workspace lives in, or `DFV_PDF_FIXTURES`.
fn fixtures_dir() -> PathBuf {
    std::env::var_os("DFV_PDF_FIXTURES")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../Python/pdf_creator/tests/migration/schema/fixtures")
        })
}

/// Every connection's `send` frames (raw-byte steps are transport tests, not calls).
fn connections() -> Vec<(String, Vec<(Value, bool)>)> {
    let dir = fixtures_dir();
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("D1.10 fixtures at {}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    names.sort();
    let mut out = Vec::new();
    for path in names {
        let fixture: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let Some(conns) = fixture["connections"].as_array() else {
            continue;
        };
        for (i, conn) in conns.iter().enumerate() {
            let sends = conn["steps"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|s| {
                    let send = s.get("send")?;
                    Some((send.clone(), s["worker_valid"].as_bool().unwrap_or(false)))
                })
                .collect();
            let name = path.file_stem().unwrap().to_string_lossy();
            out.push((format!("{name}#{i} ({})", conn["worker"]), sends));
        }
    }
    out
}

/// The calls the worker must make for `sends`: valid, new request ids, engine kinds, sessions
/// not yet closed (a repeated close still reaches the engine), stopping at shutdown.
fn expected_calls(sends: &[(Value, bool)]) -> Vec<Seen> {
    let mut hwm = 0;
    let mut closed = HashSet::new();
    let mut calls = Vec::new();
    for (send, valid) in sends {
        let Some(rid) = send["request_id"].as_u64().filter(|r| *r >= 1) else {
            continue;
        };
        if rid <= hwm {
            continue;
        }
        hwm = rid;
        if !valid {
            continue;
        }
        let method = send["method"].as_str().unwrap();
        let spec = lookup(method).unwrap();
        if spec.kind == Kind::Shutdown {
            break;
        }
        if spec.kind == Kind::Inline || method == "get_capabilities" {
            continue;
        }
        let sid = send["session_id"].as_str().map(str::to_owned);
        if let Some(s) = &sid
            && closed.contains(s)
            && method != "close_document"
        {
            continue;
        }
        if method == "close_document"
            && let Some(s) = &sid
        {
            closed.insert(s.clone());
        }
        calls.push(Seen {
            method: method.to_owned(),
            session_id: sid,
            expected_revision: send["expected_revision"].as_u64(),
            params: send["params"].as_object().cloned().unwrap_or_default(),
        });
    }
    calls
}

fn replay(sends: &[(Value, bool)]) -> (Vec<Seen>, Vec<Value>) {
    let input: String = sends.iter().map(|(s, _)| format!("{s}\n")).collect();
    let mut worker = Worker::new(
        Recording { calls: Vec::new() },
        Vec::new(),
        Limits::default(),
    );
    assert_eq!(worker.serve(BufReader::new(input.as_bytes())), 0);
    let (engine, out) = worker.into_parts();
    let frames = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (engine.calls, frames)
}

#[test]
fn fixture_requests_reach_the_command_layer_exactly_as_sent() {
    let conns = connections();
    assert!(conns.len() >= 6, "D1.10 fixtures missing: {}", conns.len());
    let mut total = 0;
    let mut methods = HashSet::new();
    for (name, sends) in &conns {
        let (calls, _) = replay(sends);
        let want = expected_calls(sends);
        assert_eq!(calls, want, "{name}");
        total += calls.len();
        methods.extend(calls.into_iter().map(|c| c.method));
    }
    // The fixtures exercise sessions, reads, mutations with revisions and closes.
    assert!(total >= 30, "only {total} engine calls replayed");
    for m in [
        "open_document",
        "render_page",
        "apply_edit",
        "undo",
        "close_document",
    ] {
        assert!(methods.contains(m), "no fixture call to {m}: {methods:?}");
    }
}

#[test]
fn fixture_answers_carry_the_engine_result_and_never_skip_a_request() {
    for (name, sends) in &connections() {
        let (calls, frames) = replay(sends);
        // A replayed duplicate repeats a stored answer without a new call.
        let recorded = frames
            .iter()
            .filter(|f| f["result"] == json!({"recorded": true}) && f.get("replayed").is_none())
            .count();
        assert_eq!(recorded, calls.len(), "{name}: one answer per engine call");
        for f in &frames {
            assert_eq!(f["protocol_version"], 1, "{name}: {f}");
            assert!(
                f.get("result").is_some() != f.get("error").is_some(),
                "{name}: exactly one of result/error: {f}"
            );
        }
    }
}

fn frame(v: Value) -> String {
    format!("{v}\n")
}

#[test]
fn closed_session_is_refused_before_the_engine_but_close_repeats() {
    let sid = "s_000000000000000000000001";
    let input = [
        frame(json!({"protocol_version":1,"request_id":1,"method":"close_document","session_id":sid,"params":{"disposition":"discard"}})),
        frame(json!({"protocol_version":1,"request_id":2,"method":"get_state","session_id":sid})),
        frame(json!({"protocol_version":1,"request_id":3,"method":"close_document","session_id":sid,"params":{"disposition":"discard"}})),
        frame(json!({"protocol_version":1,"request_id":4,"method":"undo","session_id":sid,"expected_revision":7,"params":{"change_id":"ch_00000003_3"}})),
    ]
    .concat();
    let mut worker = Worker::new(
        Recording { calls: Vec::new() },
        Vec::new(),
        Limits::default(),
    );
    assert_eq!(worker.serve(BufReader::new(input.as_bytes())), 0);
    let (engine, out) = worker.into_parts();
    let methods: Vec<_> = engine.calls.iter().map(|c| c.method.as_str()).collect();
    assert_eq!(methods, ["close_document", "close_document"]);
    let frames: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(frames[1]["error"]["reason"], "session_closed");
    assert_eq!(frames[3]["error"]["reason"], "session_closed");
}

#[test]
fn revision_reaches_the_engine_and_capabilities_do_not() {
    let sid = "s_000000000000000000000001";
    let input = [
        frame(json!({"protocol_version":1,"request_id":1,"method":"get_capabilities"})),
        frame(json!({"protocol_version":1,"request_id":2,"method":"undo","session_id":sid,"expected_revision":7,"params":{"change_id":"ch_00000003_3"}})),
    ]
    .concat();
    let mut worker = Worker::new(
        Recording { calls: Vec::new() },
        Vec::new(),
        Limits::default(),
    );
    assert_eq!(worker.serve(BufReader::new(input.as_bytes())), 0);
    let (engine, out) = worker.into_parts();
    assert_eq!(
        engine.calls,
        [Seen {
            method: "undo".into(),
            session_id: Some(sid.into()),
            expected_revision: Some(7),
            params: json!({"change_id": "ch_00000003_3"})
                .as_object()
                .unwrap()
                .clone(),
        }]
    );
    let first: Value =
        serde_json::from_str(String::from_utf8(out).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(first["result"]["service_available"], true);
    assert_eq!(first["result"]["engine"], json!({"name": "recording"}));
}

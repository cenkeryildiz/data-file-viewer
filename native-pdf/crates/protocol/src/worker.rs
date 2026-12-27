//! One protocol v1 connection (ENGINE_HOST_CONTRACT.md §2–§4, §6), ported from
//! `pdf_worker.Worker`: validation order, refusal codes/reasons/messages, request-id
//! high-water mark and retry cache, and orderly end of input.
//!
//! Engine calls and resource reads run serially on this thread. No operation is in flight
//! when the next frame is read: input-pipe backpressure replaces an application work queue.
//! Cancellation therefore reports only finished/unknown requests; interruptible native work
//! needs a later execution-lane implementation and is not claimed by this transport.

use crate::errors::*;
use crate::execution::ExecutionControl;
use crate::framing::{Frame, FrameReader, is_blank};
use crate::methods::{self, Kind, Method, NEEDS_REVISION, PRIORITIES};
use crate::pyfmt::fingerprint;
use crate::resources::Resources;
use serde_json::{Map, Value, json};
use std::collections::{HashSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

pub const PROTOCOL_VERSION: u64 = 1;
pub const SUPPORTED_VERSIONS: [u64; 1] = [1];
pub const MAX_FRAME_BYTES: usize = 8 << 20;
pub const CHUNK_BYTES: usize = 256 << 10;
pub const INLINE_RESULT_BYTES: usize = 256 << 10;
pub const RESULT_CACHE: usize = 128;
pub const MAX_QUEUED: usize = 64;
pub const MAX_SESSION_READS: usize = 4;
pub const RESOURCE_MAX_BYTES: usize = 256 << 20;
pub const RESOURCE_MAX_COUNT: usize = 256;
/// JSON numbers a JavaScript host can hold exactly.
pub const MAX_REQUEST_ID: u64 = (1 << 53) - 1;

/// One validated engine request, as the command layer receives it. Envelope and parameter
/// validation, admission and the session-closed check have already happened in the worker.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    pub method: &'static str,
    /// The wire request id, for an engine's outcome journal. Never a replay key: retries of
    /// one id are answered by the worker's result cache without reaching the engine.
    pub request_id: Option<u64>,
    pub session_id: Option<&'a str>,
    pub expected_revision: Option<u64>,
    pub params: &'a Map<String, Value>,
}

/// Immutable engine bytes handed to the worker for session-owned resource transport.
#[derive(Debug)]
pub struct BinaryResult {
    pub data: Vec<u8>,
    pub mime: String,
    pub version: Option<String>,
}

#[derive(Debug)]
pub enum EngineResult {
    Json(Vec<u8>),
    Binary(BinaryResult),
}

/// The answer to an engine method that this build routes nowhere.
pub fn not_implemented(method: &str) -> ErrorBody {
    ErrorBody::new(
        UNAVAILABLE,
        format!("This engine has no {method} operation."),
    )
    .reason("not_implemented")
    .detail("operation", json!(method))
}

/// What sits behind the transport: no engine, or adapters over the pinned pdfcraft crates.
pub trait ConcurrentControl: Send + Sync {
    /// Opt-in controls over plain shared job state only. Never access native documents here.
    fn call(&self, call: Call<'_>) -> Option<Outcome>;
}

pub trait Engine {
    /// `service_available`: false means every engine method is `UNAVAILABLE` / `no_service`.
    fn available(&self) -> bool;
    /// The `engine` member of `get_capabilities` (null when unavailable). This, with
    /// `service_available`, is where a build states what it implements: the top-level
    /// `methods` / `edit_kinds` are the protocol v1 wire allowlist, as in the reference.
    fn capabilities(&self) -> Value;
    fn concurrent_control(&self) -> Option<Arc<dyn ConcurrentControl>> {
        None
    }
    /// One cooperative background slice on the same native lane. Returns whether work remains.
    fn background_step(&mut self, _control: &ExecutionControl) -> bool {
        false
    }
    fn has_background(&self) -> bool {
        false
    }
    /// `document_changed` event bodies published since the last call, in publication order.
    /// The worker numbers and writes them before the terminal response of the request that
    /// published them (ENGINE_HOST_CONTRACT.md §9/§10: the event always comes first).
    fn take_events(&mut self) -> Vec<Value> {
        Vec::new()
    }
    /// The command layer: answer one validated engine method (never `get_capabilities`, which
    /// the worker answers). The result is the JSON `result` member, serialized.
    fn call(&mut self, call: Call<'_>) -> Outcome {
        Err(not_implemented(call.method))
    }
    /// Binary-producing methods opt in; ordinary methods continue through `call`.
    fn call_binary(&mut self, _call: Call<'_>) -> Option<Result<BinaryResult, ErrorBody>> {
        None
    }
    /// Controlled lane execution. Implementations may stop reads cooperatively; writes
    /// decide their own publication outcome and must never be falsely rolled back.
    fn execute(
        &mut self,
        call: Call<'_>,
        control: &ExecutionControl,
    ) -> Result<EngineResult, ErrorBody> {
        control.check()?;
        if let Some(binary) = self.call_binary(call) {
            binary.map(EngineResult::Binary)
        } else {
            self.call(call).map(EngineResult::Json)
        }
    }
    /// End-of-input/shutdown releases owned sessions even when the caller retains the worker.
    fn shutdown(&mut self) {}
}

/// No engine: the transport and discovery only. `service_available: false` and `engine: null`
/// say that no PDF operation exists (the reference worker's no-service mode).
pub struct NoEngine;

impl Engine for NoEngine {
    fn available(&self) -> bool {
        false
    }
    fn capabilities(&self) -> Value {
        Value::Null
    }
}

/// Bounds a test may shrink, as the reference's constructor arguments.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_frame: usize,
    pub result_cache: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_frame: MAX_FRAME_BYTES,
            result_cache: RESULT_CACHE,
        }
    }
}

pub type Outcome = Result<Vec<u8>, ErrorBody>;
/// A request that passed envelope and parameter validation.
pub(crate) type Validated = (
    &'static Method,
    Option<String>,
    Option<u64>,
    Map<String, Value>,
);

pub struct Worker<E: Engine, W: Write> {
    pub(crate) engine: E,
    out: W,
    pub(crate) limits: Limits,
    pub(crate) hwm: u64,
    pub(crate) terminal: VecDeque<(u64, String, Vec<u8>)>,
    pub(crate) closed: HashSet<String>,
    pub(crate) resources: Resources,
    pub(crate) host_gone: bool,
    pub(crate) event_seq: u64,
    diag: Box<dyn FnMut(&str)>,
}

enum Handled {
    Continue,
    Shutdown(u64, String),
}

impl<E: Engine, W: Write> Worker<E, W> {
    pub fn new(engine: E, out: W, limits: Limits) -> Self {
        Self {
            engine,
            out,
            limits,
            hwm: 0,
            terminal: VecDeque::new(),
            closed: HashSet::new(),
            resources: Resources::new(RESOURCE_MAX_BYTES, RESOURCE_MAX_COUNT),
            host_gone: false,
            event_seq: 0,
            diag: Box::new(|line| eprintln!("pdf_worker: {line}")),
        }
    }

    /// Construction-time resource budgets (tests may shrink them without changing framing).
    pub fn with_resource_limits(mut self, max_bytes: usize, max_count: usize) -> Self {
        self.resources = Resources::new(max_bytes, max_count);
        self
    }

    pub fn resource_report(&self) -> Value {
        self.resources.report()
    }

    pub fn into_output(self) -> W {
        self.out
    }

    /// The engine and the output, for a caller that inspects both after serving.
    pub fn into_parts(self) -> (E, W) {
        (self.engine, self.out)
    }

    /// Read and answer frames until end of input or `shutdown`. Returns the exit status.
    pub fn serve<R: BufRead>(&mut self, input: R) -> i32 {
        let mut frames = FrameReader::new(input, self.limits.max_frame);
        let mut shutdown = None;
        loop {
            let frame = match frames.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => {
                    (self.diag)(&format!(
                        "WARNING input failed ({:?}); shutting down",
                        e.kind()
                    ));
                    break;
                }
            };
            match frame {
                Frame::Oversized => {
                    let e = ErrorBody::new(
                        PROTOCOL_ERROR,
                        "Frame exceeds the size limit and was discarded.",
                    )
                    .reason("frame_too_large")
                    .detail("limit", json!(self.limits.max_frame));
                    self.write_error(None, &e);
                }
                Frame::Truncated => {
                    let e = ErrorBody::new(PROTOCOL_ERROR, "Input ended in the middle of a frame.")
                        .reason("truncated_frame");
                    self.write_error(None, &e);
                    break;
                }
                Frame::Line(raw) => {
                    if is_blank(&raw) {
                        continue;
                    }
                    match catch_unwind(AssertUnwindSafe(|| self.handle(&raw))) {
                        Ok(Handled::Continue) => {}
                        Ok(Handled::Shutdown(rid, fp)) => {
                            shutdown = Some((rid, fp));
                            break;
                        }
                        Err(_) => {
                            (self.diag)("ERROR worker frame raised a panic");
                            let e = ErrorBody::new(
                                INTERNAL,
                                "The worker failed to handle a frame (panic).",
                            );
                            self.write_error(None, &e);
                        }
                    }
                }
            }
            if self.host_gone {
                break;
            }
        }
        // All calls are serialized on this thread. Release owned sessions before acknowledging shutdown.
        self.resources.clear();
        self.engine.shutdown();
        if let Some((rid, fp)) = shutdown {
            self.finish(rid, &fp, Ok(br#"{"ok":true}"#.to_vec()));
        }
        0
    }

    fn handle(&mut self, raw: &[u8]) -> Handled {
        let (msg, rid, fp) = match decode(raw) {
            Ok(request) => request,
            Err(e) => {
                self.write_error(None, &e);
                return Handled::Continue;
            }
        };
        if rid <= self.hwm {
            self.duplicate(rid, &fp);
            return Handled::Continue;
        }
        self.hwm = rid;

        let (spec, sid, rev, params) = match self.validate(&msg) {
            Ok(v) => v,
            Err(e) => {
                self.finish(rid, &fp, Err(e));
                return Handled::Continue;
            }
        };
        match spec.kind {
            Kind::Inline => {
                let outcome = self.inline(spec.name, sid.as_deref(), &params);
                self.finish(rid, &fp, outcome);
            }
            Kind::Shutdown => return Handled::Shutdown(rid, fp),
            _ => {
                let outcome = self.admit_and_run(rid, spec, sid.as_deref(), rev, &params);
                let events = self.engine.take_events();
                self.write_events(events);
                self.finish(rid, &fp, outcome);
            }
        }
        Handled::Continue
    }

    pub(crate) fn duplicate(&mut self, rid: u64, fp: &str) {
        let frame = match self.terminal.iter().find(|(r, _, _)| *r == rid) {
            Some((_, stored_fp, stored)) if stored_fp == fp => {
                let mut f = br#"{"replayed":true,"#.to_vec();
                f.extend_from_slice(&stored[1..]);
                f
            }
            Some(_) => error_frame(
                Some(rid),
                &ErrorBody::new(PROTOCOL_ERROR, "request_id was used by a different request.")
                    .reason("changed_payload")
                    .detail("duplicate", json!(true)),
            ),
            None => error_frame(
                Some(rid),
                &ErrorBody::new(
                    PROTOCOL_ERROR,
                    "request_id is not above the last one seen and is no longer remembered; send a new id.",
                )
                .reason("expired_request_id")
                .detail("high_water", json!(self.hwm))
                .detail("duplicate", json!(true)),
            ),
        };
        self.write_raw(&frame);
    }

    pub(crate) fn validate(&self, msg: &Map<String, Value>) -> Result<Validated, ErrorBody> {
        const ENVELOPE: [&str; 7] = [
            "protocol_version",
            "request_id",
            "method",
            "session_id",
            "expected_revision",
            "params",
            "priority",
        ];
        let mut unknown: Vec<&String> = msg
            .keys()
            .filter(|k| !ENVELOPE.contains(&k.as_str()))
            .collect();
        unknown.sort();
        if let Some(first) = unknown.first() {
            return Err(ErrorBody::new(
                PROTOCOL_ERROR,
                format!("Unknown envelope field {}.", crate::pyfmt::str_repr(first)),
            )
            .detail("field", json!(first)));
        }
        let version = msg.get("protocol_version");
        let supported = version
            .and_then(Value::as_u64)
            .is_some_and(|v| SUPPORTED_VERSIONS.contains(&v));
        if !supported {
            let got = match version {
                Some(v @ (Value::Number(_) | Value::String(_) | Value::Bool(_))) => v.clone(),
                _ => Value::Null,
            };
            return Err(
                ErrorBody::new(PROTOCOL_ERROR, "Unsupported protocol_version.")
                    .reason("unsupported_version")
                    .detail("supported", json!(SUPPORTED_VERSIONS))
                    .detail("got", got),
            );
        }
        let method = msg.get("method");
        let Some(spec) = method.and_then(Value::as_str).and_then(methods::lookup) else {
            return Err(ErrorBody::new(PROTOCOL_ERROR, "Unknown method.")
                .reason("unknown_method")
                .detail(
                    "method",
                    method
                        .filter(|m| m.is_string())
                        .cloned()
                        .unwrap_or(Value::Null),
                ));
        };
        let name = spec.name;

        let sid = msg.get("session_id");
        let sid = if spec.session {
            match sid.and_then(Value::as_str) {
                Some(s) if (1..=256).contains(&s.chars().count()) => Some(s.to_owned()),
                _ => {
                    return Err(ErrorBody::new(
                        PROTOCOL_ERROR,
                        format!("{name} needs a session_id."),
                    ));
                }
            }
        } else if sid.is_some() {
            return Err(ErrorBody::new(
                PROTOCOL_ERROR,
                format!("{name} does not take a session_id."),
            ));
        } else {
            None
        };

        let rev = msg.get("expected_revision");
        if NEEDS_REVISION.contains(&name) {
            if !rev.is_some_and(|r| r.is_u64()) {
                return Err(ErrorBody::new(
                    PROTOCOL_ERROR,
                    format!("{name} needs expected_revision, a non-negative integer."),
                ));
            }
        } else if rev.is_some() {
            return Err(ErrorBody::new(
                PROTOCOL_ERROR,
                format!("{name} does not take expected_revision."),
            ));
        }

        if let Some(p) = msg.get("priority") {
            let ok = spec.kind == Kind::Read && p.as_str().is_some_and(|s| PRIORITIES.contains(&s));
            if !ok {
                return Err(ErrorBody::new(
                    PROTOCOL_ERROR,
                    format!(
                        "priority is accepted only on reads, as one of {}.",
                        PRIORITIES.join(", ")
                    ),
                )
                .detail("allowed", json!(PRIORITIES)));
            }
        }

        let params = match msg.get("params") {
            None => Map::new(),
            Some(Value::Object(p)) => p.clone(),
            Some(_) => return Err(ErrorBody::new(PROTOCOL_ERROR, "params must be an object.")),
        };
        methods::check_fields(spec.schema, &params, &format!("{name} params"))?;
        methods::check_extra(spec.extra, &params)?;
        Ok((spec, sid, rev.and_then(Value::as_u64), params))
    }

    pub(crate) fn inline(
        &mut self,
        method: &str,
        session: Option<&str>,
        params: &Map<String, Value>,
    ) -> Outcome {
        match method {
            "cancel_request" => {
                let target = params.get("request_id").cloned().unwrap_or(Value::Null);
                let known = target
                    .as_u64()
                    .is_some_and(|t| self.terminal.iter().any(|(r, _, _)| *r == t));
                let state = if known { "finished" } else { "unknown" };
                Ok(json!({"request_id": target, "state": state})
                    .to_string()
                    .into_bytes())
            }
            "read_resource" => self
                .resources
                .read(
                    session.unwrap_or(""),
                    params.get("handle").and_then(Value::as_str).unwrap_or(""),
                    params.get("offset").and_then(Value::as_u64).unwrap_or(0),
                    params
                        .get("length")
                        .and_then(Value::as_u64)
                        .unwrap_or(CHUNK_BYTES as u64),
                    CHUNK_BYTES,
                )
                .map(|v| v.to_string().into_bytes()),
            "release_resource" => Ok(json!({"released": self.resources.release(
                session.unwrap_or(""),
                params.get("handle").and_then(Value::as_str).unwrap_or(""),
            )})
            .to_string()
            .into_bytes()),
            other => unreachable!("inline method {other} has no handler"),
        }
    }

    fn admit_and_run(
        &mut self,
        rid: u64,
        spec: &'static Method,
        sid: Option<&str>,
        rev: Option<u64>,
        params: &Map<String, Value>,
    ) -> Outcome {
        if !self.engine.available() && spec.name != "get_capabilities" {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "No editor service is available in this worker.",
            )
            .reason("no_service"));
        }
        if let Some(s) = sid
            && self.closed.contains(s)
            && spec.name != "close_document"
        {
            return Err(ErrorBody::new(SESSION_CLOSED, "That session is closed.")
                .reason("session_closed")
                .detail("session_id", json!(s)));
        }
        if spec.name == "get_capabilities" {
            return Ok(self.capabilities().to_string().into_bytes());
        }
        let call = Call {
            method: spec.name,
            request_id: Some(rid),
            session_id: sid,
            expected_revision: rev,
            params,
        };
        let result = if let Some(binary) = self.engine.call_binary(call) {
            binary.map(EngineResult::Binary)
        } else {
            self.engine.call(call).map(EngineResult::Json)
        };
        self.package_result(spec, sid, params, result)
    }

    pub(crate) fn package_result(
        &mut self,
        spec: &'static Method,
        sid: Option<&str>,
        params: &Map<String, Value>,
        result: Result<EngineResult, ErrorBody>,
    ) -> Outcome {
        match result? {
            EngineResult::Binary(binary) => {
                let session = sid.ok_or_else(|| {
                    ErrorBody::new(
                        INTERNAL,
                        "The service returned bytes with no session to own them.",
                    )
                })?;
                let version = binary.version.filter(|v| !v.is_empty()).or_else(|| {
                    params
                        .get("version")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                });
                let descriptor = self
                    .resources
                    .add(session, binary.data, binary.mime, version)?;
                Ok(json!({"resource":descriptor}).to_string().into_bytes())
            }
            EngineResult::Json(encoded) => {
                if spec.name == "close_document"
                    && let Some(s) = sid
                {
                    self.closed.insert(s.to_owned());
                    self.resources.drop_session(s);
                }
                if encoded.len() > INLINE_RESULT_BYTES {
                    let session = sid.ok_or_else(|| {
                        ErrorBody::new(INTERNAL, "The answer is too large to send.")
                            .detail("length", json!(encoded.len()))
                    })?;
                    let descriptor =
                        self.resources
                            .add(session, encoded, "application/json".into(), None)?;
                    Ok(json!({"resource":descriptor}).to_string().into_bytes())
                } else {
                    Ok(encoded)
                }
            }
        }
    }

    pub fn capabilities(&self) -> Value {
        // `pdf_worker.capabilities`: `sorted(METHODS)` and `C.EDIT_KINDS` regardless of the
        // service; D1.10 results.schema.json#/$defs/capabilities pins both as constants.
        let mut methods: Vec<&str> = methods::METHODS.iter().map(|m| m.name).collect();
        methods.sort_unstable();
        let edit_kinds: Vec<&str> = methods::COMMANDS.iter().map(|(k, _)| *k).collect();
        json!({
            "protocol_version": PROTOCOL_VERSION,
            "supported_versions": SUPPORTED_VERSIONS,
            "methods": methods,
            "edit_kinds": edit_kinds,
            "priorities": PRIORITIES,
            "service_available": self.engine.available(),
            "source_write_supported": false,
            "limits": {
                "max_frame_bytes": self.limits.max_frame,
                "max_chunk_bytes": CHUNK_BYTES,
                "inline_result_bytes": INLINE_RESULT_BYTES,
                "result_cache": self.limits.result_cache,
                "max_queued": MAX_QUEUED,
                "max_session_reads": MAX_SESSION_READS,
                "mutations_per_session": 1,
                "resource_max_bytes": self.resources.max_bytes,
                "resource_max_count": self.resources.max_count,
            },
            "engine": self.engine.capabilities(),
        })
    }

    /// The one terminal response for `rid`, recorded before it is written.
    pub(crate) fn finish(&mut self, rid: u64, fp: &str, outcome: Outcome) {
        let mut frame = match outcome {
            Ok(result) => {
                let mut f = format!(
                    r#"{{"protocol_version":{PROTOCOL_VERSION},"request_id":{rid},"result":"#
                )
                .into_bytes();
                f.extend_from_slice(&result);
                f.push(b'}');
                f
            }
            Err(e) => error_frame(Some(rid), &e),
        };
        if frame.len() > self.limits.max_frame {
            frame = error_frame(
                Some(rid),
                &ErrorBody::new(INTERNAL, "The answer is larger than the frame limit.")
                    .reason("frame_too_large")
                    .detail("limit", json!(self.limits.max_frame)),
            );
        }
        self.terminal.push_back((rid, fp.to_owned(), frame.clone()));
        while self.terminal.len() > self.limits.result_cache {
            self.terminal.pop_front();
        }
        self.write_raw(&frame);
    }

    /// Number and write event bodies: `seq` is per connection, 1, 2, 3, ... with no gaps.
    /// An event too large for a frame is replaced by its truncated form (re-read the state).
    pub(crate) fn write_events(&mut self, events: Vec<Value>) {
        for body in events {
            self.event_seq += 1;
            let mut frame = Map::new();
            frame.insert("protocol_version".into(), json!(PROTOCOL_VERSION));
            frame.insert("event".into(), json!("document_changed"));
            frame.insert("seq".into(), json!(self.event_seq));
            if let Value::Object(fields) = &body {
                for (key, value) in fields {
                    if key != "seq" {
                        frame.insert(key.clone(), value.clone());
                    }
                }
            }
            let mut data = Value::Object(frame).to_string().into_bytes();
            if data.len() > self.limits.max_frame {
                data = json!({"protocol_version": PROTOCOL_VERSION, "event": "document_changed",
                    "seq": self.event_seq, "session_id": body.get("session_id"),
                    "cause": body.get("cause"), "truncated": true})
                .to_string()
                .into_bytes();
            }
            self.write_raw(&data);
        }
    }

    pub(crate) fn write_error(&mut self, rid: Option<u64>, e: &ErrorBody) {
        let frame = error_frame(rid, e);
        self.write_raw(&frame);
    }

    /// One whole frame, then flush. A host that has gone away is not worth dying over.
    pub(crate) fn write_raw(&mut self, frame: &[u8]) {
        if self.host_gone {
            return;
        }
        let r = self
            .out
            .write_all(frame)
            .and_then(|_| self.out.write_all(b"\n"))
            .and_then(|_| self.out.flush());
        if r.is_err() {
            self.host_gone = true;
        }
    }
}

pub fn error_frame(rid: Option<u64>, e: &ErrorBody) -> Vec<u8> {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": rid,
        "error": e.to_value(),
    })
    .to_string()
    .into_bytes()
}

/// Serve one connection with `engine` behind the transport.
pub fn serve<E: Engine, R: BufRead, W: Write>(engine: E, input: R, output: W) -> io::Result<i32> {
    let mut worker = Worker::new(engine, output, Limits::default());
    Ok(worker.serve(input))
}

/// Serve one connection with no engine; the transport-only mode.
pub fn serve_stub<R: BufRead, W: Write>(input: R, output: W) -> io::Result<i32> {
    serve(NoEngine, input, output)
}

/// Decode only the frame and positive request id. Admission/retry remains coordinator-owned.
pub(crate) fn decode(raw: &[u8]) -> Result<(Map<String, Value>, u64, String), ErrorBody> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        ErrorBody::new(PROTOCOL_ERROR, "Frame is not valid UTF-8.").reason("malformed_frame")
    })?;
    let value: Value = serde_json::from_str(text).map_err(|_| {
        ErrorBody::new(PROTOCOL_ERROR, "Frame is not valid JSON.").reason("malformed_frame")
    })?;
    let Value::Object(msg) = value else {
        return Err(
            ErrorBody::new(PROTOCOL_ERROR, "Frame is not a JSON object.").reason("malformed_frame"),
        );
    };
    let rid = msg
        .get("request_id")
        .and_then(Value::as_u64)
        .filter(|r| (1..=MAX_REQUEST_ID).contains(r))
        .ok_or_else(|| {
            ErrorBody::new(PROTOCOL_ERROR, "request_id must be a positive integer.")
                .reason("bad_request_id")
                .detail("max", json!(MAX_REQUEST_ID))
        })?;
    let fp = fingerprint(&msg);
    Ok((msg, rid, fp))
}

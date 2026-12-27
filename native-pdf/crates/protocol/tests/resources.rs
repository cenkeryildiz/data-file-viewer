//! Worker-level resource behavior, driven through protocol frames with dynamic opaque handles.
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dfv_pdf_protocol::errors::ErrorBody;
use dfv_pdf_protocol::{BinaryResult, Call, Engine, Limits, Outcome, Worker};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, BufReader, Read, Write};
use std::rc::Rc;

#[derive(Clone, Default)]
struct Sink(Rc<RefCell<Vec<u8>>>);
impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Sink {
    fn frames(&self) -> Vec<Value> {
        String::from_utf8(self.0.borrow().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

type Step = Box<dyn Fn(&[Value]) -> Value>;
struct Dialog {
    steps: VecDeque<Step>,
    pending: Vec<u8>,
    offset: usize,
    sink: Sink,
}
impl Read for Dialog {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.offset == self.pending.len() {
            let Some(step) = self.steps.pop_front() else {
                return Ok(0);
            };
            self.pending = format!("{}\n", step(&self.sink.frames())).into_bytes();
            self.offset = 0;
        }
        let count = out.len().min(self.pending.len() - self.offset);
        out[..count].copy_from_slice(&self.pending[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

struct FakeEngine {
    data: Vec<u8>,
    stopped: bool,
}
impl Engine for FakeEngine {
    fn available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({"operations":[],"edit_kinds":[],"source_write_supported":false})
    }
    fn call(&mut self, call: Call<'_>) -> Outcome {
        let result = if call.method == "get_page_text" {
            json!({"text":"x".repeat(self.data.len())})
        } else {
            json!({"ok":true,"closed":true})
        };
        Ok(serde_json::to_vec(&result).unwrap())
    }
    fn call_binary(&mut self, call: Call<'_>) -> Option<Result<BinaryResult, ErrorBody>> {
        (call.method == "render_page").then(|| {
            Ok(BinaryResult {
                data: if call.params.get("page_no").and_then(Value::as_u64) == Some(99) {
                    vec![0; self.data.len() * 2 + 1]
                } else {
                    self.data.clone()
                },
                mime: "application/octet-stream".into(),
                version: Some("v1".into()),
            })
        })
    }
    fn shutdown(&mut self) {
        self.stopped = true;
    }
}

fn request(id: u64, method: &str, session: &str, params: Value) -> Value {
    json!({"protocol_version":1,"request_id":id,"method":method,"session_id":session,"params":params})
}
fn fixed(value: Value) -> Step {
    Box::new(move |_| value.clone())
}
fn handle(frames: &[Value], index: usize) -> Value {
    frames[index]["result"]["resource"]["handle"].clone()
}
fn read(id: u64, session: &'static str, index: usize, offset: usize, length: usize) -> Step {
    Box::new(move |frames| {
        request(
            id,
            "read_resource",
            session,
            json!({"handle":handle(frames,index),"offset":offset,"length":length}),
        )
    })
}
fn release(id: u64, session: &'static str, index: usize) -> Step {
    Box::new(move |frames| {
        request(
            id,
            "release_resource",
            session,
            json!({"handle":handle(frames,index)}),
        )
    })
}
fn run(steps: Vec<Step>, data: Vec<u8>, max_bytes: usize, max_count: usize) -> Vec<Value> {
    let sink = Sink::default();
    let dialog = Dialog {
        steps: steps.into(),
        pending: Vec::new(),
        offset: 0,
        sink: sink.clone(),
    };
    let mut worker = Worker::new(
        FakeEngine {
            data,
            stopped: false,
        },
        sink.clone(),
        Limits::default(),
    )
    .with_resource_limits(max_bytes, max_count);
    // One input byte at a time prevents read-ahead from constructing a later request before its answer.
    assert_eq!(worker.serve(BufReader::with_capacity(1, dialog)), 0);
    let report = worker.resource_report();
    assert_eq!(report["handles"], 0, "EOF releases all resources");
    assert_eq!(report["bytes"], 0, "EOF releases all owned bytes");
    let (engine, _) = worker.into_parts();
    assert!(engine.stopped);
    sink.frames()
}

#[test]
fn binary_results_chunk_without_loss_and_boundaries_are_typed() {
    let data: Vec<_> = (0..300_000).map(|n| (n % 251) as u8).collect();
    let frames = run(
        vec![
            fixed(request(1, "render_page", "A", json!({"page_no":0}))),
            read(2, "A", 0, 0, 1_000_000),
            read(3, "A", 0, 262_144, 262_144),
            read(4, "A", 0, data.len(), 10),
            read(5, "A", 0, data.len() + 1, 10),
        ],
        data.clone(),
        400_000,
        4,
    );
    assert_eq!(frames[0]["result"]["resource"]["length"], data.len());
    assert_eq!(frames[0]["result"]["resource"]["version"], "v1");
    let first = &frames[1]["result"];
    let last = &frames[2]["result"];
    assert_eq!(first["length"], 262_144);
    assert_eq!(first["eof"], false);
    assert_eq!(last["offset"], 262_144);
    assert_eq!(last["eof"], true);
    let mut restored = STANDARD.decode(first["data"].as_str().unwrap()).unwrap();
    restored.extend(STANDARD.decode(last["data"].as_str().unwrap()).unwrap());
    assert_eq!(restored, data);
    assert_eq!(frames[3]["result"]["length"], 0);
    assert_eq!(frames[3]["result"]["eof"], true);
    assert_eq!(frames[4]["error"]["code"], "INVALID_ARGUMENT");
}

#[test]
fn foreign_access_release_and_successful_close_do_not_leak_handles() {
    let frames = run(
        vec![
            fixed(request(1, "render_page", "A", json!({"page_no":0}))),
            read(2, "B", 0, 0, 3),
            release(3, "B", 0),
            read(4, "A", 0, 0, 3),
            release(5, "A", 0),
            release(6, "A", 0),
            read(7, "A", 0, 0, 3),
            fixed(request(8, "render_page", "A", json!({"page_no":0}))),
            fixed(request(
                9,
                "close_document",
                "A",
                json!({"disposition":"discard"}),
            )),
            read(10, "A", 7, 0, 3),
        ],
        vec![1, 2, 3],
        1024,
        4,
    );
    assert_eq!(frames[1]["error"]["code"], "VERSION_GONE");
    assert_eq!(frames[1]["error"]["reason"], "resource_expired");
    assert_eq!(frames[2]["result"]["released"], false);
    assert_eq!(frames[3]["result"]["data"], "AQID");
    assert_eq!(frames[4]["result"]["released"], true);
    assert_eq!(frames[5]["result"]["released"], false);
    assert_eq!(frames[6]["error"]["reason"], "resource_expired");
    assert_eq!(frames[9]["error"]["code"], "VERSION_GONE");
    assert_eq!(frames[9]["error"]["reason"], "resource_expired");
}

#[test]
fn count_and_byte_budgets_evict_lru_and_read_refreshes_recency() {
    let steps = vec![
        fixed(request(1, "render_page", "A", json!({"page_no":0}))),
        fixed(request(2, "render_page", "B", json!({"page_no":0}))),
        read(3, "A", 0, 0, 1),
        fixed(request(4, "render_page", "C", json!({"page_no":0}))),
        read(5, "B", 1, 0, 1),
        read(6, "A", 0, 0, 1),
        read(7, "C", 3, 0, 1),
    ];
    let frames = run(steps, vec![7; 10], 100, 2);
    assert_eq!(frames[4]["error"]["reason"], "resource_expired");
    assert_eq!(frames[5]["result"]["length"], 1);
    assert_eq!(frames[6]["result"]["length"], 1);
    let frames = run(
        vec![
            fixed(request(1, "render_page", "A", json!({"page_no":0}))),
            fixed(request(2, "render_page", "B", json!({"page_no":0}))),
            read(3, "A", 0, 0, 1),
            read(4, "B", 1, 0, 1),
        ],
        vec![7; 10],
        15,
        10,
    );
    assert_eq!(frames[2]["error"]["reason"], "resource_expired");
    assert_eq!(frames[3]["result"]["length"], 1);
}

#[test]
fn oversized_result_is_refused_and_large_json_uses_the_same_resource_protocol() {
    let frames = run(
        vec![fixed(request(1, "render_page", "A", json!({"page_no":0})))],
        vec![0; 101],
        100,
        4,
    );
    assert_eq!(frames[0]["error"]["code"], "UNAVAILABLE");
    assert_eq!(frames[0]["error"]["reason"], "resource_too_large");
    let frames = run(
        vec![
            fixed(request(1, "get_page_text", "A", json!({"page_no":0}))),
            read(2, "A", 0, 0, 262_144),
            read(3, "A", 0, 262_144, 262_144),
        ],
        vec![0; 270_000],
        300_000,
        4,
    );
    assert_eq!(frames[0]["result"]["resource"]["mime"], "application/json");
    let mut bytes = STANDARD
        .decode(frames[1]["result"]["data"].as_str().unwrap())
        .unwrap();
    bytes.extend(
        STANDARD
            .decode(frames[2]["result"]["data"].as_str().unwrap())
            .unwrap(),
    );
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result["text"].as_str().unwrap().len(), 270_000);
}

#[test]
fn refused_oversized_insertion_preserves_an_existing_result() {
    let frames = run(
        vec![
            fixed(request(1, "render_page", "A", json!({"page_no":0}))),
            fixed(request(2, "render_page", "B", json!({"page_no":99}))),
            read(3, "A", 0, 0, 10),
        ],
        vec![7; 10],
        15,
        4,
    );
    assert_eq!(frames[1]["error"]["reason"], "resource_too_large");
    assert_eq!(frames[2]["result"]["length"], 10);
}

struct Sessionless {
    binary: bool,
}
impl Engine for Sessionless {
    fn available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        Value::Null
    }
    fn call(&mut self, _call: Call<'_>) -> Outcome {
        Ok(serde_json::to_vec(&json!({"text":"x".repeat(270_000)})).unwrap())
    }
    fn call_binary(&mut self, _call: Call<'_>) -> Option<Result<BinaryResult, ErrorBody>> {
        self.binary.then(|| {
            Ok(BinaryResult {
                data: vec![1, 2, 3],
                mime: "image/png".into(),
                version: None,
            })
        })
    }
}
#[test]
fn sessionless_binary_and_oversized_json_are_not_assigned_to_an_arbitrary_session() {
    for binary in [false, true] {
        let input = format!(
            "{}\n",
            json!({"protocol_version":1,"request_id":1,"method":"open_document","params":{"source_path":"synthetic.pdf"}})
        );
        let mut worker = Worker::new(Sessionless { binary }, Vec::new(), Limits::default());
        assert_eq!(worker.serve(BufReader::new(input.as_bytes())), 0);
        assert_eq!(worker.resource_report()["handles"], 0);
        let frame: Value = serde_json::from_slice(&worker.into_output()).unwrap();
        assert_eq!(
            frame["error"]["code"], "INTERNAL",
            "sessionless binary={binary}"
        );
    }
}

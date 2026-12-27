//! Deterministic scheduler regressions: a control-aware engine gate holds one lane
//! operation while the test sends inline requests and queued work over a live pipe.
use dfv_pdf_protocol::errors::ErrorBody;
use dfv_pdf_protocol::{
    BinaryResult, Call, Engine, EngineResult, ExecutionControl, SchedulingLimits,
    serve_scheduled_with_limits,
};
use serde_json::{Value, json};
use std::io::{self, BufReader, Read, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct PipeReader {
    input: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    offset: usize,
}
impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.offset == self.pending.len() {
            self.pending = match self.input.recv() {
                Ok(bytes) => bytes,
                Err(_) => return Ok(0),
            };
            self.offset = 0;
        }
        let count = out.len().min(self.pending.len() - self.offset);
        out[..count].copy_from_slice(&self.pending[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}
struct FrameWriter {
    output: mpsc::Sender<Value>,
    pending: Vec<u8>,
}
impl Write for FrameWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        while let Some(nl) = self.pending.iter().position(|b| *b == b'\n') {
            let tail = self.pending.split_off(nl + 1);
            let line = std::mem::replace(&mut self.pending, tail);
            let frame = serde_json::from_slice(&line[..nl]).map_err(io::Error::other)?;
            self.output
                .send(frame)
                .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "test output closed"))?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Default)]
struct Gate {
    released: Mutex<bool>,
    changed: Condvar,
}
impl Gate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
    fn wait(&self, control: &ExecutionControl, cooperative: bool) {
        let mut released = self.released.lock().unwrap();
        while !*released && !(cooperative && (control.is_cancelled() || control.is_timed_out())) {
            // This timeout only polls the actual cancellation/deadline condition;
            // request ordering and admission are synchronized by frames/barriers.
            released = self
                .changed
                .wait_timeout(released, Duration::from_millis(2))
                .unwrap()
                .0;
        }
    }
}
struct GatedEngine {
    gate: Arc<Gate>,
    calls: Arc<Mutex<Vec<(String, i64)>>>,
    started: mpsc::Sender<(String, i64)>,
    stopped: Arc<AtomicBool>,
    _lane_only: Rc<()>,
}
impl Engine for GatedEngine {
    fn available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({"operations":[],"edit_kinds":[],"source_write_supported":false})
    }
    fn execute(
        &mut self,
        call: Call<'_>,
        control: &ExecutionControl,
    ) -> Result<EngineResult, ErrorBody> {
        let page = call
            .params
            .get("page_no")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        let observed = (call.method.to_owned(), page);
        self.calls.lock().unwrap().push(observed.clone());
        self.started.send(observed).unwrap();
        if call.method == "apply_edit" {
            self.gate.wait(control, false);
            // An active mutation may already have committed. A late cancellation
            // must not rewrite this successful receipt as a rollback assertion.
            return Ok(EngineResult::Json(br#"{"committed":true}"#.to_vec()));
        }
        if page == 0 {
            self.gate.wait(control, true);
        }
        if call.method == "render_page" {
            // Deliberately return bytes even after cooperative cancellation:
            // the transport must suppress obsolete read publication itself.
            Ok(EngineResult::Binary(BinaryResult {
                data: vec![1, 2, 3],
                mime: "x/test".into(),
                version: Some("v1".into()),
            }))
        } else {
            Ok(EngineResult::Json(br#"{"ok":true}"#.to_vec()))
        }
    }
    fn shutdown(&mut self) {
        self.stopped.store(true, Ordering::Release);
    }
}
struct Harness {
    input: Option<mpsc::Sender<Vec<u8>>>,
    output: mpsc::Receiver<Value>,
    pending: Vec<Value>,
    task: Option<JoinHandle<i32>>,
    gate: Arc<Gate>,
    started: mpsc::Receiver<(String, i64)>,
    calls: Arc<Mutex<Vec<(String, i64)>>>,
    stopped: Arc<AtomicBool>,
}
impl Harness {
    fn new(limits: SchedulingLimits) -> Self {
        let (input_tx, input_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let gate = Arc::new(Gate::default());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (engine_gate, engine_calls, engine_stopped) =
            (Arc::clone(&gate), Arc::clone(&calls), Arc::clone(&stopped));
        let task = thread::spawn(move || {
            serve_scheduled_with_limits(
                move || GatedEngine {
                    gate: engine_gate,
                    calls: engine_calls,
                    started: started_tx,
                    stopped: engine_stopped,
                    _lane_only: Rc::new(()),
                },
                BufReader::new(PipeReader {
                    input: input_rx,
                    pending: Vec::new(),
                    offset: 0,
                }),
                FrameWriter {
                    output: output_tx,
                    pending: Vec::new(),
                },
                limits,
            )
            .unwrap()
        });
        Self {
            input: Some(input_tx),
            output: output_rx,
            pending: Vec::new(),
            task: Some(task),
            gate,
            started: started_rx,
            calls,
            stopped,
        }
    }
    fn send(&self, request: Value) {
        self.input
            .as_ref()
            .unwrap()
            .send(format!("{request}\n").into_bytes())
            .unwrap();
    }
    fn started(&self, method: &str, page: i64) {
        assert_eq!(
            self.started.recv_timeout(Duration::from_secs(3)).unwrap(),
            (method.to_owned(), page)
        );
    }
    fn frame(&mut self, id: u64) -> Value {
        if let Some(i) = self.pending.iter().position(|f| f["request_id"] == id) {
            return self.pending.remove(i);
        }
        loop {
            let frame = self
                .output
                .recv_timeout(Duration::from_secs(3))
                .expect("scheduler must settle this request");
            if frame["request_id"] == id {
                return frame;
            }
            self.pending.push(frame);
        }
    }
    fn barrier(&mut self, id: u64) {
        self.send(json!({"protocol_version":1,"request_id":id,"method":"get_capabilities"}));
        assert!(self.frame(id).get("result").is_some());
    }
    fn close_input(&mut self) {
        self.input.take();
    }
    fn finish(mut self) {
        self.close_input();
        self.gate.release();
        assert_eq!(self.task.take().unwrap().join().unwrap(), 0);
        assert!(self.stopped.load(Ordering::Acquire));
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.input.take();
        self.gate.release();
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}
fn read(id: u64, session: &str, page: i64, priority: &str) -> Value {
    json!({"protocol_version":1,"request_id":id,"method":"render_page","session_id":session,"priority":priority,"params":{"page_no":page}})
}
fn cancel(id: u64, target: u64) -> Value {
    json!({"protocol_version":1,"request_id":id,"method":"cancel_request","params":{"request_id":target}})
}
fn mutation(id: u64, session: &str) -> Value {
    json!({"protocol_version":1,"request_id":id,"method":"apply_edit","session_id":session,"expected_revision":0,"params":{"command":{"kind":"page.rotate","pages":[0],"degrees":90}}})
}
fn error(frame: &Value, code: &str, reason: &str) {
    assert_eq!(frame["error"]["code"], code, "{frame}");
    assert_eq!(frame["error"]["reason"], reason, "{frame}");
    assert!(frame.get("result").is_none());
}

#[test]
fn queued_priority_is_stable_and_inline_discovery_stays_responsive() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(read(1, "A", 0, "thumb"));
    h.started("render_page", 0);
    h.send(read(2, "B", 2, "thumb"));
    h.send(read(3, "C", 3, "visible"));
    h.send(read(4, "D", 4, "edit"));
    h.send(read(5, "E", 5, "visible"));
    h.barrier(6);
    h.gate.release();
    for id in 1..=5 {
        assert!(h.frame(id)["result"].get("resource").is_some());
    }
    let pages: Vec<_> = h.calls.lock().unwrap().iter().map(|(_, p)| *p).collect();
    assert_eq!(pages, [0, 4, 3, 5, 2]);
    h.finish();
}
/// PERF-02 worker side: adjacent pages are served ahead of the scroll first, nearest first, and a
/// reversal re-ranks what is still waiting; with no direction known arrival order stands.
#[test]
fn adjacent_reads_follow_the_scroll_direction_and_a_reversal_reranks_them() {
    let limits = SchedulingLimits {
        max_session_reads: 16,
        ..SchedulingLimits::default()
    };
    let mut h = Harness::new(limits);
    h.send(read(1, "S", 0, "thumb"));
    h.started("render_page", 0);
    let mut id = 2;
    // No direction yet: arrival order within the rank.
    for page in [9, 14, 5, 13] {
        h.send(read(id, "S", page, "adjacent"));
        id += 1;
    }
    h.send(read(id, "S", 10, "visible"));
    h.send(read(id + 1, "S", 12, "visible"));
    h.barrier(id + 2);
    h.gate.release();
    for n in 1..id + 2 {
        assert!(h.frame(n)["result"].get("resource").is_some());
    }
    let pages: Vec<_> = h.calls.lock().unwrap().iter().map(|(_, p)| *p).collect();
    // Scrolling forward (10 then 12): 13, 14 ahead nearest first, then 9, 5 behind nearest first.
    assert_eq!(pages, [0, 10, 12, 13, 14, 9, 5]);
    h.finish();

    let limits = SchedulingLimits {
        max_session_reads: 16,
        ..SchedulingLimits::default()
    };
    let mut h = Harness::new(limits);
    h.send(read(1, "S", 0, "thumb"));
    h.started("render_page", 0);
    for (n, page) in [(2, 19), (3, 25), (4, 12), (5, 14)] {
        h.send(read(n, "S", page, "adjacent"));
    }
    // The view moves backwards (20 then 15) before the queued pages are served.
    h.send(read(6, "S", 20, "visible"));
    h.send(read(7, "S", 15, "visible"));
    h.barrier(8);
    h.gate.release();
    for n in 1..=7 {
        assert!(h.frame(n)["result"].get("resource").is_some());
    }
    let pages: Vec<_> = h.calls.lock().unwrap().iter().map(|(_, p)| *p).collect();
    // Reversed: 14 and 12 are now ahead (nearest first), 19 and 25 behind.
    assert_eq!(pages, [0, 20, 15, 14, 12, 19, 25]);
    h.finish();
}
#[test]
fn queue_and_per_session_read_budgets_refuse_before_execution() {
    let mut h = Harness::new(SchedulingLimits {
        max_queued: 2,
        max_session_reads: 2,
        ..SchedulingLimits::default()
    });
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    h.send(read(2, "A", 1, "visible"));
    h.send(read(3, "A", 2, "visible"));
    error(&h.frame(3), "UNAVAILABLE", "session_reads_full");
    h.send(read(4, "B", 3, "visible"));
    h.send(read(5, "C", 4, "visible"));
    error(&h.frame(5), "UNAVAILABLE", "queue_full");
    h.gate.release();
    for id in [1, 2, 4] {
        assert!(h.frame(id)["result"].get("resource").is_some());
    }
    assert_eq!(h.calls.lock().unwrap().len(), 3);
    h.finish();
}
#[test]
fn active_duplicate_joins_once_changed_payload_refuses_and_terminal_retry_replays() {
    let mut h = Harness::new(SchedulingLimits::default());
    let first = read(1, "A", 0, "visible");
    h.send(first.clone());
    h.started("render_page", 0);
    h.send(first.clone());
    h.send(read(1, "A", 1, "visible"));
    h.barrier(2);
    error(&h.frame(1), "PROTOCOL_ERROR", "changed_payload");
    h.gate.release();
    let result = h.frame(1);
    assert!(result["result"].get("resource").is_some());
    h.send(first);
    let replay = h.frame(1);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["result"], result["result"]);
    assert_eq!(h.calls.lock().unwrap().len(), 1);
    h.finish();
}
#[test]
fn queued_and_active_cancellation_settle_once_without_publishing_resource_bytes() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    h.send(read(2, "B", 1, "visible"));
    h.send(cancel(3, 2));
    error(&h.frame(2), "CANCELLED", "cancelled");
    assert_eq!(h.frame(3)["result"]["state"], "cancelled");
    h.send(cancel(4, 1));
    assert_eq!(h.frame(4)["result"]["state"], "cancelling");
    error(&h.frame(1), "CANCELLED", "cancelled");
    h.send(json!({"protocol_version":1,"request_id":5,"method":"get_state","session_id":"A"}));
    assert_eq!(h.frame(5)["result"]["ok"], true);
    assert_eq!(h.calls.lock().unwrap().len(), 2);
    h.finish();
}
#[test]
fn cooperative_read_deadline_times_out_without_publishing_late_success() {
    let mut h = Harness::new(SchedulingLimits {
        read_deadline: Duration::from_millis(25),
        ..SchedulingLimits::default()
    });
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    error(&h.frame(1), "TIMEOUT", "timeout");
    h.send(read(2, "A", 1, "visible"));
    assert!(h.frame(2)["result"].get("resource").is_some());
    h.finish();
}
#[test]
fn active_mutation_success_is_not_rewritten_as_cancelled_and_mutation_slot_is_bounded() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(mutation(1, "A"));
    h.started("apply_edit", -1);
    h.send(mutation(2, "A"));
    error(&h.frame(2), "UNAVAILABLE", "mutation_in_progress");
    h.send(cancel(3, 1));
    assert_eq!(h.frame(3)["result"]["state"], "cancelling");
    h.gate.release();
    assert_eq!(h.frame(1)["result"]["committed"], true);
    h.finish();
}
#[test]
fn shutdown_cancels_queued_reads_waits_for_active_cleanup_then_acknowledges() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    h.send(read(2, "B", 1, "visible"));
    h.barrier(3);
    h.send(json!({"protocol_version":1,"request_id":4,"method":"shutdown"}));
    error(&h.frame(2), "CANCELLED", "shutting_down");
    error(&h.frame(1), "CANCELLED", "cancelled");
    assert_eq!(h.frame(4)["result"]["ok"], true);
    assert!(h.stopped.load(Ordering::Acquire));
    h.finish();
}
#[test]
fn eof_settles_queued_and_active_reads_and_shuts_engine_down() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    h.send(read(2, "B", 1, "visible"));
    h.barrier(3);
    h.close_input();
    error(&h.frame(2), "CANCELLED", "shutting_down");
    error(&h.frame(1), "CANCELLED", "cancelled");
    h.finish();
}

#[test]
fn close_overtakes_queued_reads_and_reclaims_the_active_reads_resource() {
    let mut h = Harness::new(SchedulingLimits::default());
    h.send(read(1, "A", 0, "visible"));
    h.started("render_page", 0);
    h.send(read(2, "A", 1, "thumb"));
    h.send(
        json!({"protocol_version":1,"request_id":3,"method":"close_document",
                  "session_id":"A","params":{"disposition":"discard"}}),
    );
    h.barrier(4);
    h.gate.release();
    let first = h.frame(1);
    let handle = first["result"]["resource"]["handle"].as_str().unwrap();
    assert_eq!(h.frame(3)["result"]["ok"], true);
    error(&h.frame(2), "SESSION_CLOSED", "session_closed");
    h.send(
        json!({"protocol_version":1,"request_id":5,"method":"read_resource",
                  "session_id":"A","params":{"handle":handle}}),
    );
    error(&h.frame(5), "VERSION_GONE", "resource_expired");
    assert_eq!(
        *h.calls.lock().unwrap(),
        [("render_page".into(), 0), ("close_document".into(), -1)]
    );
    h.finish();
}

struct BackgroundEngine {
    pending: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    started: mpsc::Sender<()>,
    gate: Arc<Gate>,
}
struct JobSnapshot;
impl dfv_pdf_protocol::ConcurrentControl for JobSnapshot {
    fn call(&self, call: Call<'_>) -> Option<dfv_pdf_protocol::Outcome> {
        (call.method == "read_search").then(|| Ok(br#"{"snapshot":true}"#.to_vec()))
    }
}
impl Engine for BackgroundEngine {
    fn available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({})
    }
    fn concurrent_control(&self) -> Option<Arc<dyn dfv_pdf_protocol::ConcurrentControl>> {
        Some(Arc::new(JobSnapshot))
    }
    fn has_background(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
    fn call(&mut self, call: Call<'_>) -> dfv_pdf_protocol::Outcome {
        if call.method == "start_search" {
            self.pending.store(true, Ordering::Release);
        }
        Ok(br#"{"ok":true}"#.to_vec())
    }
    fn background_step(&mut self, control: &ExecutionControl) -> bool {
        self.started.send(()).unwrap();
        self.gate.wait(control, true);
        self.interrupted.store(
            control.is_cancelled() || control.is_timed_out(),
            Ordering::Release,
        );
        self.pending.store(false, Ordering::Release);
        false
    }
}

#[test]
fn background_scan_allows_plain_state_reads_and_yields_to_foreground_or_eof() {
    for eof in [false, true] {
        let (input_tx, input_rx) = mpsc::channel();
        let (output_tx, output_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let pending = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new(AtomicBool::new(false));
        let seen = interrupted.clone();
        let task = thread::spawn(move || {
            serve_scheduled_with_limits(
                move || BackgroundEngine {
                    pending,
                    interrupted,
                    started: started_tx,
                    gate: Arc::new(Gate::default()),
                },
                BufReader::new(PipeReader {
                    input: input_rx,
                    pending: Vec::new(),
                    offset: 0,
                }),
                FrameWriter {
                    output: output_tx,
                    pending: Vec::new(),
                },
                SchedulingLimits::default(),
            )
            .unwrap()
        });
        let send = |value: Value| input_tx.send(format!("{value}\n").into_bytes()).unwrap();
        send(
            json!({"protocol_version":1,"request_id":1,"method":"start_search","session_id":"A","params":{"query":"needle"}}),
        );
        assert_eq!(
            output_rx.recv_timeout(Duration::from_secs(3)).unwrap()["request_id"],
            1
        );
        started_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        send(
            json!({"protocol_version":1,"request_id":2,"method":"read_search","session_id":"A","params":{"search_id":"job"}}),
        );
        let snapshot = output_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(snapshot["request_id"], 2);
        assert_eq!(snapshot["result"]["snapshot"], true);
        assert!(
            !seen.load(Ordering::Acquire),
            "snapshot read must not interrupt native scan"
        );
        if !eof {
            send(
                json!({"protocol_version":1,"request_id":3,"method":"get_document_info","session_id":"A"}),
            );
            assert_eq!(
                output_rx.recv_timeout(Duration::from_secs(3)).unwrap()["request_id"],
                3
            );
        }
        drop(input_tx);
        assert_eq!(task.join().unwrap(), 0);
        assert!(
            seen.load(Ordering::Acquire),
            "foreground or EOF cancels background native work"
        );
    }
}

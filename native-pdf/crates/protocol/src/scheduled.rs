//! Responsive protocol coordinator and one serialized engine lane.
//! Cancellation/deadlines are cooperative: the lane must settle before shutdown is acknowledged.
use crate::errors::*;
use crate::execution::ExecutionControl;
use crate::framing::{Frame, FrameReader, is_blank};
use crate::methods::{Kind, Method, PRIORITIES};
use crate::worker::{
    self, Call, ConcurrentControl, Engine, EngineResult, Limits, MAX_FRAME_BYTES, MAX_QUEUED,
    MAX_SESSION_READS, Worker,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{
    Arc,
    mpsc::{self, RecvTimeoutError, SyncSender},
};
use std::time::{Duration, Instant};

/// Rank index of `adjacent` in [`PRIORITIES`].
const ADJACENT: usize = 3;

#[derive(Debug, Clone)]
pub struct SchedulingLimits {
    pub max_queued: usize,
    pub max_session_reads: usize,
    pub mutations_per_session: usize,
    /// Cooperative execution deadline for active reads; not a hard native-operation kill.
    pub read_deadline: Duration,
}
impl Default for SchedulingLimits {
    fn default() -> Self {
        Self {
            max_queued: MAX_QUEUED,
            max_session_reads: MAX_SESSION_READS,
            mutations_per_session: 1,
            read_deadline: Duration::from_secs(30),
        }
    }
}

struct CachedEngine {
    available: bool,
    capabilities: Value,
    concurrent: Option<Arc<dyn ConcurrentControl>>,
}
impl Engine for CachedEngine {
    fn available(&self) -> bool {
        self.available
    }
    fn capabilities(&self) -> Value {
        self.capabilities.clone()
    }
}
struct Request {
    id: u64,
    fingerprint: String,
    spec: &'static Method,
    session: Option<String>,
    revision: Option<u64>,
    params: Map<String, Value>,
    rank: usize,
    control: ExecutionControl,
}
impl Request {
    fn call(&self) -> Call<'_> {
        Call {
            method: self.spec.name,
            request_id: Some(self.id),
            session_id: self.session.as_deref(),
            expected_revision: self.revision,
            params: &self.params,
        }
    }
}
enum Event {
    Ready(bool, Value, Option<Arc<dyn ConcurrentControl>>),
    InitFailed,
    Input(Frame, SyncSender<bool>),
    End,
    Done(u64, Result<EngineResult, ErrorBody>, bool, Vec<Value>),
    BackgroundDone(bool),
}
enum Command {
    Run(Arc<Request>),
    Background(ExecutionControl),
    Stop,
}

/// Production stdio runtime; the factory constructs even a non-Send engine on its lane.
pub fn serve_scheduled<F, E, R, W>(factory: F, input: R, output: W) -> io::Result<i32>
where
    F: FnOnce() -> E + Send + 'static,
    E: Engine + 'static,
    R: BufRead + Send + 'static,
    W: Write,
{
    serve_scheduled_with_limits(factory, input, output, SchedulingLimits::default())
}

pub fn serve_scheduled_with_limits<F, E, R, W>(
    factory: F,
    input: R,
    output: W,
    limits: SchedulingLimits,
) -> io::Result<i32>
where
    F: FnOnce() -> E + Send + 'static,
    E: Engine + 'static,
    R: BufRead + Send + 'static,
    W: Write,
{
    // One ingress event plus the framed reader's current buffer; no unbounded input channel.
    let (events_tx, events) = mpsc::sync_channel::<Event>(1);
    let (commands_tx, commands) = mpsc::sync_channel::<Command>(1);
    let lane_events = events_tx.clone();
    let lane = std::thread::Builder::new()
        .name("pdf-native-lane".into())
        .spawn(move || {
            let (mut engine, available, capabilities) = match catch_unwind(AssertUnwindSafe(|| {
                let engine = factory();
                let available = engine.available();
                let capabilities = engine.capabilities();
                (engine, available, capabilities)
            })) {
                Ok(ready) => ready,
                Err(_) => {
                    let _ = lane_events.send(Event::InitFailed);
                    return false;
                }
            };
            if lane_events
                .send(Event::Ready(
                    available,
                    capabilities,
                    engine.concurrent_control(),
                ))
                .is_err()
            {
                return catch_unwind(AssertUnwindSafe(|| engine.shutdown())).is_ok();
            }
            while let Ok(command) = commands.recv() {
                let event = match command {
                    Command::Run(request) => {
                        let result = catch_unwind(AssertUnwindSafe(|| {
                            engine.execute(request.call(), &request.control)
                        }))
                        .unwrap_or_else(|_| {
                            Err(ErrorBody::new(
                                INTERNAL,
                                "The engine failed while executing a request.",
                            ))
                        });
                        let events = catch_unwind(AssertUnwindSafe(|| engine.take_events()))
                            .unwrap_or_default();
                        Event::Done(request.id, result, engine.has_background(), events)
                    }
                    Command::Background(control) => {
                        let pending =
                            catch_unwind(AssertUnwindSafe(|| engine.background_step(&control)))
                                .unwrap_or(false);
                        Event::BackgroundDone(pending)
                    }
                    Command::Stop => break,
                };
                if lane_events.send(event).is_err() {
                    break;
                }
            }
            catch_unwind(AssertUnwindSafe(|| engine.shutdown())).is_ok()
        })?;
    let (available, capabilities, concurrent) = match events.recv() {
        Ok(Event::Ready(a, c, control)) => (a, c, control),
        _ => {
            let _ = lane.join();
            return Err(io::Error::other("native engine initialization failed"));
        }
    };
    let reader = std::thread::Builder::new()
        .name("pdf-stdio-input".into())
        .spawn(move || {
            let mut frames = FrameReader::new(input, MAX_FRAME_BYTES);
            loop {
                match frames.next_frame() {
                    Ok(Some(frame)) => {
                        let (ack, answer) = mpsc::sync_channel(0);
                        if events_tx.send(Event::Input(frame, ack)).is_err() {
                            break;
                        }
                        if answer.recv() != Ok(true) {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = events_tx.send(Event::End);
                        break;
                    }
                    Err(_) => {
                        eprintln!("pdf_worker: WARNING input failed; shutting down");
                        let _ = events_tx.send(Event::End);
                        break;
                    }
                }
            }
        })?;
    let mut coordinator = Coordinator {
        core: Worker::new(
            CachedEngine {
                available,
                capabilities,
                concurrent,
            },
            output,
            Limits::default(),
        ),
        limits,
        queue: Vec::new(),
        inflight: HashMap::new(),
        active: None,
        background: None,
        background_pending: false,
        stopping: false,
        shutdown: None,
        scroll: HashMap::new(),
    };
    let mut reader_ended = false;
    loop {
        coordinator.expire_read();
        if coordinator.active.is_none() && coordinator.background.is_none() && !coordinator.stopping
        {
            while let Some(request) = coordinator.next() {
                if let Some(s) = request.session.as_deref()
                    && coordinator.core.closed.contains(s)
                    && request.spec.name != "close_document"
                {
                    coordinator.inflight.remove(&request.id);
                    coordinator
                        .core
                        .finish(request.id, &request.fingerprint, Err(closed(s)));
                    continue;
                }
                coordinator.active = Some((Arc::clone(&request), Instant::now()));
                if commands_tx.send(Command::Run(request)).is_err() {
                    coordinator.stop();
                    if let Some((request, _)) = coordinator.active.take() {
                        coordinator.inflight.remove(&request.id);
                        coordinator.core.finish(
                            request.id,
                            &request.fingerprint,
                            Err(ErrorBody::new(INTERNAL, "The native lane stopped.")),
                        );
                    }
                }
                break;
            }
            if coordinator.active.is_none()
                && coordinator.background_pending
                && !coordinator.stopping
            {
                let control = ExecutionControl::default();
                coordinator.background = Some((control.clone(), Instant::now()));
                if commands_tx.send(Command::Background(control)).is_err() {
                    coordinator.background = None;
                    coordinator.stop();
                }
            }
        }
        if coordinator.core.host_gone {
            coordinator.stop();
        }
        if coordinator.stopping && coordinator.active.is_none() && coordinator.background.is_none()
        {
            break;
        }
        match events.recv_timeout(coordinator.wait_interval()) {
            Ok(Event::Input(frame, ack)) => {
                if !coordinator.stopping {
                    coordinator.frame(frame);
                }
                if coordinator.core.host_gone {
                    coordinator.stop();
                }
                let keep = !coordinator.stopping;
                if !keep {
                    reader_ended = true;
                }
                let _ = ack.send(keep);
            }
            Ok(Event::End) => {
                reader_ended = true;
                coordinator.stop();
            }
            Ok(Event::Done(id, result, pending, events)) => {
                coordinator.background_pending = pending;
                // Events precede the response of the request that published them.
                coordinator.core.write_events(events);
                coordinator.complete(id, result);
            }
            Ok(Event::BackgroundDone(pending)) => {
                coordinator.background = None;
                coordinator.background_pending = pending;
            }
            Ok(Event::Ready(_, _, _) | Event::InitFailed) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                coordinator.stop();
                break;
            }
        }
    }
    let _ = commands_tx.send(Command::Stop);
    drop(commands_tx);
    let clean = lane.join().unwrap_or(false);
    coordinator.core.resources.clear();
    if let Some((id, fp)) = coordinator.shutdown.take() {
        let result = if clean {
            Ok(br#"{"ok":true}"#.to_vec())
        } else {
            Err(ErrorBody::new(
                INTERNAL,
                "The native engine could not shut down cleanly.",
            ))
        };
        coordinator.core.finish(id, &fp, result);
    }
    // Validated shutdown has a per-frame stop acknowledgement, so it cannot leave a
    // reader waiting for another frame. On broken output a peer-owned blocking read
    // cannot be interrupted through generic BufRead; process exit releases that reader.
    drop(events);
    if reader_ended || reader.is_finished() {
        let _ = reader.join();
    }
    Ok(if clean { 0 } else { 1 })
}

struct Coordinator<W: Write> {
    core: Worker<CachedEngine, W>,
    limits: SchedulingLimits,
    queue: Vec<Arc<Request>>,
    inflight: HashMap<u64, Arc<Request>>,
    active: Option<(Arc<Request>, Instant)>,
    background: Option<(ExecutionControl, Instant)>,
    background_pending: bool,
    stopping: bool,
    shutdown: Option<(u64, String)>,
    /// Per session: the last visible page and the scroll direction successive ones imply.
    scroll: HashMap<String, Scroll>,
}
/// PERF-02 (worker side): the browser sends neighbours as `adjacent`; once the view has moved,
/// pages ahead of it are served before pages behind it, nearest first.
#[derive(Default, Clone, Copy)]
struct Scroll {
    last: Option<i64>,
    forward: Option<bool>,
}
impl Scroll {
    fn seen(&mut self, page: i64) {
        if let Some(last) = self.last.filter(|l| *l != page) {
            self.forward = Some(page > last);
        }
        self.last = Some(page);
    }
    /// Order within the adjacent rank: (0 = ahead or unknown, 1 = behind), then distance.
    fn order(&self, page: Option<i64>) -> (u8, u64) {
        match (self.last, self.forward, page) {
            (Some(last), Some(forward), Some(page)) if page != last => {
                ((u8::from((page > last) != forward)), page.abs_diff(last))
            }
            _ => (0, 0),
        }
    }
}
impl<W: Write> Coordinator<W> {
    fn frame(&mut self, frame: Frame) {
        match frame {
            Frame::Oversized => self.core.write_error(
                None,
                &ErrorBody::new(
                    PROTOCOL_ERROR,
                    "Frame exceeds the size limit and was discarded.",
                )
                .reason("frame_too_large")
                .detail("limit", json!(MAX_FRAME_BYTES)),
            ),
            Frame::Truncated => {
                self.core.write_error(
                    None,
                    &ErrorBody::new(PROTOCOL_ERROR, "Input ended in the middle of a frame.")
                        .reason("truncated_frame"),
                );
                self.stop();
            }
            Frame::Line(raw) if !is_blank(&raw) => self.request(&raw),
            Frame::Line(_) => {}
        }
    }
    fn request(&mut self, raw: &[u8]) {
        let (message, id, fp) = match worker::decode(raw) {
            Ok(v) => v,
            Err(e) => {
                self.core.write_error(None, &e);
                return;
            }
        };
        if id <= self.core.hwm {
            if let Some(prior) = self.inflight.get(&id) {
                if prior.fingerprint != fp {
                    self.core.write_raw(&worker::error_frame(
                        Some(id),
                        &ErrorBody::new(
                            PROTOCOL_ERROR,
                            "request_id was used by a different request.",
                        )
                        .reason("changed_payload")
                        .detail("duplicate", json!(true)),
                    ));
                }
            } else {
                self.core.duplicate(id, &fp);
            }
            return;
        }
        self.core.hwm = id;
        let (spec, session, revision, params) = match self.core.validate(&message) {
            Ok(v) => v,
            Err(e) => {
                self.core.finish(id, &fp, Err(e));
                return;
            }
        };
        if spec.kind == Kind::Shutdown {
            self.shutdown = Some((id, fp));
            self.stop();
            return;
        }
        if spec.kind == Kind::Inline {
            let result = if spec.name == "cancel_request" {
                let target = params
                    .get("request_id")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                Ok(self.cancel(target).to_string().into_bytes())
            } else {
                self.core.inline(spec.name, session.as_deref(), &params)
            };
            self.core.finish(id, &fp, result);
            return;
        }
        if spec.name == "get_capabilities" {
            let mut caps = self.core.capabilities();
            if let Some(engine) = caps.get_mut("engine").and_then(Value::as_object_mut) {
                engine.insert("execution".into(),json!({"mode":"single_lane","cooperative_cancellation":true,
                    "read_deadline_ms":self.limits.read_deadline.as_millis().min(u128::from(u64::MAX)) as u64,
                    "hard_deadline_kill":false}));
            }
            self.core.finish(id, &fp, Ok(caps.to_string().into_bytes()));
            return;
        }
        // Only explicitly offered plain-state controls bypass the native lane. The
        // handler never owns native document pointers and holds no lock while scanning.
        if self.core.engine.available()
            && !session
                .as_deref()
                .is_some_and(|s| self.core.closed.contains(s))
            && let Some(handler) = &self.core.engine.concurrent
        {
            let answer = catch_unwind(AssertUnwindSafe(|| {
                handler.call(Call {
                    method: spec.name,
                    request_id: Some(id),
                    session_id: session.as_deref(),
                    expected_revision: revision,
                    params: &params,
                })
            }))
            .unwrap_or_else(|_| Some(Err(ErrorBody::new(INTERNAL, "The job control failed."))));
            if let Some(result) = answer {
                let result = self.core.package_result(
                    spec,
                    session.as_deref(),
                    &params,
                    result.map(EngineResult::Json),
                );
                self.core.finish(id, &fp, result);
                return;
            }
        }
        let error = if !self.core.engine.available() {
            Some(
                ErrorBody::new(
                    UNAVAILABLE,
                    "No editor service is available in this worker.",
                )
                .reason("no_service"),
            )
        } else if let Some(s) = session.as_deref()
            && self.core.closed.contains(s)
            && spec.name != "close_document"
        {
            Some(closed(s))
        } else if self.queue.len() >= self.limits.max_queued {
            Some(
                ErrorBody::new(UNAVAILABLE, "The engine request queue is full.")
                    .reason("queue_full"),
            )
        } else if spec.kind == Kind::Read
            && self
                .inflight
                .values()
                .filter(|r| r.spec.kind == Kind::Read && r.session == session)
                .count()
                >= self.limits.max_session_reads
        {
            Some(
                ErrorBody::new(UNAVAILABLE, "Too many reads are pending for this session.")
                    .reason("session_reads_full"),
            )
        } else if spec.kind == Kind::Mutation
            && self
                .inflight
                .values()
                .filter(|r| r.spec.kind == Kind::Mutation && r.session == session)
                .count()
                >= self.limits.mutations_per_session
        {
            Some(
                ErrorBody::new(
                    UNAVAILABLE,
                    "A mutation is already pending for this session.",
                )
                .reason("mutation_in_progress"),
            )
        } else {
            None
        };
        if let Some(e) = error {
            self.core.finish(id, &fp, Err(e));
            return;
        }
        let priority = message
            .get("priority")
            .and_then(Value::as_str)
            .unwrap_or(spec.priority);
        let rank = PRIORITIES.iter().position(|p| *p == priority).unwrap_or(0);
        if spec.name == "close_document"
            && let Some(s) = &session
        {
            self.scroll.remove(s);
        }
        if let (Some(s), Some(page)) = (&session, params.get("page_no").and_then(Value::as_i64))
            && priority == "visible"
        {
            self.scroll.entry(s.clone()).or_default().seen(page);
        }
        let request = Arc::new(Request {
            id,
            fingerprint: fp,
            spec,
            session,
            revision,
            params,
            rank,
            control: ExecutionControl::default(),
        });
        self.inflight.insert(id, Arc::clone(&request));
        self.queue.push(request);
        if let Some((control, _)) = &self.background {
            control.cancel();
        }
    }
    fn next(&mut self) -> Option<Arc<Request>> {
        // Decided at pick time, so a reversal re-ranks everything still waiting.
        let order = |r: &Request| {
            let page = r.params.get("page_no").and_then(Value::as_i64);
            match (r.session.as_ref().and_then(|s| self.scroll.get(s)), page) {
                (Some(scroll), page) if r.rank == ADJACENT => scroll.order(page),
                _ => (0, 0),
            }
        };
        let index = self
            .queue
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| (r.rank, order(r), r.id))
            .map(|(i, _)| i)?;
        Some(self.queue.remove(index))
    }
    fn cancel(&mut self, id: u64) -> Value {
        let state = if let Some(index) = self.queue.iter().position(|r| r.id == id) {
            let request = self.queue.remove(index);
            request.control.cancel();
            self.inflight.remove(&id);
            self.core.finish(
                id,
                &request.fingerprint,
                Err(ErrorBody::new(CANCELLED, "Cancelled before it started.")
                    .detail("stage", json!("queued"))),
            );
            "cancelled"
        } else if let Some(request) = self.inflight.get(&id) {
            request.control.cancel();
            "cancelling"
        } else if self.core.terminal.iter().any(|(r, _, _)| *r == id) {
            "finished"
        } else {
            "unknown"
        };
        json!({"request_id":id,"state":state})
    }
    fn complete(&mut self, id: u64, result: Result<EngineResult, ErrorBody>) {
        let Some((request, _)) = self.active.take() else {
            return;
        };
        if request.id != id {
            self.active = Some((request, Instant::now()));
            return;
        }
        self.inflight.remove(&id);
        let result = if request.spec.kind == Kind::Read {
            request.control.check().and(result)
        } else {
            result
        };
        let outcome = self.core.package_result(
            request.spec,
            request.session.as_deref(),
            &request.params,
            result,
        );
        self.core.finish(id, &request.fingerprint, outcome);
    }
    fn expire_read(&mut self) {
        if let Some((control, start)) = &self.background
            && start.elapsed() >= self.limits.read_deadline
        {
            control.timeout();
        }
        if let Some((request, start)) = &self.active
            && request.spec.kind == Kind::Read
            && start.elapsed() >= self.limits.read_deadline
        {
            request.control.timeout();
        }
    }
    fn wait_interval(&self) -> Duration {
        if let Some((r, start)) = &self.active
            && r.spec.kind == Kind::Read
            && !r.control.is_cancelled()
        {
            self.limits
                .read_deadline
                .saturating_sub(start.elapsed())
                .min(Duration::from_millis(20))
        } else {
            Duration::from_millis(20)
        }
    }
    fn stop(&mut self) {
        if self.stopping {
            return;
        }
        self.stopping = true;
        if let Some((control, _)) = &self.background {
            control.cancel();
        }
        for request in self.queue.drain(..) {
            request.control.cancel();
            self.inflight.remove(&request.id);
            self.core.finish(
                request.id,
                &request.fingerprint,
                Err(ErrorBody::new(CANCELLED, "The worker is shutting down.")
                    .reason("shutting_down")),
            );
        }
        if let Some((request, _)) = &self.active {
            request.control.cancel();
        }
    }
}
fn closed(session: &str) -> ErrorBody {
    ErrorBody::new(SESSION_CLOSED, "That session is closed.")
        .reason("session_closed")
        .detail("session_id", json!(session))
}

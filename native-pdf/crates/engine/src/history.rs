//! Bounded verified history. Incremental changes retain only their appended
//! segment; every navigation target is reconstructed and checked before publish.
//! A failed edit never drops redo or prunes an undo the host was promised.
use crate::transaction::CommitRecord;
use crate::verify::digest;
use dfv_pdf_protocol::errors::{
    ErrorBody, HISTORY_LIMIT, INTEGRITY_FAILED, PROTOCOL_ERROR, REFUSED,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, OnceLock};

pub const DEFAULT_MAX_BYTES: u64 = 512 << 20;
pub const MAX_STATES: usize = 100_000;
const GONE_IDS: usize = 256;

#[derive(Clone)]
enum Storage {
    Baseline(Arc<Vec<u8>>),
    Segment { parent: String, bytes: Arc<Vec<u8>> },
    Full(Arc<Vec<u8>>),
}
#[derive(Clone)]
pub struct StoredState {
    pub id: String,
    pub digest: String,
    pub length: usize,
    pub ops: u64,
    backup_parent: Option<String>,
    backup_ops: Vec<Value>,
    storage: Storage,
    /// The backup checksum and page count, kept once the bytes have been checked: a stored state never changes, and
    /// checking every one again after each edit made each edit slower than the last.
    checked: OnceLock<(String, usize)>,
}
impl StoredState {
    fn charged(&self) -> u64 {
        match &self.storage {
            Storage::Baseline(_) => 0,
            Storage::Segment { bytes, .. } | Storage::Full(bytes) => bytes.len() as u64,
        }
    }
}

pub struct Pending {
    state: StoredState,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
    Revert,
}
pub struct Restore {
    pub state: StoredState,
    pub bytes: Arc<Vec<u8>>,
    pub change: Option<CommitRecord>,
    direction: Direction,
}

pub struct History {
    initial: String,
    states: HashMap<String, StoredState>,
    undo: Vec<CommitRecord>,
    redo: Vec<CommitRecord>,
    saved: String,
    current: String,
    max_bytes: u64,
    bytes: u64,
    gone: VecDeque<String>,
    imported_changes: HashMap<String, Value>,
}
impl History {
    pub fn new(id: String, bytes: Arc<Vec<u8>>, hash: String) -> Self {
        let state = StoredState {
            id: id.clone(),
            digest: hash,
            length: bytes.len(),
            ops: 0,
            backup_parent: None,
            backup_ops: Vec::new(),
            storage: Storage::Baseline(bytes),
            checked: OnceLock::new(),
        };
        Self {
            initial: id.clone(),
            states: HashMap::from([(id.clone(), state)]),
            undo: Vec::new(),
            redo: Vec::new(),
            saved: id.clone(),
            current: id,
            max_bytes: DEFAULT_MAX_BYTES,
            bytes: 0,
            gone: VecDeque::new(),
            imported_changes: HashMap::new(),
        }
    }
    pub fn set_limit(&mut self, bytes: u64) {
        self.max_bytes = bytes;
    }
    pub fn saved(&self) -> &str {
        &self.saved
    }
    pub fn undo(&self) -> Option<&CommitRecord> {
        self.undo.last()
    }
    pub fn redo(&self) -> Option<&CommitRecord> {
        self.redo.last()
    }
    pub fn current_ops(&self) -> u64 {
        self.states.get(&self.current).map_or(0, |s| s.ops)
    }
    pub fn state(&self, id: &str) -> Result<&StoredState, ErrorBody> {
        self.states.get(id).ok_or_else(|| {
            ErrorBody::new(
                REFUSED,
                "The exported state is no longer retained in this session.",
            )
            .reason(if self.gone.iter().any(|s| s == id) {
                "state_discarded"
            } else {
                "unknown_state"
            })
        })
    }
    /// Allocate/check a pending record before any working bytes or graph change.
    pub fn plan(
        &self,
        record: &CommitRecord,
        before: &Arc<Vec<u8>>,
        after: &Arc<Vec<u8>>,
        ops: u64,
    ) -> Result<Pending, ErrorBody> {
        if record.before_state_id != self.current {
            return Err(corrupt(
                "The history does not name the current verified state.",
            ));
        }
        if self.states.len() >= MAX_STATES {
            return Err(ErrorBody::new(
                HISTORY_LIMIT,
                "The edit would exceed the native history-state count limit; nothing was changed.",
            ));
        }
        let incremental = after.len() > before.len() && after.starts_with(before);
        let charge = if incremental {
            after.len() - before.len()
        } else {
            after.len()
        } as u64;
        if self
            .bytes
            .checked_add(charge)
            .is_none_or(|n| n > self.max_bytes)
        {
            return Err(ErrorBody::new(
                HISTORY_LIMIT,
                "The edit would exceed the undo-history byte limit; nothing was changed.",
            )
            .detail("limit", json!(self.max_bytes))
            .detail("history_bytes", json!(self.bytes)));
        }
        let storage = if incremental {
            Storage::Segment {
                parent: self.current.clone(),
                bytes: Arc::new(after[before.len()..].to_vec()),
            }
        } else {
            Storage::Full(Arc::clone(after))
        };
        let state = StoredState {
            id: record.after_state_id.clone(),
            digest: record.digest.clone(),
            length: after.len(),
            ops,
            backup_parent: Some(self.current.clone()),
            backup_ops: Vec::new(),
            storage,
            checked: OnceLock::new(),
        };
        Ok(Pending { state })
    }
    pub fn record(&mut self, pending: Pending, record: CommitRecord) {
        self.current = pending.state.id.clone();
        self.bytes += pending.state.charged();
        self.states.insert(pending.state.id.clone(), pending.state);
        self.undo.push(record);
        self.redo.clear();
        self.collect();
    }
    pub fn prepare(
        &self,
        direction: Direction,
        change_id: Option<&str>,
    ) -> Result<Restore, ErrorBody> {
        let change = match direction {
            Direction::Undo => self.undo.last(),
            Direction::Redo => self.redo.last(),
            Direction::Revert => None,
        };
        if direction != Direction::Revert
            && (change.is_none() || change.map(|c| c.change_id.as_str()) != change_id)
        {
            return Err(ErrorBody::new(
                PROTOCOL_ERROR,
                if direction == Direction::Undo {
                    "That is not the change to undo next."
                } else {
                    "That is not the change to redo next."
                },
            )
            .reason("out_of_order")
            .detail("change_id", json!(change_id))
            .detail("expected", json!(change.map(|c| c.change_id.as_str()))));
        }
        let id = match direction {
            Direction::Undo => change.map(|c| c.before_state_id.as_str()),
            Direction::Redo => change.map(|c| c.after_state_id.as_str()),
            Direction::Revert => Some(self.saved.as_str()),
        }
        .ok_or_else(|| corrupt("Missing history target."))?;
        let state = self.state(id)?.clone();
        let bytes = self.reconstruct(id)?;
        Ok(Restore {
            state,
            bytes,
            change: change.cloned(),
            direction,
        })
    }
    fn reconstruct(&self, id: &str) -> Result<Arc<Vec<u8>>, ErrorBody> {
        let target = self.state(id)?;
        let mut current = id;
        let mut segments = Vec::new();
        let mut seen = HashSet::new();
        let mut bytes = loop {
            if !seen.insert(current.to_owned()) {
                return Err(corrupt("The history contains a cycle."));
            }
            let state = self
                .states
                .get(current)
                .ok_or_else(|| corrupt("A history parent is unavailable."))?;
            match &state.storage {
                Storage::Baseline(bytes) | Storage::Full(bytes) => break bytes.as_ref().clone(),
                Storage::Segment { parent, bytes } => {
                    segments.push(bytes);
                    current = parent;
                }
            }
        };
        if target.length < bytes.len() {
            return Err(corrupt(
                "A history target is shorter than its stored baseline.",
            ));
        }
        bytes
            .try_reserve(target.length - bytes.len())
            .map_err(|_| {
                ErrorBody::new(
                    HISTORY_LIMIT,
                    "The history state could not be reconstructed within memory limits.",
                )
            })?;
        for segment in segments.into_iter().rev() {
            bytes.extend_from_slice(segment);
        }
        if bytes.len() != target.length || digest(&bytes) != target.digest {
            return Err(corrupt(
                "The stored history bytes failed their length/digest check.",
            ));
        }
        Ok(Arc::new(bytes))
    }
    /// Called only after the verified target became the private working copy.
    pub fn restored(&mut self, restoration: &Restore) {
        match restoration.direction {
            Direction::Undo => {
                if let Some(change) = self.undo.pop() {
                    self.redo.push(change)
                }
            }
            Direction::Redo => {
                if let Some(change) = self.redo.pop() {
                    self.undo.push(change)
                }
            }
            Direction::Revert => {
                self.undo.clear();
                self.redo.clear();
            }
        }
        self.current = restoration.state.id.clone();
        self.collect();
    }
    pub fn mark_saved(&mut self, id: &str, length: usize, hash: &str) -> Result<(), ErrorBody> {
        let state = self.state(id)?;
        if state.length != length || state.digest != hash {
            return Err(ErrorBody::new(
                REFUSED,
                "The receipt does not describe a verified state of this document.",
            )
            .reason("unknown_state"));
        }
        self.reconstruct(id)?;
        self.saved = id.to_owned();
        self.collect();
        Ok(())
    }
    fn collect(&mut self) {
        let mut keep = HashSet::new();
        let mut roots = vec![
            self.initial.clone(),
            self.current.clone(),
            self.saved.clone(),
        ];
        for change in self.undo.iter().chain(&self.redo) {
            roots.push(change.before_state_id.clone());
            roots.push(change.after_state_id.clone());
        }
        while let Some(id) = roots.pop() {
            if !keep.insert(id.clone()) {
                continue;
            }
            if let Some(state) = self.states.get(&id)
                && let Some(parent) = &state.backup_parent
            {
                roots.push(parent.clone());
            }
            if let Some(StoredState {
                storage: Storage::Segment { parent, .. },
                ..
            }) = self.states.get(&id)
            {
                roots.push(parent.clone())
            }
        }
        let removed: Vec<_> = self
            .states
            .keys()
            .filter(|id| !keep.contains(*id))
            .cloned()
            .collect();
        for id in removed {
            if let Some(state) = self.states.remove(&id) {
                self.bytes -= state.charged();
                self.gone.push_back(id);
            }
        }
        while self.gone.len() > GONE_IDS {
            self.gone.pop_front();
        }
    }
    pub fn describe(&self) -> Value {
        json!({"can_undo":self.undo().is_some(),"can_redo":self.redo().is_some(),"undo_change_id":self.undo().map(|c|&c.change_id),"redo_change_id":self.redo().map(|c|&c.change_id),"undo_label":self.undo().map(|c|&c.label),"redo_label":self.redo().map(|c|&c.label),"history_bytes":self.bytes})
    }

    pub fn snapshot(&self) -> Result<crate::backup::Snapshot, ErrorBody> {
        if self.states.len() > crate::backup::MAX_STATES
            || self.undo.len() + self.redo.len() > crate::backup::MAX_STATES
        {
            return Err(crate::backup::refused(
                "limit",
                "This history exceeds the portable backup bounds.",
            ));
        }
        let mut states = Vec::new();
        let mut artifacts = HashMap::new();
        let mut ids: Vec<_> = self.states.keys().collect();
        ids.sort();
        for id in ids {
            let s = &self.states[id];
            if s.checked.get().is_none() {
                let bytes = self.reconstruct(id)?;
                let pages = pdfcraft_model::pages(
                    &pdfcraft_cos::Document::open(Arc::clone(&bytes))
                        .map_err(|_| corrupt("A stored history state cannot reopen."))?,
                )
                .len();
                let _ = s.checked.set((crate::backup::hash(&bytes), pages));
            }
            let (hash, pages) = s.checked.get().ok_or_else(|| corrupt("A stored history state was not checked."))?;
            let (kind, base, data) = match &s.storage {
                Storage::Baseline(b) => ("baseline", None, Arc::clone(b)),
                Storage::Full(b) => ("snapshot", None, Arc::clone(b)),
                Storage::Segment { parent, bytes } => {
                    ("segment", Some(parent.clone()), Arc::clone(bytes))
                }
            };
            let name = format!("{}.{}", id, if base.is_some() { "seg" } else { "pdf" });
            states.push(json!({"state_id":id,"length":s.length,"digest":hash,"pages":pages,"kind":kind,"artifact":name,"base":base,"parent":s.backup_parent,"ops":s.backup_ops,"native_ops":s.ops}));
            artifacts.insert(name, data);
        }
        Ok(crate::backup::Snapshot {
            states,
            artifacts,
            cursor: json!({"initial":self.initial,"current":self.current,"saved":self.saved,"undo":self.undo.iter().map(|c|self.imported_changes.get(&c.change_id).cloned().unwrap_or_else(||c.change_record())).collect::<Vec<_>>(),"redo":self.redo.iter().map(|c|self.imported_changes.get(&c.change_id).cloned().unwrap_or_else(||c.change_record())).collect::<Vec<_>>()}),
        })
    }

    pub fn from_backup(
        body: &Value,
        artifacts: &HashMap<String, Arc<Vec<u8>>>,
    ) -> Result<Self, ErrorBody> {
        let cursor = &body["cursor"];
        let mut states = HashMap::new();
        let mut bytes = 0u64;
        let source_states = body["states"]
            .as_array()
            .ok_or_else(|| corrupt("No backup states."))?;
        let by: HashMap<_, _> = source_states
            .iter()
            .filter_map(|s| s["state_id"].as_str().map(|id| (id, s)))
            .collect();
        for row in body["states"]
            .as_array()
            .ok_or_else(|| corrupt("No backup states."))?
        {
            let id = row["state_id"]
                .as_str()
                .ok_or_else(|| corrupt("Invalid state id."))?
                .to_owned();
            let data = Arc::clone(
                artifacts
                    .get(row["artifact"].as_str().unwrap_or(""))
                    .ok_or_else(|| corrupt("Missing artifact."))?,
            );
            let storage = match row["kind"].as_str() {
                Some("segment") => Storage::Segment {
                    parent: row["base"]
                        .as_str()
                        .ok_or_else(|| corrupt("Missing base."))?
                        .to_owned(),
                    bytes: data,
                },
                Some("baseline") => Storage::Baseline(data),
                _ => Storage::Full(data),
            };
            let complete = crate::backup::rebuild(body, artifacts, &id)?;
            let parent = row["parent"].as_str().map(str::to_owned);
            let all_ops = row["ops"]
                .as_array()
                .cloned()
                .ok_or_else(|| corrupt("Missing operation log."))?;
            let own_ops = if body["version"] == 1 {
                let prefix = parent
                    .as_ref()
                    .and_then(|id| by.get(id.as_str()))
                    .and_then(|s| s["ops"].as_array())
                    .map_or(0, Vec::len);
                all_ops
                    .get(prefix..)
                    .ok_or_else(|| corrupt("Invalid v1 operation prefix."))?
                    .to_vec()
            } else {
                all_ops
            };
            let mut count = own_ops.len() as u64;
            let mut at = parent.as_deref();
            if body["version"] == 1 {
                count = row["ops"].as_array().map_or(0, Vec::len) as u64;
            } else {
                while let Some(id) = at {
                    let row = by
                        .get(id)
                        .ok_or_else(|| corrupt("Missing operation parent."))?;
                    count += row["ops"].as_array().map_or(0, Vec::len) as u64;
                    at = row["parent"].as_str();
                }
            }
            let state = StoredState {
                id: id.clone(),
                digest: digest(&complete),
                length: complete.len(),
                ops: row["native_ops"].as_u64().unwrap_or(count),
                backup_parent: parent,
                backup_ops: own_ops,
                storage,
                checked: OnceLock::new(),
            };
            bytes = bytes
                .checked_add(state.charged())
                .ok_or_else(|| corrupt("History byte overflow."))?;
            states.insert(id, state);
        }
        if bytes > DEFAULT_MAX_BYTES {
            return Err(crate::backup::refused(
                "limit",
                "The restored history exceeds this build's memory budget.",
            ));
        }
        let records = |name: &str| -> Result<Vec<CommitRecord>, ErrorBody> {
            cursor[name]
                .as_array()
                .ok_or_else(|| corrupt("Missing history stack."))?
                .iter()
                .map(|row| {
                    let get = |key: &str| {
                        row[key]
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| corrupt("Malformed history change."))
                    };
                    let after = get("after_state_id")?;
                    Ok(CommitRecord {
                        change_id: get("change_id")?,
                        label: get("label")?,
                        before_state_id: get("before_state_id")?,
                        digest: states
                            .get(&after)
                            .ok_or_else(|| corrupt("Missing history state."))?
                            .digest
                            .clone(),
                        after_state_id: after,
                        revision_before: 0,
                        revision: 0,
                        pages: row["pages"]
                            .as_array()
                            .map(|v| {
                                v.iter()
                                    .filter_map(Value::as_u64)
                                    .map(|n| n as usize)
                                    .collect()
                            })
                            .unwrap_or_default(),
                        layout_changed: row["layout_changed"].as_bool().unwrap_or(false),
                        request_id: None,
                        token: None,
                    })
                })
                .collect()
        };
        let undo = records("undo")?;
        let redo = records("redo")?;
        Ok(Self {
            initial: cursor["initial"].as_str().unwrap_or("").to_owned(),
            current: cursor["current"].as_str().unwrap_or("").to_owned(),
            saved: cursor["saved"].as_str().unwrap_or("").to_owned(),
            states,
            undo,
            redo,
            max_bytes: DEFAULT_MAX_BYTES,
            bytes,
            gone: VecDeque::new(),
            imported_changes: cursor["undo"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(cursor["redo"].as_array().into_iter().flatten())
                .filter_map(|v| v["change_id"].as_str().map(|id| (id.to_owned(), v.clone())))
                .collect(),
        })
    }

    pub fn current_bytes(&self) -> Result<Arc<Vec<u8>>, ErrorBody> {
        self.reconstruct(&self.current)
    }
    pub fn current_id(&self) -> &str {
        &self.current
    }
}
fn corrupt(message: &str) -> ErrorBody {
    ErrorBody::new(INTEGRITY_FAILED, message).reason("history_integrity")
}

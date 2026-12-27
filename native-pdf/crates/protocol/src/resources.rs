//! Session-owned immutable result bytes, bounded by count and bytes with LRU eviction.
//! The worker serializes access; a read's Arc keeps its bytes alive for its entire encoding.

use crate::errors::{ErrorBody, INTERNAL, INVALID_ARGUMENT, UNAVAILABLE, VERSION_GONE};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

struct Resource {
    session: String,
    data: Arc<Vec<u8>>,
    mime: String,
}

pub struct Resources {
    pub max_bytes: usize,
    pub max_count: usize,
    held_bytes: usize,
    entries: HashMap<String, Resource>,
    lru: VecDeque<String>,
    evicted: usize,
}

impl Resources {
    pub fn new(max_bytes: usize, max_count: usize) -> Self {
        Self {
            max_bytes,
            max_count,
            held_bytes: 0,
            entries: HashMap::new(),
            lru: VecDeque::new(),
            evicted: 0,
        }
    }

    pub fn add(
        &mut self,
        session: &str,
        data: Vec<u8>,
        mime: String,
        version: Option<String>,
    ) -> Result<Value, ErrorBody> {
        let length = data.len();
        if length > self.max_bytes || self.max_count == 0 {
            return Err(ErrorBody::new(
                UNAVAILABLE,
                "This result is larger than the worker may hold.",
            )
            .reason("resource_too_large")
            .detail("length", json!(length))
            .detail("limit", json!(self.max_bytes)));
        }
        let handle = self.new_handle()?;
        while self.entries.len() >= self.max_count || self.held_bytes > self.max_bytes - length {
            let Some(oldest) = self.lru.front().cloned() else {
                return Err(ErrorBody::new(
                    INTERNAL,
                    "The resource ownership index is inconsistent.",
                ));
            };
            self.drop_handle(&oldest);
            self.evicted = self.evicted.saturating_add(1);
        }
        let mut descriptor = json!({"handle": handle, "mime": mime, "length": length});
        if let Some(version) = version {
            descriptor["version"] = json!(version);
        }
        self.held_bytes += length;
        self.entries.insert(
            handle.clone(),
            Resource {
                session: session.to_owned(),
                // Move the engine's byte buffer without copying its potentially large payload.
                data: Arc::new(data),
                mime,
            },
        );
        self.lru.push_back(handle);
        Ok(descriptor)
    }

    fn new_handle(&self) -> Result<String, ErrorBody> {
        for _ in 0..8 {
            let mut bytes = [0_u8; 12];
            getrandom::fill(&mut bytes)
                .map_err(|_| ErrorBody::new(INTERNAL, "Cannot allocate a resource identity."))?;
            let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            let handle = format!("r_{suffix}");
            if !self.entries.contains_key(&handle) {
                return Ok(handle);
            }
        }
        Err(ErrorBody::new(
            INTERNAL,
            "Cannot allocate a unique resource identity.",
        ))
    }

    pub fn read(
        &mut self,
        session: &str,
        handle: &str,
        offset: u64,
        length: u64,
        chunk: usize,
    ) -> Result<Value, ErrorBody> {
        let entry = self
            .entries
            .get(handle)
            .filter(|entry| entry.session == session)
            .ok_or_else(|| expired(handle))?;
        let data = Arc::clone(&entry.data);
        let mime = entry.mime.clone();
        // A successful pin counts as access even if the requested range is refused.
        self.lru.retain(|h| h != handle);
        self.lru.push_back(handle.to_owned());
        let total = data.len();
        if offset > total as u64 {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "offset is past the end of the resource.",
            )
            .detail("offset", json!(offset))
            .detail("length", json!(total)));
        }
        // offset <= total, so this conversion and the resulting slice bounds are valid.
        let start = offset as usize;
        let take = (length.min(chunk as u64) as usize).min(total - start);
        let end = start + take;
        let piece = data
            .get(start..end)
            .ok_or_else(|| ErrorBody::new(INTERNAL, "Invalid resource range."))?;
        Ok(
            json!({"handle": handle, "offset": offset, "length": take, "total": total,
                  "eof": end >= total, "mime": mime, "data": STANDARD.encode(piece)}),
        )
    }

    pub fn release(&mut self, session: &str, handle: &str) -> bool {
        if !self
            .entries
            .get(handle)
            .is_some_and(|entry| entry.session == session)
        {
            return false;
        }
        self.drop_handle(handle);
        true
    }

    fn drop_handle(&mut self, handle: &str) {
        if let Some(entry) = self.entries.remove(handle) {
            self.held_bytes -= entry.data.len();
        }
        self.lru.retain(|h| h != handle);
    }

    pub fn drop_session(&mut self, session: &str) {
        let handles: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.session == session)
            .map(|(handle, _)| handle.clone())
            .collect();
        for handle in handles {
            self.drop_handle(&handle);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
        self.held_bytes = 0;
    }

    pub fn report(&self) -> Value {
        json!({"handles": self.entries.len(), "bytes": self.held_bytes, "evicted": self.evicted})
    }
}

fn expired(handle: &str) -> ErrorBody {
    ErrorBody::new(
        VERSION_GONE,
        "That resource is no longer held; request the data again.",
    )
    .reason("resource_expired")
    .detail("handle", json!(handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_budget_evicts_lru_but_rejected_insert_preserves_existing_data() {
        let mut pool = Resources::new(4, 3);
        let first = pool.add("a", vec![1, 2], "x".into(), None).unwrap();
        let second = pool.add("b", vec![3, 4], "x".into(), None).unwrap();
        let h1 = first["handle"].as_str().unwrap();
        let h2 = second["handle"].as_str().unwrap();
        assert!(pool.read("a", h1, 0, 2, 2).is_ok());
        assert!(pool.add("c", vec![0; 5], "x".into(), None).is_err());
        assert_eq!(pool.report()["handles"], 2);
        pool.add("c", vec![5, 6], "x".into(), None).unwrap();
        assert!(pool.read("a", h1, 0, 2, 2).is_ok());
        assert_eq!(
            pool.read("b", h2, 0, 2, 2).unwrap_err().reason,
            "resource_expired"
        );
        assert_eq!(pool.report(), json!({"handles":2,"bytes":4,"evicted":1}));
        pool.clear();
        assert_eq!(pool.report()["bytes"], 0);
    }
}

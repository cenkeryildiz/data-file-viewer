//! Plain draft identities shared with the protocol coordinator; never native handles.
use dfv_pdf_protocol::errors::{CANCELLED, ErrorBody, INVALID_ARGUMENT};
use serde_json::{Map, Value};
use std::collections::VecDeque;

pub const MAX_BYTES: usize = 16 << 20;
/// The largest source and as much again as an edit may add to it.
pub const MAX_CANDIDATE: usize = crate::capabilities::MAX_SOURCE_BYTES as usize + MAX_BYTES;
const MAX_EDITORS: usize = 256;
#[derive(Default)]
pub struct DraftGate {
    latest: VecDeque<(String, Option<u64>)>,
}
pub fn superseded() -> ErrorBody {
    ErrorBody::new(
        CANCELLED,
        "A newer draft or closed editor superseded this preparation.",
    )
    .reason("superseded")
}
pub fn editor(params: &Map<String, Value>) -> Result<Option<(&str, u64)>, ErrorBody> {
    let Some(id) = params
        .get("editor")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if id.len() > 256 {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "The editor identity is too long.",
        ));
    }
    let generation = match params.get("generation") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .filter(|n| *n <= 9_007_199_254_740_991)
            .ok_or_else(|| {
                ErrorBody::new(INVALID_ARGUMENT, "Give a safe unsigned draft generation.")
            })?,
    };
    Ok(Some((id, generation)))
}
impl DraftGate {
    pub fn admit(&mut self, id: &str, generation: u64) -> bool {
        if self
            .latest
            .iter()
            .find(|(k, _)| k == id)
            .is_some_and(|(_, g)| g.is_none_or(|g| generation < g))
        {
            return false;
        }
        self.set(id, Some(generation));
        true
    }
    fn set(&mut self, id: &str, generation: Option<u64>) {
        self.latest.retain(|(k, _)| k != id);
        self.latest.push_back((id.to_owned(), generation));
        while self.latest.len() > MAX_EDITORS {
            self.latest.pop_front();
        }
    }
    pub fn close(&mut self, id: &str) -> Result<(), ErrorBody> {
        if id.len() > 256 {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "The editor identity is too long.",
            ));
        }
        self.set(id, None);
        Ok(())
    }
    pub fn current(&self, editor: Option<(&str, u64)>) -> bool {
        editor.is_none_or(|(id, g)| {
            self.latest
                .iter()
                .find(|(k, _)| k == id)
                .is_some_and(|(_, v)| *v == Some(g))
        })
    }
}
pub struct Held {
    pub token: String,
    pub editor: Option<String>,
    pub page: usize,
    pub key: String,
    pub bytes: usize,
    pub fallback_id: Option<String>,
    pub control: Option<dfv_pdf_protocol::ExecutionControl>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn generations_and_closed_editors_reject_old_work() {
        let mut gate = DraftGate::default();
        assert!(gate.admit("editor", 2));
        assert!(!gate.admit("editor", 1));
        assert!(gate.current(Some(("editor", 2))));
        assert!(!gate.current(Some(("editor", 1))));
        gate.close("editor").unwrap();
        assert!(!gate.admit("editor", u64::MAX));
    }
    #[test]
    fn editor_gate_is_bounded_and_inputs_checked() {
        let mut gate = DraftGate::default();
        for n in 0..300 {
            assert!(gate.admit(&n.to_string(), n));
        }
        assert_eq!(gate.latest.len(), 256);
        assert!(!gate.current(Some(("0", 0))));
        for value in [
            json!({"editor":"e","generation":-1}),
            json!({"editor":"e","generation":true}),
            json!({"editor":"e","generation":9_007_199_254_740_992_u64}),
            json!({"editor":"x".repeat(257)}),
        ] {
            assert!(editor(value.as_object().unwrap()).is_err());
        }
        assert!(gate.close(&"x".repeat(257)).is_err());
    }
}

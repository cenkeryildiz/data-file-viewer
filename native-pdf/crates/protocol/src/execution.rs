//! Cooperative cancellation for one serialized engine invocation.
use crate::errors::{CANCELLED, ErrorBody, TIMEOUT};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

#[derive(Clone, Default)]
pub struct ExecutionControl(Arc<AtomicU8>);

impl ExecutionControl {
    pub fn cancel(&self) {
        let _ = self
            .0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn timeout(&self) {
        let _ = self
            .0
            .compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }
    pub fn is_timed_out(&self) -> bool {
        self.0.load(Ordering::Acquire) == 2
    }
    pub fn check(&self) -> Result<(), ErrorBody> {
        if self.is_timed_out() {
            Err(ErrorBody::new(
                TIMEOUT,
                "The read exceeded its execution deadline.",
            ))
        } else if self.is_cancelled() {
            Err(ErrorBody::new(CANCELLED, "The request was cancelled."))
        } else {
            Ok(())
        }
    }
}

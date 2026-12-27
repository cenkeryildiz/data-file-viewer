//! PDF engine worker protocol v1, as `Python/pdf_creator/docs/ENGINE_HOST_CONTRACT.md` defines it (the
//! Python reference worker `pdf_parts/pdf_worker.py` was removed on 21 December 2026; see Kod git history): NDJSON frames of at most 8 MiB, version
//! negotiation, typed error envelopes, the wire-method table and request-id retry rules.
//! Common framing only; engine state lives in the engine crate.
#![forbid(unsafe_code)]

pub mod errors;
pub mod execution;
pub mod framing;
pub mod methods;
pub mod pyfmt;
pub mod resources;
pub mod scheduled;
pub mod worker;

pub use worker::{
    BinaryResult, Call, ConcurrentControl, Engine, EngineResult, Limits, NoEngine, Outcome, Worker,
    not_implemented, serve, serve_stub,
};

pub use execution::ExecutionControl;
pub use scheduled::{SchedulingLimits, serve_scheduled, serve_scheduled_with_limits};

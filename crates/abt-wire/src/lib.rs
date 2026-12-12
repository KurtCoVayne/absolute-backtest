//! The types and messages the three layers share, and nothing else
//! (`docs/spec/04-protocol.md`, P-1.1; decision A-D2): the scalar types of
//! D-2.1, hashes (BLAKE3, A-6), canonical forms for hashing (RFC 8785, P-6),
//! the frame codec (P-2.2), the FlatBuffers messages compiled from
//! `schema/abt.fbs` by planus, tables as Arrow IPC frames (P-4), and the
//! moving of frames: an in-process channel pair and a Unix socket carrying
//! the same bytes, with the request and response exchange every service and
//! client speaks (P-2.1 to P-2.4; docs/spec/ERRATA.md, E-29). No function
//! here interprets a relation or answers a request; the calendar arithmetic
//! of durations and the chain filters of D-4.4 are here because two layers
//! must compute them identically.

pub mod canonical;
pub mod chain;
pub mod convert;
pub mod frame;
pub mod hash;
pub mod memory;
pub mod rpc;
pub mod scalar;
pub mod table;
pub mod transport;

/// The code planus generates from `schema/abt.fbs`: owned types that derive
/// serde, zero-copy readers (`…Ref`) and their conversions.
#[allow(clippy::all, clippy::pedantic, unused_imports, dead_code, non_camel_case_types, missing_docs)]
pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/abt_generated.rs"));
}

pub use canonical::{to_canonical_json, Canonical, CanonicalError};
pub use frame::{Frame, FrameError, FrameKind};
pub use generated::abt::wire::{Envelope, EnvelopeRef, Error as ErrorMessage, ErrorCode, Hello, Layer, Message};
pub use hash::{BindingId, Hash, PlanHash, RunId, TrialId, VersionId};
pub use scalar::{Entity, Label, Seq, Time};

/// The protocol version a peer announces in `Hello` (P-2.3, P-7). 1.3 adds
/// the fields the delivery of aggregate answers needs (ERRATA E-155); 1.4
/// adds a run request's `history`, `threads` and `evaluator` (ERRATA E-180);
/// 1.5 adds the fields levels need: a stream's `counted` relations and an
/// aggregate request's `finite`, `own_buckets` and `session` (ERRATA E-220).
pub const PROTOCOL: &str = "1.5";

/// The words every halt of a run that keeps only its window (a run request's
/// `history`, 1.4) carries when the run met what is behind that window: a
/// read whose rows the horizon dropped (ERRATA E-180), or a tuple received
/// too long after its bar (`LATE_BEHIND_WINDOW`, E-181). The query layer
/// reads them in the run's status (`KernelResponse.status`, a free string)
/// and asks the run again with its whole history: the words are part of
/// protocol 1.4, held by `tests/schema.rs`, and a peer that changes them
/// changes the protocol.
pub const BEHIND_WINDOW: &str = "behind the window the run keeps";

/// The words of the halt of a run that keeps only its window when a tuple
/// is received too long after its bar for what the run still holds (ERRATA
/// E-181): `BEHIND_WINDOW`, for a tuple.
pub const LATE_BEHIND_WINDOW: &str = "received behind the window the run keeps";

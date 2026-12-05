//! Lean's elaborator inside a Rust process: runtime start-up, and the check engine as an
//! [`Engine`] callable from any thread. See NOTES.md for the start-up sequence, the threading
//! rules and the locks inside Lean's runtime.
pub mod engine;
pub mod footprint;
pub mod reclaim;
pub mod rtstats;
pub mod runtime;
pub mod sys;
pub mod threadmem;

pub use engine::{EmbeddedEngine, KillMode, KillPolicy, Outcome};
pub use lf_core::{CancelToken, CheckRequest, CheckResponse, Engine};
pub use runtime::{Runtime, RuntimeConfig};

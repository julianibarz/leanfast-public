//! Shared parts of leanfast: the engine contract, lock-free hand-over primitives, the wire protocol,
//! the whole-file result cache, the verdict log and the configuration.

pub mod engine;
pub mod json;
pub mod sync;

pub use engine::{CancelToken, CheckRequest, CheckResponse, Engine};
pub mod bugs;
pub mod cache;
pub mod identity;
pub mod janitor;
pub mod platform;
pub mod proto;
pub mod restart;
pub mod roots;
pub mod config;
pub mod allocstat;
pub mod sym;
pub mod threadmem;
pub mod verdict;

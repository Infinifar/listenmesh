//! # lmp-client
//!
//! Reference client for the ListenMesh Protocol (LMP): transport, session state
//! machine and reconnect handling.
//!
//! Client-side clock probing and timeline scheduling use caller-supplied
//! monotonic timestamps.
#![forbid(unsafe_code)]

pub mod probe;
#[cfg(feature = "quic")]
pub mod quic;
pub mod session;
pub mod timeline;
pub mod web;

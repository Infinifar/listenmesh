//! # lmp-server
//!
//! Reference server for the ListenMesh Protocol (LMP): one actor per room,
//! sharding and persistence.
//!
//! The room actor owns a single room and exchanges encoded protocol messages
//! through bounded queues.
#![forbid(unsafe_code)]

pub mod drift;
mod limits;
pub mod quic;
pub mod room;
pub mod sharding;
pub mod storage;

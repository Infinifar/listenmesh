//! # lmp-core
//!
//! Core building blocks of the ListenMesh Protocol (LMP): the wire message set,
//! its canonical encoding, clock estimation, timeline position and drift control.
//!
//! Implements wire version 0 of the
//! [LMP draft specification](https://github.com/Infinifar/listenmesh/blob/main/docs/protocol.md).
//!
//! - [`message`]: the core message set and [`message::Envelope`].
//! - [`codec`]: canonical postcard encoding with strict decoding.
//! - [`clock`]: monotonic clock and room-clock offset/skew estimation.
//! - [`drift`]: playback rate and seek decisions from measured drift.
//! - [`time`]: monotonic time, position, epoch/revision and rate primitives.
//! - [`timeline`]: media position derived from the room clock.
#![forbid(unsafe_code)]

extern crate alloc;

pub mod clock;
pub mod codec;
pub mod drift;
pub mod message;
pub mod time;
pub mod timeline;

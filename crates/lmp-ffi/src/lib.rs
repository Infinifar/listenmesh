//! Typed Swift and Kotlin bindings for the ListenMesh Protocol core.
#![forbid(unsafe_code)]

mod clock;
mod envelope;
mod error;
mod playback;
mod room;
mod wire_types;

pub use clock::{ClockEstimate, LocalClock, RoomClockEstimator};
pub use envelope::{
    ClientEnvelope, ServerEnvelope, decode_client_envelope, decode_server_envelope,
    encode_client_envelope, encode_server_envelope, max_envelope_size, protocol_version,
};
pub use error::LmpError;
pub use playback::{PlaybackDriftController, position_at};
pub use room::{
    PlaybackTarget, PlayerAdapter, PlayerSample, RoomClient, RoomError, RoomRouteIssue, RoomStatus,
    RoomTransport, room_from_invite, room_invite_link,
};
#[doc(hidden)]
pub use wire_types::ClientIdParts;
pub use wire_types::{client_id_from_bytes, client_id_to_bytes};

uniffi::setup_scaffolding!();

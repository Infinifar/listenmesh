//! QUIC endpoint configuration and control framing for the LMP v0 binding.
#![forbid(unsafe_code)]

mod endpoint;
mod frame;
mod membership;
mod probe;
mod receive_sockets;
mod routing;

pub use endpoint::{
    ALPN, EndpointError, client_endpoint, client_endpoint_with_udp_recv_buffer, has_lmp_alpn,
    server_endpoint, server_endpoint_with_udp_recv_buffer, server_endpoint_with_udp_recv_sockets,
};
pub use frame::{
    FrameError, FrameReader, read_frame, read_stream_frame, write_frame, write_shared_frame,
    write_stream_frame,
};
pub use membership::{
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, RESUME_EXPIRED_CLOSE_CODE,
    SUPERSEDED_CLOSE_CODE,
};
pub use probe::{PROBE_DATAGRAM_SIZE, decode_probe_datagram, encode_probe_datagram};
pub use routing::{
    MAX_ROUTED_ROOM_BYTES, ROOM_ROUTE_EXTENSION, ROOM_UNAVAILABLE_CLOSE_CODE,
    WRONG_NODE_CLOSE_CODE, decode_room_route, encode_room_route,
};

/// Application close code for a planned server restart (LMP §6.8).
pub const RESTART_CLOSE_CODE: u32 = 1012;
/// Default restart delay when the peer closes before its notice can be read.
pub const DEFAULT_RESTART_RETRY_MS: u32 = 1_000;
/// Application close code for a temporary admission rate limit.
pub const ADMISSION_RATE_LIMITED_CLOSE_CODE: u32 = 12;
/// Application close code for an exhausted member control budget.
pub const CONTROL_RATE_LIMITED_CLOSE_CODE: u32 = 13;

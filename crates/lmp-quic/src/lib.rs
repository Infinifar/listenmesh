//! QUIC endpoint configuration and control framing for the LMP v0 binding.
#![forbid(unsafe_code)]

mod endpoint;
mod frame;
mod membership;

pub use endpoint::{ALPN, EndpointError, client_endpoint, has_lmp_alpn, server_endpoint};
pub use frame::{FrameError, read_frame, write_frame};
pub use membership::{
    MEMBERSHIP_EXTENSION, MembershipProof, MembershipSecret, RESUME_EXPIRED_CLOSE_CODE,
    SUPERSEDED_CLOSE_CODE,
};

//! Opt-in membership authentication on the QUIC control stream.

use core::fmt;

use lmp_core::message::{ClientId, Extension};
use quinn::Connection;
use subtle::ConstantTimeEq as _;

/// Capability and extension name for the credential exchange after Hello.
pub const MEMBERSHIP_EXTENSION: &str = "x.lmp.membership";
/// QUIC application close code for a replaced room connection.
pub const SUPERSEDED_CLOSE_CODE: u32 = 10;
/// QUIC application close code requesting fresh admission for an expired membership.
pub const RESUME_EXPIRED_CLOSE_CODE: u32 = 11;

const EXPORTER_LABEL: &[u8] = b"EXPORTER-ListenMesh-v0-membership";
const SECRET_BYTES: usize = 32;
const RESUME: u8 = 1;
const JOIN: u8 = 2;

/// A 256-bit room admission token or per-membership resume secret.
#[derive(Clone, Copy)]
pub struct MembershipSecret([u8; SECRET_BYTES]);

impl MembershipSecret {
    /// Wraps a provisioned secret, such as a random room admission token.
    #[must_use]
    pub const fn new(bytes: [u8; SECRET_BYTES]) -> Self {
        Self(bytes)
    }

    /// Exposes the secret for writing to a private membership checkpoint.
    #[must_use]
    pub const fn to_bytes(self) -> [u8; SECRET_BYTES] {
        self.0
    }

    /// Derives the initial key for this client from a completed QUIC handshake.
    #[must_use]
    pub fn from_connection(connection: &Connection, client_id: ClientId) -> Option<Self> {
        let mut bytes = [0; SECRET_BYTES];
        connection
            .export_keying_material(&mut bytes, EXPORTER_LABEL, &client_id.0)
            .ok()?;
        Some(Self(bytes))
    }

    /// Compares two secrets without a data-dependent early exit.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }
}

impl fmt::Debug for MembershipSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MembershipSecret([redacted])")
    }
}

/// Optional credentials sent by a client that advertises the membership capability.
#[derive(Clone, Copy, Debug, Default)]
pub struct MembershipProof {
    /// Key from a previous accepted connection. A fresh join omits it.
    pub resume: Option<MembershipSecret>,
    /// Room admission token, if configured by the caller.
    pub join: Option<MembershipSecret>,
}

impl MembershipProof {
    /// Builds the handshake extension that follows Hello on the same stream.
    #[must_use]
    pub fn into_extension(self) -> Extension {
        let flags =
            (u8::from(self.resume.is_some()) * RESUME) | (u8::from(self.join.is_some()) * JOIN);
        let mut payload = vec![flags];
        for secret in [self.resume, self.join].into_iter().flatten() {
            payload.extend_from_slice(&secret.0);
        }
        Extension {
            name: MEMBERSHIP_EXTENSION.into(),
            payload,
        }
    }

    /// Decodes one complete membership extension and rejects unknown flags or extra bytes.
    #[must_use]
    pub fn from_extension(extension: &Extension) -> Option<Self> {
        let (&flags, mut bytes) = extension.payload.split_first()?;
        if extension.name != MEMBERSHIP_EXTENSION || flags & !(RESUME | JOIN) != 0 {
            return None;
        }
        let mut read = |flag| {
            if flags & flag == 0 {
                return Some(None);
            }
            let (secret, rest) = bytes.split_at_checked(SECRET_BYTES)?;
            bytes = rest;
            Some(Some(MembershipSecret(secret.try_into().ok()?)))
        };
        let resume = read(RESUME)?;
        let join = read(JOIN)?;
        bytes.is_empty().then_some(Self { resume, join })
    }
}

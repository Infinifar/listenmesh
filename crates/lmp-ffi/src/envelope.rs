use lmp_core::codec::{self, Body};
use lmp_core::message::{ClientMessage, Envelope, PROTOCOL_VERSION, ServerMessage};
use lmp_core::time::{Epoch, Rev};

use crate::LmpError;

/// An LMP envelope traveling from a client to a server.
#[derive(Clone, Debug, uniffi::Record)]
pub struct ClientEnvelope {
    /// Wire protocol version.
    pub version: u16,
    /// Sender's view of the room epoch.
    pub epoch: Epoch,
    /// Sender's view of the room revision.
    pub revision: Rev,
    /// Typed client message.
    pub body: ClientMessage,
}

/// An LMP envelope traveling from a server to a client.
#[derive(Clone, Debug, uniffi::Record)]
pub struct ServerEnvelope {
    /// Wire protocol version.
    pub version: u16,
    /// Authoritative room epoch.
    pub epoch: Epoch,
    /// Authoritative room revision.
    pub revision: Rev,
    /// Typed server message.
    pub body: ServerMessage,
}

/// The supported LMP wire version.
#[uniffi::export]
#[must_use]
pub fn protocol_version() -> u16 {
    PROTOCOL_VERSION
}

/// The greatest permitted size of a single encoded envelope, in bytes.
#[uniffi::export]
#[must_use]
pub fn max_envelope_size() -> u32 {
    u32::try_from(codec::MAX_MESSAGE_SIZE).unwrap_or(u32::MAX)
}

/// Encode a client envelope as canonical LMP bytes.
/// # Errors
/// Returns an error over an unsupported version, invalid extension, or oversized envelope.
#[uniffi::export]
pub fn encode_client_envelope(envelope: ClientEnvelope) -> Result<Vec<u8>, LmpError> {
    encode(
        envelope.version,
        envelope.epoch,
        envelope.revision,
        envelope.body,
    )
}

/// Decode a complete client envelope from canonical LMP bytes.
/// # Errors
/// Returns an error when the codec rejects the bytes.
#[uniffi::export]
pub fn decode_client_envelope(bytes: Vec<u8>) -> Result<ClientEnvelope, LmpError> {
    let Envelope {
        ver,
        epoch,
        rev,
        body,
    } = codec::decode(&bytes)?;
    Ok(ClientEnvelope {
        version: ver,
        epoch,
        revision: rev,
        body,
    })
}

/// Encode a server envelope as canonical LMP bytes.
/// # Errors
/// Returns an error over an unsupported version, invalid extension, or oversized envelope.
#[uniffi::export]
pub fn encode_server_envelope(envelope: ServerEnvelope) -> Result<Vec<u8>, LmpError> {
    encode(
        envelope.version,
        envelope.epoch,
        envelope.revision,
        envelope.body,
    )
}

/// Decode a complete server envelope from canonical LMP bytes.
/// # Errors
/// Returns an error when the codec rejects the bytes.
#[uniffi::export]
pub fn decode_server_envelope(bytes: Vec<u8>) -> Result<ServerEnvelope, LmpError> {
    let Envelope {
        ver,
        epoch,
        rev,
        body,
    } = codec::decode(&bytes)?;
    Ok(ServerEnvelope {
        version: ver,
        epoch,
        revision: rev,
        body,
    })
}

fn encode<B: Body>(
    version: u16,
    epoch: Epoch,
    revision: Rev,
    body: B,
) -> Result<Vec<u8>, LmpError> {
    if version != PROTOCOL_VERSION {
        return Err(LmpError::UnsupportedVersion {
            got: version,
            supported: PROTOCOL_VERSION,
        });
    }
    Ok(codec::encode(&Envelope::new(epoch, revision, body))?)
}

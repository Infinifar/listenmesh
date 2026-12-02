//! Padding for the native QUIC clock probe request.

use lmp_core::codec::{CodecError, decode, encode};
use lmp_core::message::{ClientEnvelope, ClientMessage, Envelope, Probe};
use lmp_core::time::{Epoch, Rev};

/// Size of a padded QUIC probe request. The largest v0 reply fits in this budget.
pub const PROBE_DATAGRAM_SIZE: usize = 64;

/// Encodes a Probe as an envelope length byte, the envelope, and zero padding.
/// # Errors
/// Returns a codec error if the envelope cannot be encoded within the budget.
pub fn encode_probe_datagram(epoch: Epoch, rev: Rev, probe: Probe) -> Result<Vec<u8>, CodecError> {
    let mut bytes = encode(&Envelope::new(epoch, rev, ClientMessage::Probe(probe)))?;
    if bytes.len() >= PROBE_DATAGRAM_SIZE {
        return Err(CodecError::TooLarge {
            len: bytes.len(),
            max: PROBE_DATAGRAM_SIZE - 1,
        });
    }
    let len = u8::try_from(bytes.len()).unwrap_or_default();
    bytes.reserve(PROBE_DATAGRAM_SIZE - bytes.len());
    bytes.insert(0, len);
    bytes.resize(PROBE_DATAGRAM_SIZE, 0);
    Ok(bytes)
}

/// Decodes one padded or compact QUIC Probe. The caller supplies the entire
/// datagram length as its reply budget.
#[must_use]
pub fn decode_probe_datagram(bytes: &[u8]) -> Option<ClientEnvelope> {
    let encoded = match bytes.len() {
        PROBE_DATAGRAM_SIZE => {
            let (&len, rest) = bytes.split_first()?;
            let (envelope, padding) = rest.split_at_checked(usize::from(len))?;
            if padding.iter().any(|byte| *byte != 0) {
                return None;
            }
            envelope
        }
        len if len < PROBE_DATAGRAM_SIZE => bytes,
        _ => return None,
    };
    let probe = decode::<ClientMessage>(encoded).ok()?;
    matches!(probe.body, ClientMessage::Probe(_)).then_some(probe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    use lmp_core::message::{ProbeReply, ServerMessage};
    use lmp_core::time::HostTime;

    #[test]
    fn padded_probes_match_the_transport_vector() -> Result<(), Box<dyn std::error::Error>> {
        let probe = Probe {
            seq: 1,
            t0: 1_000_000_007,
        };
        let request = encode_probe_datagram(Epoch(3), Rev(5), probe)?;
        let mut wire = String::with_capacity(2 * request.len());
        for byte in request {
            write!(wire, "{byte:02x}")?;
        }
        assert_eq!(wire, include_str!("../tests/golden/probe-v0.1.hex").trim());
        Ok(())
    }

    #[test]
    fn padding_covers_the_largest_v0_reply_and_validates_every_padding_byte()
    -> Result<(), CodecError> {
        let epoch = Epoch(u64::MAX);
        let rev = Rev(u64::MAX);
        let probe = Probe {
            seq: u32::MAX,
            t0: u64::MAX,
        };
        let mut request = encode_probe_datagram(epoch, rev, probe)?;
        let compact = encode(&Envelope::new(epoch, rev, ClientMessage::Probe(probe)))?;
        assert_eq!(
            decode_probe_datagram(&request),
            decode_probe_datagram(&compact)
        );
        let reply = encode(&Envelope::new(
            epoch,
            rev,
            ServerMessage::ProbeReply(ProbeReply {
                seq: probe.seq,
                t0: probe.t0,
                t1: HostTime(u64::MAX),
                t2: HostTime(u64::MAX),
            }),
        ))?;
        assert!(reply.len() <= request.len());
        request[PROBE_DATAGRAM_SIZE - 1] = 1;
        assert!(decode_probe_datagram(&request).is_none());
        Ok(())
    }
}

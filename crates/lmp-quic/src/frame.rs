use lmp_core::codec::MAX_MESSAGE_SIZE;
use quinn::{ReadExactError, RecvStream, SendStream, WriteError};

/// An encoded control frame could not be read or written.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FrameError {
    /// A frame cannot contain an empty envelope.
    #[error("empty QUIC control frame")]
    Empty,
    /// The announced payload exceeds the LMP envelope cap.
    #[error("QUIC control frame payload length {length} exceeds {MAX_MESSAGE_SIZE} bytes")]
    TooLarge {
        /// Announced payload length in bytes.
        length: u64,
    },
    /// The stream closed during a frame, or reading from it failed.
    #[error("could not read QUIC control frame: {0}")]
    Read(#[from] ReadExactError),
    /// The frame could not be fully written to the stream.
    #[error("could not write QUIC control frame: {0}")]
    Write(#[from] WriteError),
}

/// Reads one QUIC-varint-prefixed LMP control frame.
///
/// Accepts any valid QUIC varint width and returns `None` only at clean EOF
/// between frames. A cancelled read may have consumed part of a frame. Use a
/// dedicated reader or close the stream if the read is cancelled.
///
/// # Errors
/// Rejects zero or oversized lengths before allocating the payload. An error
/// while reading the prefix or payload leaves the stream unusable for further
/// framing.
pub async fn read_frame(stream: &mut RecvStream) -> Result<Option<Vec<u8>>, FrameError> {
    let mut prefix = [0; 8];
    match stream.read_exact(&mut prefix[..1]).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(error) => return Err(error.into()),
    }

    let width = 1 << (prefix[0] >> 6);
    stream.read_exact(&mut prefix[1..width]).await?;
    prefix[0] &= 0x3f;
    let length = prefix[..width]
        .iter()
        .fold(0_u64, |value, byte| (value << 8) | u64::from(*byte));
    let mut payload = vec![0; checked_length(length)?];
    stream.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// Writes one LMP control frame with the shortest QUIC varint length prefix.
///
/// A cancelled write may have sent part of a frame. Close the stream if the
/// write is cancelled.
///
/// # Errors
/// Rejects zero or oversized payloads. Also fails if the prefix or payload
/// cannot be written completely.
pub async fn write_frame(stream: &mut SendStream, payload: &[u8]) -> Result<(), FrameError> {
    let length = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    checked_length(length)?;
    let capped_length = u32::try_from(length).map_err(|_| FrameError::TooLarge { length })?;
    let (prefix, width) = encode_length(capped_length);
    stream.write_all(&prefix[4 - width..]).await?;
    stream.write_all(payload).await?;
    Ok(())
}

fn checked_length(length: u64) -> Result<usize, FrameError> {
    if length == 0 {
        return Err(FrameError::Empty);
    }
    let size = usize::try_from(length).map_err(|_| FrameError::TooLarge { length })?;
    if size > MAX_MESSAGE_SIZE {
        return Err(FrameError::TooLarge { length });
    }
    Ok(size)
}

// A capped LMP frame is below the limit of a four-byte QUIC varint.
fn encode_length(length: u32) -> ([u8; 4], usize) {
    let (tag, width) = match length {
        0..=63 => (0, 1),
        64..=16_383 => (1 << 14, 2),
        _ => (2 << 30, 4),
    };
    ((length | tag).to_be_bytes(), width)
}

#[cfg(test)]
mod tests {
    use super::encode_length;

    #[test]
    fn uses_quic_varint_boundaries_and_shortest_prefix() {
        let cases: &[(u32, &[u8])] = &[
            (1, &[0x01]),
            (63, &[0x3f]),
            (64, &[0x40, 0x40]),
            (16_383, &[0x7f, 0xff]),
            (16_384, &[0x80, 0x00, 0x40, 0x00]),
            (262_144, &[0x80, 0x04, 0x00, 0x00]),
        ];
        for (length, expected) in cases {
            let (prefix, width) = encode_length(*length);
            assert_eq!(&prefix[4 - width..], *expected, "length {length}");
        }
    }
}

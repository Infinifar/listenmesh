use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::Bytes;
use lmp_core::codec::MAX_MESSAGE_SIZE;
use quinn::{ReadExactError, RecvStream, SendStream, WriteError};
use tokio::io::{self, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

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
/// between frames. Use [`FrameReader`] when a cancelled read must resume.
///
/// # Errors
/// Rejects zero or oversized lengths before allocating the payload. An error
/// while reading the prefix or payload leaves the stream unusable for further
/// framing.
pub async fn read_frame(stream: &mut RecvStream) -> Result<Option<Vec<u8>>, FrameError> {
    let mut frame = FrameProgress::default();
    poll_fn(|cx| frame.poll_read(stream, cx)).await
}

/// Reads frames from a QUIC control stream and retains partially read frames.
#[derive(Debug)]
pub struct FrameReader {
    stream: Option<RecvStream>,
    frame: FrameProgress,
}

impl FrameReader {
    /// Wraps an existing QUIC receive stream.
    #[must_use]
    pub fn new(stream: RecvStream) -> Self {
        Self {
            stream: Some(stream),
            frame: FrameProgress::default(),
        }
    }

    /// Reports whether a read has observed EOF or a terminal error.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.stream.is_none()
    }

    /// Reads a complete frame, resuming from any bytes read by a cancelled call.
    ///
    /// Returns `None` after the stream ends or a previous call returned an error.
    /// # Errors
    /// Returns a framing or transport error and closes the reader on failure.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, FrameError> {
        tokio::task::coop::cooperative(poll_fn(|cx| self.poll_read(cx))).await
    }

    /// Polls for the next frame and registers the waker if more input is needed.
    /// # Errors
    /// Returns the same errors as [`Self::read`].
    pub fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Vec<u8>>, FrameError>> {
        let Some(stream) = self.stream.as_mut() else {
            return Poll::Ready(Ok(None));
        };
        let result = ready!(self.frame.poll_read(stream, cx));
        if !matches!(&result, Ok(Some(_))) {
            self.stream = None;
            self.frame = FrameProgress::default();
        }
        Poll::Ready(result)
    }
}

#[derive(Debug)]
enum FrameProgress {
    Prefix { bytes: [u8; 8], filled: usize },
    Payload { bytes: Vec<u8>, filled: usize },
}

impl Default for FrameProgress {
    fn default() -> Self {
        Self::Prefix {
            bytes: [0; 8],
            filled: 0,
        }
    }
}

impl FrameProgress {
    fn poll_read(
        &mut self,
        stream: &mut RecvStream,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Vec<u8>>, FrameError>> {
        loop {
            match self {
                Self::Prefix { bytes, filled } => {
                    let width = if *filled == 0 {
                        1
                    } else {
                        1 << (bytes[0] >> 6)
                    };
                    let n = ready!(stream.poll_read(cx, &mut bytes[*filled..width]))
                        .map_err(ReadExactError::from)?;
                    if n == 0 {
                        return Poll::Ready(match *filled {
                            0 => Ok(None),
                            n => Err(ReadExactError::FinishedEarly(n - 1).into()),
                        });
                    }
                    *filled += n;
                    if *filled == 1 << (bytes[0] >> 6) {
                        *self = Self::Payload {
                            bytes: vec![0; decode_length(&bytes[..*filled])?],
                            filled: 0,
                        };
                    }
                }
                Self::Payload { bytes, filled } => {
                    let n = ready!(stream.poll_read(cx, &mut bytes[*filled..]))
                        .map_err(ReadExactError::from)?;
                    if n == 0 {
                        return Poll::Ready(Err(ReadExactError::FinishedEarly(*filled).into()));
                    }
                    *filled += n;
                    if *filled == bytes.len() {
                        let frame = std::mem::take(bytes);
                        *self = Self::default();
                        return Poll::Ready(Ok(Some(frame)));
                    }
                }
            }
        }
    }
}

/// Reads the same QUIC control framing over an asynchronous byte stream.
/// # Errors
/// Returns invalid data for out-of-bounds lengths and propagates stream errors.
pub async fn read_stream_frame(
    stream: &mut (impl AsyncRead + Unpin),
) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0; 8];
    if stream.read(&mut prefix[..1]).await? == 0 {
        return Ok(None);
    }
    let width = 1 << (prefix[0] >> 6);
    stream.read_exact(&mut prefix[1..width]).await?;
    let length = decode_length(&prefix[..width])
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload).await?;
    Ok(Some(payload))
}

/// Writes QUIC control framing over an asynchronous byte stream.
/// # Errors
/// Returns invalid data for out-of-bounds lengths and propagates stream errors.
pub async fn write_stream_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    payload: &[u8],
) -> io::Result<()> {
    let (prefix, width) = checked_prefix(payload.len())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    stream.write_all(&prefix[4 - width..]).await?;
    stream.write_all(payload).await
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
    let (prefix, width) = checked_prefix(payload.len())?;
    stream.write_all(&prefix[4 - width..]).await?;
    stream.write_all(payload).await?;
    Ok(())
}

/// Writes a control frame while sharing its payload with the QUIC send buffer.
/// A cancelled write may have sent part of a frame. Close the stream if the
/// write is cancelled.
/// # Errors
/// Returns the same errors as [`write_frame`].
pub async fn write_shared_frame(
    stream: &mut SendStream,
    payload: Arc<[u8]>,
) -> Result<(), FrameError> {
    let (prefix, width) = checked_prefix(payload.len())?;
    let mut chunks = [
        Bytes::copy_from_slice(&prefix[4 - width..]),
        Bytes::from_owner(payload),
    ];
    stream.write_all_chunks(&mut chunks).await?;
    Ok(())
}

fn checked_prefix(bytes: usize) -> Result<([u8; 4], usize), FrameError> {
    let length = u64::try_from(bytes).unwrap_or(u64::MAX);
    checked_length(length)?;
    let capped_length = u32::try_from(length).map_err(|_| FrameError::TooLarge { length })?;
    Ok(encode_length(capped_length))
}

fn decode_length(prefix: &[u8]) -> Result<usize, FrameError> {
    let length = prefix[1..]
        .iter()
        .fold(u64::from(prefix[0] & 0x3f), |value, byte| {
            (value << 8) | u64::from(*byte)
        });
    checked_length(length)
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

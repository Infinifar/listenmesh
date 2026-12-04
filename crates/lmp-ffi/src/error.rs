use lmp_core::codec::CodecError;

/// Errors returned across the SDK boundary.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum LmpError {
    /// This version is outside the supported wire contract.
    #[error("unsupported protocol version {got}; supported version is {supported}")]
    UnsupportedVersion {
        /// Version supplied by the caller or peer.
        got: u16,
        /// Version supported by the library.
        supported: u16,
    },
    /// The envelope exceeds the codec size limit.
    #[error("envelope of {size} bytes exceeds the limit of {maximum} bytes")]
    EnvelopeTooLarge {
        /// Length supplied to or produced by the codec.
        size: u64,
        /// Maximum permitted envelope size in bytes.
        maximum: u64,
    },
    /// The frame contains bytes beyond the end of the envelope.
    #[error("{count} trailing bytes after the LMP envelope")]
    TrailingBytes {
        /// Number of extra bytes.
        count: u64,
    },
    /// An extension name does not use the LMP namespace syntax.
    #[error("invalid LMP extension name")]
    InvalidExtensionName,
    /// The bytes do not conform to the canonical envelope format.
    #[error("malformed LMP envelope")]
    MalformedEnvelope,
    /// A client identifier is not exactly 16 bytes.
    #[error("an LMP client identifier must be 16 bytes")]
    InvalidClientId,
    /// One or more probe timestamps did not form a usable clock sample.
    #[error("clock sample rejected: {reason}")]
    ClockSampleRejected {
        /// Description of the rejected measurement.
        reason: String,
    },
    /// The drift thresholds do not satisfy `0 < slew < seek`.
    #[error("drift thresholds must satisfy 0 < slewMs < seekMs")]
    InvalidDriftThresholds,
    /// A stateful SDK object could not be accessed.
    #[error("SDK object state is unavailable")]
    StateUnavailable,
}

impl From<CodecError> for LmpError {
    fn from(error: CodecError) -> Self {
        match error {
            CodecError::UnsupportedVersion { got, supported } => {
                Self::UnsupportedVersion { got, supported }
            }
            CodecError::TooLarge { len, max } => Self::EnvelopeTooLarge {
                size: u64::try_from(len).unwrap_or(u64::MAX),
                maximum: u64::try_from(max).unwrap_or(u64::MAX),
            },
            CodecError::TrailingBytes(count) => Self::TrailingBytes {
                count: u64::try_from(count).unwrap_or(u64::MAX),
            },
            CodecError::InvalidExtensionName => Self::InvalidExtensionName,
            _ => Self::MalformedEnvelope,
        }
    }
}

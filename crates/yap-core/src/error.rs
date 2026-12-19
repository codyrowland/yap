use std::fmt;

pub type Result<T> = std::result::Result<T, SpeechError>;

/// Structured errors returned by `yap-core` recognition, model management, and
/// remote transcription APIs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpeechError {
    /// Operation was cancelled cooperatively by the caller.
    Cancelled,
    /// A requested local model file or folder is missing or incomplete.
    ModelNotFound(String),
    /// The selected engine or provider is not supported or not compiled into this build.
    ModelUnavailable(String),
    /// Supplied audio is empty, too short, or exceeds format limits.
    InvalidAudio(String),
    /// Caller supplied an invalid configuration (endpoint URL, empty model ID, etc.).
    InvalidConfig(String),
    /// Missing, rejected, or unreadable credentials for a remote provider.
    InvalidCredentials(String),
    /// Network request, HTTP response, or download transfer failed.
    Network(String),
    /// Underlying speech engine failed while loading weights or decoding audio.
    Inference(String),
    /// Filesystem, archive, or integrity verification error.
    Io(String),
}

impl SpeechError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }
}

impl fmt::Display for SpeechError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Cancelled"),
            Self::ModelNotFound(message)
            | Self::ModelUnavailable(message)
            | Self::InvalidAudio(message)
            | Self::InvalidConfig(message)
            | Self::InvalidCredentials(message)
            | Self::Network(message)
            | Self::Inference(message)
            | Self::Io(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SpeechError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_cancel_predicate_work() {
        assert!(SpeechError::Cancelled.is_cancelled());
        assert_eq!(SpeechError::Cancelled.to_string(), "Cancelled");
        let missing = SpeechError::ModelNotFound("missing model".to_owned());
        assert!(!missing.is_cancelled());
        assert_eq!(missing.to_string(), "missing model");
    }
}

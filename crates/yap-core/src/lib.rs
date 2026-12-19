#![doc = include_str!("../README.md")]

pub mod audio;
#[cfg(feature = "remote")]
pub mod credentials;
#[cfg(feature = "downloads")]
pub mod download;
pub mod error;
pub mod models;
pub mod speech;

pub use audio::Recording;
#[cfg(feature = "remote")]
pub use credentials::{CredentialKey, CredentialLookup};
pub use error::{Result, SpeechError};
pub use speech::{LiveSession, LocalEngine, SpeechConfig, SpeechProvider, Transcript, load_local};
#[cfg(feature = "remote")]
pub use speech::{check_connection, load_provider};

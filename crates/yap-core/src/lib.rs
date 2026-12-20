#![doc = include_str!("../README.md")]

pub mod audio;
#[cfg(feature = "remote")]
pub mod credentials;
#[cfg(feature = "downloads")]
pub mod download;
pub mod error;
pub mod models;
pub mod speech;
pub mod worker_protocol;

pub use audio::Recording;
#[cfg(feature = "remote")]
pub use credentials::{CredentialKey, CredentialLookup};
pub use error::{Result, SpeechError};
pub use speech::{
    Acceleration, ExecutionInfo, LiveSession, LocalEngine, SpeechConfig, SpeechProvider,
    Transcript, load_local, load_local_config,
};
#[cfg(feature = "remote")]
pub use speech::{check_connection, load_provider};

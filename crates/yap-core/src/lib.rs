#![doc = include_str!("../README.md")]

pub mod audio;
#[cfg(feature = "remote")]
pub mod credential_store;
#[cfg(feature = "downloads")]
pub mod download;
pub mod models;
pub mod speech;

pub use audio::Recording;
pub use speech::{LiveSession, SpeechConfig, SpeechProvider, Transcript, load_local};

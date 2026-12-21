use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(feature = "remote")]
use std::time::Duration;

#[cfg(feature = "remote")]
use crate::credentials::CredentialLookup;
use crate::{Result, SpeechError};

pub mod cloud;
#[cfg(feature = "remote")]
mod openai_compatible;
#[cfg(feature = "local-sherpa")]
mod sherpa;
#[cfg(any(test, feature = "local-sherpa"))]
mod stream_input;
#[cfg(feature = "local-whisper")]
mod whisper;

/// Preferred compute device for on-device speech recognition.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Acceleration {
    /// Always run on CPU; skip GPU probing and worker startup.
    #[default]
    Cpu,
    /// Use an installed, validated GPU backend when beneficial; otherwise CPU.
    Auto,
    /// Prefer a compatible GPU backend; fall back to CPU with a reason if unavailable.
    Gpu,
}

/// Returns the Whisper GPU backend compiled directly into this binary, if any.
pub const fn compiled_whisper_gpu_backend() -> Option<&'static str> {
    if cfg!(feature = "whisper-cuda") {
        Some("cuda")
    } else if cfg!(feature = "whisper-vulkan") {
        Some("vulkan")
    } else if cfg!(feature = "whisper-metal") {
        Some("metal")
    } else {
        None
    }
}

/// Actual execution backend and device reported by a loaded provider.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionInfo {
    /// Backend identifier (e.g. `"cpu"`, `"cuda"`).
    pub backend: String,
    /// Human-readable device or adapter name (e.g. `"CPU"`, `"NVIDIA GeForce RTX 3080"`).
    pub device: String,
    /// True only when native runtime evidence confirmed this backend executed.
    pub verified: bool,
    /// Short explanation when execution fell back or differs from what was requested.
    pub note: Option<String>,
}

impl ExecutionInfo {
    pub fn cpu(verified: bool, note: Option<String>) -> Self {
        Self {
            backend: "cpu".to_owned(),
            device: "CPU".to_owned(),
            verified,
            note,
        }
    }
}

/// On-device speech recognition engine selected for a local model artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum LocalEngine {
    Whisper,
    SherpaOffline,
    SherpaStreaming,
    LlamaServer,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SpeechConfig {
    Local {
        engine: LocalEngine,
        model_id: String,
        artifact: PathBuf,
        acceleration: Acceleration,
        gpu_device: Option<u32>,
    },
    OpenAiCompatible {
        model_id: String,
        endpoint: String,
    },
    Cloud {
        provider: String,
        model_id: String,
        /// Only used by the custom OpenAI-compatible provider.
        base_url: String,
    },
}

impl SpeechConfig {
    /// Select a runtime from the catalog path, treating custom files as Whisper.
    pub fn local(artifact: PathBuf) -> Self {
        use crate::models::Family;
        let model = crate::models::for_path(&artifact);
        let model_id = model.map_or_else(
            || {
                artifact
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "unselected".to_owned())
            },
            |model| model.id.to_owned(),
        );
        let engine = if model.is_some_and(crate::models::uses_llama_server) {
            LocalEngine::LlamaServer
        } else {
            match model.map(|model| model.family) {
                Some(
                    Family::Parakeet
                    | Family::FluidVoice
                    | Family::Cohere
                    | Family::Qwen3Asr
                    | Family::Moonshine,
                ) => LocalEngine::SherpaOffline,
                Some(Family::Nemotron) => LocalEngine::SherpaStreaming,
                // Unknown files are treated as whisper.cpp models.
                Some(Family::Whisper) | None => LocalEngine::Whisper,
            }
        };
        Self::Local {
            engine,
            model_id,
            artifact,
            acceleration: Acceleration::Cpu,
            gpu_device: None,
        }
    }

    /// Select a local runtime with an explicit acceleration preference.
    pub fn local_with_acceleration(
        artifact: PathBuf,
        acceleration: Acceleration,
        gpu_device: Option<u32>,
    ) -> Self {
        match Self::local(artifact) {
            Self::Local {
                engine,
                model_id,
                artifact,
                ..
            } => Self::Local {
                engine,
                model_id,
                artifact,
                acceleration,
                gpu_device,
            },
            other => other,
        }
    }

    /// True for on-device engines that decode while recording.
    pub fn streams(&self) -> bool {
        matches!(
            self,
            SpeechConfig::Local {
                engine: LocalEngine::SherpaStreaming,
                ..
            }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub model_id: String,
}

/// A reusable, blocking speech recognizer. Run it outside the UI or async executor.
pub trait SpeechProvider: Send {
    /// Supply mono 16 kHz PCM in [-1, 1]. Cancellation is cooperative.
    fn transcribe(
        &mut self,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
    ) -> Result<Transcript>;

    /// Streaming engines return a session to feed while recording.
    fn start_live(&mut self) -> Option<Box<dyn LiveSession>> {
        None
    }

    /// Reports the actual execution backend and device for this provider.
    fn execution_info(&self) -> ExecutionInfo {
        ExecutionInfo::cpu(false, None)
    }
}

/// A recording being transcribed while it happens.
pub trait LiveSession: Send {
    /// Adds audio (mono, any sample rate) and returns the text so far.
    fn feed(&mut self, sample_rate: u32, samples: &[f32]) -> String;
    /// Ends the audio and returns the final text.
    fn finish(self: Box<Self>) -> String;
}

/// Load a local model once and reuse the provider for successive recordings.
/// Pass an ISO-639-1 language code or None for automatic detection.
pub fn load_local(
    artifact: impl Into<PathBuf>,
    language: Option<&str>,
) -> Result<Box<dyn SpeechProvider>> {
    load_local_config(&SpeechConfig::local(artifact.into()), language)
}

/// Load an on-device provider using an explicit [`SpeechConfig::Local`]
/// configuration, including its acceleration preference.
pub fn load_local_config(
    config: &SpeechConfig,
    language: Option<&str>,
) -> Result<Box<dyn SpeechProvider>> {
    #[cfg(not(any(feature = "local-whisper", feature = "local-sherpa")))]
    let _ = language;
    match config {
        #[cfg(feature = "local-whisper")]
        SpeechConfig::Local {
            engine: LocalEngine::Whisper,
            model_id,
            artifact,
            acceleration,
            gpu_device,
        } => Ok(Box::new(whisper::LocalWhisper::load(
            model_id.clone(),
            artifact,
            language,
            *acceleration,
            *gpu_device,
        )?)),
        #[cfg(feature = "local-sherpa")]
        SpeechConfig::Local {
            engine: LocalEngine::SherpaOffline,
            model_id,
            artifact,
            acceleration,
            ..
        } => {
            let family = crate::models::for_path(artifact)
                .map(|model| model.family)
                .ok_or_else(|| SpeechError::ModelNotFound("Unknown on-device model".to_owned()))?;
            Ok(Box::new(sherpa::OfflineSherpa::load(
                family,
                model_id.clone(),
                artifact,
                language,
                *acceleration,
            )?))
        }
        #[cfg(feature = "local-sherpa")]
        SpeechConfig::Local {
            engine: LocalEngine::SherpaStreaming,
            model_id,
            artifact,
            acceleration,
            ..
        } => Ok(Box::new(sherpa::StreamingSherpa::load(
            model_id.clone(),
            artifact,
            language,
            *acceleration,
        )?)),
        SpeechConfig::Local {
            engine: LocalEngine::LlamaServer,
            ..
        } => Err(SpeechError::ModelUnavailable(
            "GGUF multimodal ASR models run through the desktop llama-server helper".to_owned(),
        )),
        #[cfg(not(all(feature = "local-whisper", feature = "local-sherpa")))]
        SpeechConfig::Local { .. } => Err(SpeechError::ModelUnavailable(
            "Selected on-device engine is not included in this build".to_owned(),
        )),
        _ => Err(SpeechError::InvalidConfig(
            "Expected an on-device model".to_owned(),
        )),
    }
}

#[cfg(feature = "remote")]
/// Build an OpenAI-compatible `/v1/audio/transcriptions` client against a
/// local loopback helper process (such as `llama-server`) with an explicit key.
pub fn load_local_http_endpoint(
    model_id: String,
    endpoint: &str,
    api_key: Option<String>,
    language: Option<&str>,
) -> Result<Box<dyn SpeechProvider>> {
    Ok(Box::new(openai_compatible::OpenAiCompatible::with_key(
        model_id, endpoint, api_key, language,
    )?))
}

#[cfg(feature = "remote")]
/// Load a local or remote provider. `language` is an ISO-639-1 code, or `None`
/// to let the engine detect it.
pub fn load_provider(
    config: &SpeechConfig,
    language: Option<&str>,
    credentials: &dyn CredentialLookup,
) -> Result<Box<dyn SpeechProvider>> {
    match config {
        SpeechConfig::Local { .. } => load_local_config(config, language),
        SpeechConfig::OpenAiCompatible { model_id, endpoint } => {
            Ok(Box::new(openai_compatible::OpenAiCompatible::new(
                model_id.clone(),
                endpoint,
                language,
                credentials,
            )?))
        }
        SpeechConfig::Cloud {
            provider,
            model_id,
            base_url,
        } => Ok(Box::new(openai_compatible::OpenAiCompatible::cloud(
            model_id.clone(),
            provider,
            base_url,
            language,
            credentials,
        )?)),
    }
}

#[cfg(feature = "remote")]
/// Sends one second of silence to verify a remote or cloud endpoint,
/// credentials, and model configuration. Returns the round-trip time.
pub fn check_connection(
    config: &SpeechConfig,
    credentials: &dyn CredentialLookup,
) -> Result<Duration> {
    let provider = match config {
        SpeechConfig::OpenAiCompatible { model_id, endpoint } => {
            openai_compatible::OpenAiCompatible::new(model_id.clone(), endpoint, None, credentials)?
        }
        SpeechConfig::Cloud {
            provider,
            model_id,
            base_url,
        } => openai_compatible::OpenAiCompatible::cloud(
            model_id.clone(),
            provider,
            base_url,
            None,
            credentials,
        )?,
        SpeechConfig::Local { .. } => {
            return Err(SpeechError::InvalidConfig(
                "Connection checks only apply to remote or cloud providers".to_owned(),
            ));
        }
    };
    provider.check()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    struct FakeSpeech;

    #[cfg(feature = "remote")]
    struct NoCredentials;

    #[cfg(feature = "remote")]
    impl CredentialLookup for NoCredentials {
        fn lookup(&self, _: &crate::CredentialKey) -> Result<Option<String>> {
            Ok(None)
        }
    }

    impl SpeechProvider for FakeSpeech {
        fn transcribe(&mut self, _: &[f32], cancelled: &AtomicBool) -> Result<Transcript> {
            if cancelled.load(Ordering::Relaxed) {
                return Err(SpeechError::Cancelled);
            }

            Ok(Transcript {
                text: "test transcript".to_owned(),
                model_id: "fake".to_owned(),
            })
        }
    }

    #[cfg(feature = "remote")]
    #[test]
    fn unsupported_providers_return_typed_errors_and_never_fall_back() {
        assert!(matches!(
            load_provider(
                &SpeechConfig::Cloud {
                    provider: "unknown".to_owned(),
                    model_id: "test".to_owned(),
                    base_url: String::new(),
                },
                None,
                &NoCredentials
            ),
            Err(SpeechError::ModelUnavailable(_))
        ));
        assert!(matches!(
            load_provider(
                &SpeechConfig::OpenAiCompatible {
                    model_id: "test".to_owned(),
                    endpoint: "not a URL".to_owned(),
                },
                None,
                &NoCredentials
            ),
            Err(SpeechError::InvalidConfig(_))
        ));
        assert!(matches!(
            load_provider(
                &SpeechConfig::Cloud {
                    provider: "openai".to_owned(),
                    model_id: "whisper-1".to_owned(),
                    base_url: String::new(),
                },
                None,
                &NoCredentials
            ),
            Err(SpeechError::InvalidCredentials(_))
        ));
    }

    #[test]
    fn provider_contract_does_not_require_a_specific_runtime() {
        let mut provider: Box<dyn SpeechProvider> = Box::new(FakeSpeech);
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            provider.transcribe(&[0.1], &cancelled).unwrap().text,
            "test transcript"
        );
        cancelled.store(true, Ordering::Relaxed);
        assert!(matches!(
            provider.transcribe(&[0.1], &cancelled),
            Err(SpeechError::Cancelled)
        ));
    }
}

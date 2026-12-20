use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::{Acceleration, ExecutionInfo, SpeechProvider, Transcript};
use crate::{Result, SpeechError};

unsafe extern "C" fn whisper_abort(user_data: *mut c_void) -> bool {
    if user_data.is_null() {
        return false;
    }
    // SAFETY: `user_data` points to the caller's `AtomicBool` for the duration of `state.full`.
    unsafe { &*(user_data as *const AtomicBool) }.load(Ordering::Relaxed)
}

pub(super) struct LocalWhisper {
    context: WhisperContext,
    model_id: String,
    language: Option<String>,
    execution: ExecutionInfo,
}

impl LocalWhisper {
    pub(super) fn load(
        model_id: String,
        artifact: &Path,
        language: Option<&str>,
        acceleration: Acceleration,
        gpu_device: Option<u32>,
    ) -> Result<Self> {
        if !artifact.is_file() {
            return Err(SpeechError::ModelNotFound(
                "Select an installed whisper.cpp model file".to_owned(),
            ));
        }

        whisper_rs::install_logging_hooks();
        let cuda_compiled = cfg!(feature = "whisper-cuda");
        let use_gpu =
            cuda_compiled && matches!(acceleration, Acceleration::Auto | Acceleration::Gpu);
        let mut params = WhisperContextParameters::default();
        // whisper-rs enables GPU by default when compiled with GPU support;
        // always select the compute mode explicitly.
        params.use_gpu(use_gpu);
        if use_gpu && let Some(device) = gpu_device {
            let device = i32::try_from(device)
                .map_err(|_| SpeechError::InvalidConfig("Invalid GPU device index".to_owned()))?;
            params.gpu_device(device);
        }

        let context = WhisperContext::new_with_params(artifact, params)
            .map_err(|error| SpeechError::Inference(error.to_string()))?;

        let execution = if use_gpu {
            let index = gpu_device.unwrap_or(0);
            ExecutionInfo {
                backend: "cuda".to_owned(),
                device: format!("CUDA{index}"),
                // Verification requires native backend evidence (e.g. from the worker's log capture).
                verified: false,
                note: None,
            }
        } else {
            let note = match acceleration {
                Acceleration::Cpu => None,
                Acceleration::Auto | Acceleration::Gpu => {
                    Some("CUDA backend is not enabled in this binary".to_owned())
                }
            };
            ExecutionInfo::cpu(true, note)
        };

        Ok(Self {
            context,
            model_id,
            language: language.map(str::to_owned),
            execution,
        })
    }
}

impl SpeechProvider for LocalWhisper {
    fn transcribe(
        &mut self,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
    ) -> Result<Transcript> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }

        if samples_16k_mono.len() < 1_600 {
            return Err(SpeechError::InvalidAudio("No meaningful audio".to_owned()));
        }

        let mut state = self
            .context
            .create_state()
            .map_err(|error| SpeechError::Inference(error.to_string()))?;
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_translate(false);
        // "auto" asks whisper.cpp to detect the spoken language.
        params.set_language(Some(self.language.as_deref().unwrap_or("auto")));
        params.set_no_context(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        // SAFETY: `cancelled` lives for the entire synchronous `state.full` call
        // and `whisper_abort` only performs an atomic read.
        unsafe {
            params.set_abort_callback(Some(whisper_abort));
            params.set_abort_callback_user_data((cancelled as *const AtomicBool) as *mut c_void);
        }
        let decode = state.full(params, samples_16k_mono);
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }
        decode.map_err(|error| SpeechError::Inference(error.to_string()))?;

        let text = state
            .as_iter()
            .map(|segment| segment.to_string())
            .collect::<String>();
        Ok(Transcript {
            text: text.trim().to_owned(),
            model_id: self.model_id.clone(),
        })
    }

    fn execution_info(&self) -> ExecutionInfo {
        self.execution.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_is_a_recoverable_error() {
        assert!(matches!(
            LocalWhisper::load(
                "missing".to_owned(),
                Path::new("missing-whisper-model.bin"),
                None,
                Acceleration::Cpu,
                None,
            ),
            Err(SpeechError::ModelNotFound(_))
        ));
    }

    #[test]
    #[ignore = "requires a selected model and synthetic speech fixture"]
    fn transcribes_synthetic_speech() {
        let model = std::env::var("YAP_TEST_MODEL").unwrap();
        let pcm = std::fs::read(std::env::var("YAP_TEST_PCM").unwrap()).unwrap();
        let samples = pcm
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect::<Vec<_>>();
        let mut provider = LocalWhisper::load(
            "base".to_owned(),
            Path::new(&model),
            Some("en"),
            Acceleration::Cpu,
            None,
        )
        .unwrap();
        let result = provider
            .transcribe(&samples, &AtomicBool::new(false))
            .unwrap();
        assert!(
            result.text.to_ascii_lowercase().contains("player health"),
            "synthetic speech was not recognized: {}",
            result.text
        );
    }
}

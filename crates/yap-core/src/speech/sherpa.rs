//! On-device engines that run on sherpa-onnx.
//!
//! - [`OfflineSherpa`]: Parakeet TDT (transducer) and Moonshine v2 (encoder +
//!   merged decoder). They transcribe the whole recording after release.
//! - [`StreamingSherpa`]: Nemotron streaming transducers. They decode while
//!   you speak; [`SpeechProvider::start_live`] hands out a session that the
//!   dictation pipeline feeds during recording.
//!
//! Each model folder holds the files listed by `models::required_files`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sherpa_onnx::{
    OfflineMoonshineModelConfig, OfflineRecognizer, OfflineRecognizerConfig,
    OfflineTransducerModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};

use super::stream_input::StreamInput;
use super::{Acceleration, ExecutionInfo, LiveSession, SpeechProvider, Transcript};
use crate::models::{self, Family};
use crate::{Result, SpeechError};

/// Leaves a core or two for the UI and the app being dictated into.
fn threads() -> i32 {
    std::thread::available_parallelism()
        .map(|count| count.get().saturating_sub(2).clamp(1, 8))
        .unwrap_or(2) as i32
}

/// Execution providers that a compiled `sherpa-onnx` native runtime can support.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SherpaProvider {
    Cpu,
    Cuda,
    DirectMl,
    CoreMl,
}

impl SherpaProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
            Self::DirectMl => "directml",
            Self::CoreMl => "coreml",
        }
    }
}

/// On-disk transducer weight layout detected in a Parakeet or Nemotron folder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransducerLayout {
    Int8,
    FloatingPoint { external_weights: bool },
}

/// Providers compiled into the currently linked `sherpa-onnx` native library.
/// Yap's default shared Sherpa libraries are CPU-only; passing `"cuda"` or
/// `"directml"` to a CPU-only build causes `sherpa-onnx/csrc/session.cc` to
/// silently fall back to CPU.
pub fn compiled_providers() -> &'static [SherpaProvider] {
    &[SherpaProvider::Cpu]
}

/// Resolves the Sherpa execution provider strictly against `available` runtime
/// capabilities and the on-disk model layout so a non-CPU provider is never
/// passed to an incompatible runtime or graph.
pub fn resolve_provider(
    family: Family,
    layout: Option<TransducerLayout>,
    acceleration: Acceleration,
    available: &[SherpaProvider],
) -> (SherpaProvider, Option<String>) {
    if acceleration == Acceleration::Cpu {
        return (SherpaProvider::Cpu, None);
    }

    // Parakeet INT8 graphs use unsigned DynamicQuantizeLinear -> MatMulInteger /
    // ConvInteger (217 + 48 nodes) and CPU-only DynamicQuantizeLSTM in the decoder,
    // which fall back to CPU on CUDA EP. Never route INT8 transducers to CUDA.
    let cuda_compatible = !matches!(layout, Some(TransducerLayout::Int8));
    if cuda_compatible && available.contains(&SherpaProvider::Cuda) {
        return (SherpaProvider::Cuda, None);
    }
    if available.contains(&SherpaProvider::CoreMl) && family == Family::Parakeet {
        return (SherpaProvider::CoreMl, None);
    }
    if available.contains(&SherpaProvider::DirectMl) && family == Family::Parakeet {
        return (SherpaProvider::DirectMl, None);
    }

    let note = if acceleration == Acceleration::Gpu {
        if !cuda_compatible && available.contains(&SherpaProvider::Cuda) {
            Some(format!(
                "{} INT8 weights use CPU because dynamic unsigned integer ops do not accelerate on CUDA",
                family.name()
            ))
        } else {
            Some(format!(
                "{} uses CPU in this build (matching GPU runtime not installed)",
                family.name()
            ))
        }
    } else {
        None
    };
    (SherpaProvider::Cpu, note)
}

fn detect_transducer_layout(family: Family, folder: &Path) -> Result<TransducerLayout> {
    let int8_files = [
        "encoder.int8.onnx",
        "decoder.int8.onnx",
        "joiner.int8.onnx",
        "tokens.txt",
    ];
    if int8_files.iter().all(|name| folder.join(name).is_file()) {
        return Ok(TransducerLayout::Int8);
    }
    let fp_files = ["encoder.onnx", "decoder.onnx", "joiner.onnx", "tokens.txt"];
    if fp_files.iter().all(|name| folder.join(name).is_file()) {
        let external_weights = folder.join("encoder.weights").is_file();
        return Ok(TransducerLayout::FloatingPoint { external_weights });
    }
    let missing = int8_files
        .iter()
        .find(|name| !folder.join(name).is_file())
        .copied()
        .unwrap_or("encoder.int8.onnx");
    Err(SpeechError::ModelNotFound(format!(
        "The {} model is incomplete ({missing} is missing)",
        family.name()
    )))
}

fn check_folder(family: Family, folder: &Path) -> Result<()> {
    match models::required_files(family)
        .iter()
        .find(|file| !folder.join(file).is_file())
    {
        Some(missing) => Err(SpeechError::ModelNotFound(format!(
            "The {} model is incomplete ({missing} is missing)",
            family.name()
        ))),
        None => Ok(()),
    }
}

fn file(folder: &Path, name: &str) -> Option<String> {
    Some(folder.join(name).to_string_lossy().into_owned())
}

pub(super) struct OfflineSherpa {
    recognizer: OfflineRecognizer,
    model_id: String,
    execution: ExecutionInfo,
}

impl OfflineSherpa {
    pub(super) fn load(
        family: Family,
        model_id: String,
        folder: &Path,
        acceleration: Acceleration,
    ) -> Result<Self> {
        let mut config = OfflineRecognizerConfig::default();
        let layout = match family {
            Family::Parakeet => {
                let layout = detect_transducer_layout(family, folder)?;
                let (encoder, decoder, joiner) = match layout {
                    TransducerLayout::Int8 => {
                        ("encoder.int8.onnx", "decoder.int8.onnx", "joiner.int8.onnx")
                    }
                    TransducerLayout::FloatingPoint { .. } => {
                        ("encoder.onnx", "decoder.onnx", "joiner.onnx")
                    }
                };
                config.model_config.transducer = OfflineTransducerModelConfig {
                    encoder: file(folder, encoder),
                    decoder: file(folder, decoder),
                    joiner: file(folder, joiner),
                };
                config.model_config.model_type = Some("nemo_transducer".to_owned());
                Some(layout)
            }
            Family::Moonshine => {
                check_folder(family, folder)?;
                config.model_config.moonshine = OfflineMoonshineModelConfig {
                    encoder: file(folder, "encoder_model.ort"),
                    merged_decoder: file(folder, "decoder_model_merged.ort"),
                    ..Default::default()
                };
                None
            }
            Family::Whisper | Family::Nemotron => {
                return Err(SpeechError::InvalidConfig(format!(
                    "{} is not an offline sherpa-onnx model",
                    family.name()
                )));
            }
        };
        let (provider, note) = resolve_provider(family, layout, acceleration, compiled_providers());
        config.model_config.tokens = file(folder, "tokens.txt");
        config.model_config.num_threads = threads();
        config.model_config.provider = Some(provider.as_str().to_owned());
        config.decoding_method = Some("greedy_search".to_owned());
        let recognizer = OfflineRecognizer::create(&config).ok_or_else(|| {
            SpeechError::Inference(format!("Could not load the {} model", family.name()))
        })?;
        let execution = if provider == SherpaProvider::Cpu {
            ExecutionInfo::cpu(true, note)
        } else {
            ExecutionInfo {
                backend: provider.as_str().to_owned(),
                device: provider.as_str().to_uppercase(),
                verified: false,
                note: Some("Hardware node placement must be profiled to verify offload".to_owned()),
            }
        };
        Ok(Self {
            recognizer,
            model_id,
            execution,
        })
    }
}

impl SpeechProvider for OfflineSherpa {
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

        let stream = self.recognizer.create_stream();
        stream.accept_waveform(16_000, samples_16k_mono);
        self.recognizer.decode(&stream);
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }

        let text = stream
            .get_result()
            .map(|result| result.text.trim().to_owned())
            .ok_or_else(|| {
                SpeechError::Inference("The on-device model returned no result".to_owned())
            })?;
        Ok(Transcript {
            text,
            model_id: self.model_id.clone(),
        })
    }

    fn execution_info(&self) -> ExecutionInfo {
        self.execution.clone()
    }
}

pub(super) struct StreamingSherpa {
    recognizer: Arc<OnlineRecognizer>,
    model_id: String,
    /// Per-stream language for multilingual models ("auto" to detect).
    language: Option<String>,
    execution: ExecutionInfo,
}

impl StreamingSherpa {
    /// `language` is only used by models that accept one (Nemotron 3.5).
    pub(super) fn load(
        model_id: String,
        folder: &Path,
        language: Option<&str>,
        acceleration: Acceleration,
    ) -> Result<Self> {
        let layout = detect_transducer_layout(Family::Nemotron, folder)?;
        let (provider, note) = resolve_provider(
            Family::Nemotron,
            Some(layout),
            acceleration,
            compiled_providers(),
        );
        let mut config = OnlineRecognizerConfig::default();
        config.model_config.transducer = OnlineTransducerModelConfig {
            encoder: file(folder, "encoder.int8.onnx"),
            decoder: file(folder, "decoder.int8.onnx"),
            joiner: file(folder, "joiner.int8.onnx"),
        };
        config.model_config.tokens = file(folder, "tokens.txt");
        config.model_config.num_threads = threads();
        config.model_config.provider = Some(provider.as_str().to_owned());
        config.decoding_method = Some("greedy_search".to_owned());
        config.max_active_paths = 4;
        let recognizer = OnlineRecognizer::create(&config).ok_or_else(|| {
            SpeechError::Inference("Could not load the Nemotron model".to_owned())
        })?;
        let multilingual = models::model(&model_id).is_some_and(models::accepts_language);
        Ok(Self {
            recognizer: Arc::new(recognizer),
            language: multilingual.then(|| language.unwrap_or("auto").to_owned()),
            model_id,
            execution: ExecutionInfo::cpu(true, note),
        })
    }

    fn session(&self) -> Live {
        let stream = self.recognizer.create_stream();
        if let Some(language) = &self.language {
            stream.set_option("language", language);
        }
        Live {
            recognizer: Arc::clone(&self.recognizer),
            stream,
            input: StreamInput::default(),
        }
    }
}

/// One dictation's streaming state. Holds its own handle to the recognizer
/// so the stream never outlives it.
struct Live {
    recognizer: Arc<OnlineRecognizer>,
    stream: OnlineStream,
    /// Keeps every chunk at one sample rate; sherpa-onnx exits the process
    /// if the rate changes within a stream.
    input: StreamInput,
}

impl Live {
    fn text(&self) -> String {
        self.recognizer
            .get_result(&self.stream)
            .map(|result| result.text.trim().to_owned())
            .unwrap_or_default()
    }
}

impl LiveSession for Live {
    fn feed(&mut self, sample_rate: u32, samples: &[f32]) -> String {
        if let Some((rate, chunk)) = self.input.chunk(sample_rate, samples) {
            // sherpa-onnx resamples to 16 kHz itself.
            self.stream.accept_waveform(rate as i32, &chunk);
            while self.recognizer.is_ready(&self.stream) {
                self.recognizer.decode(&self.stream);
            }
        }
        self.text()
    }

    fn finish(self: Box<Self>) -> String {
        let (rate, tail) = self.input.tail();
        self.stream.accept_waveform(rate as i32, &tail);
        self.stream.input_finished();
        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }
        self.text()
    }
}

impl SpeechProvider for StreamingSherpa {
    /// Used when no live session ran (the model was still loading when the
    /// recording ended): feeds the whole recording at once.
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
        let mut live = Box::new(self.session());
        live.feed(16_000, samples_16k_mono);
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }
        Ok(Transcript {
            text: live.finish(),
            model_id: self.model_id.clone(),
        })
    }

    fn start_live(&mut self) -> Option<Box<dyn LiveSession>> {
        Some(Box::new(self.session()))
    }

    fn execution_info(&self) -> ExecutionInfo {
        self.execution.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_folders_are_recoverable_errors() {
        let folder = Path::new("missing-model-folder");
        let error = OfflineSherpa::load(Family::Parakeet, "p".into(), folder, Acceleration::Cpu)
            .err()
            .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("encoder.int8.onnx"), "{error}");
        let error = OfflineSherpa::load(Family::Moonshine, "m".into(), folder, Acceleration::Cpu)
            .err()
            .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("encoder_model.ort"), "{error}");
        assert!(matches!(
            StreamingSherpa::load("n".into(), folder, None, Acceleration::Cpu),
            Err(SpeechError::ModelNotFound(_))
        ));
    }

    #[test]
    fn provider_resolution_only_selects_matching_runtimes_and_rejects_int8_on_cuda() {
        // CPU-only runtime never selects CUDA even when GPU is requested.
        let (provider, note) = resolve_provider(
            Family::Parakeet,
            Some(TransducerLayout::Int8),
            Acceleration::Gpu,
            &[SherpaProvider::Cpu],
        );
        assert_eq!(provider, SherpaProvider::Cpu);
        assert!(note.is_some());

        // Even with a CUDA-capable runtime, INT8 Parakeet stays on CPU.
        let (provider, note) = resolve_provider(
            Family::Parakeet,
            Some(TransducerLayout::Int8),
            Acceleration::Gpu,
            &[SherpaProvider::Cpu, SherpaProvider::Cuda],
        );
        assert_eq!(provider, SherpaProvider::Cpu);
        assert!(note.as_deref().is_some_and(|n| n.contains("INT8")));

        // Floating-point Parakeet selects CUDA only when CUDA is in available providers.
        let (provider, note) = resolve_provider(
            Family::Parakeet,
            Some(TransducerLayout::FloatingPoint {
                external_weights: true,
            }),
            Acceleration::Gpu,
            &[SherpaProvider::Cpu, SherpaProvider::Cuda],
        );
        assert_eq!(provider, SherpaProvider::Cuda);
        assert!(note.is_none());

        // CPU preference always stays on CPU.
        let (provider, note) = resolve_provider(
            Family::Parakeet,
            Some(TransducerLayout::FloatingPoint {
                external_weights: false,
            }),
            Acceleration::Cpu,
            &[SherpaProvider::Cpu, SherpaProvider::Cuda],
        );
        assert_eq!(provider, SherpaProvider::Cpu);
        assert!(note.is_none());
    }

    #[test]
    fn detects_int8_and_floating_point_transducer_folders() {
        let root = std::env::temp_dir().join(format!("yap-sherpa-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fp = root.join("fp");
        std::fs::create_dir_all(&fp).unwrap();
        for name in [
            "encoder.onnx",
            "encoder.weights",
            "decoder.onnx",
            "joiner.onnx",
            "tokens.txt",
        ] {
            std::fs::write(fp.join(name), b"x").unwrap();
        }
        assert_eq!(
            detect_transducer_layout(Family::Parakeet, &fp).unwrap(),
            TransducerLayout::FloatingPoint {
                external_weights: true
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Set YAP_TEST_MODEL_DIR to a folder holding downloaded models (one
    /// sub-folder per model id) and YAP_TEST_PCM to 16 kHz mono f32 PCM.
    #[test]
    #[ignore = "requires downloaded models and a speech fixture"]
    fn transcribes_with_every_sherpa_family() {
        let root = std::path::PathBuf::from(std::env::var("YAP_TEST_MODEL_DIR").unwrap());
        let pcm = std::fs::read(std::env::var("YAP_TEST_PCM").unwrap()).unwrap();
        let samples = pcm
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect::<Vec<_>>();
        let cancelled = AtomicBool::new(false);
        for id in ["parakeet-tdt-0.6b-v3", "moonshine-tiny-en"] {
            let family = models::model(id).unwrap().family;
            let mut engine =
                OfflineSherpa::load(family, id.into(), &root.join(id), Acceleration::Cpu).unwrap();
            assert!(
                !engine
                    .transcribe(&samples, &cancelled)
                    .unwrap()
                    .text
                    .is_empty()
            );
        }
        let mut engine = StreamingSherpa::load(
            "nemotron-streaming-en-0.6b".into(),
            &root.join("nemotron-streaming-en-0.6b"),
            None,
            Acceleration::Cpu,
        )
        .unwrap();
        let mut live = engine.start_live().unwrap();
        for chunk in samples.chunks(1_600) {
            live.feed(16_000, chunk);
        }
        assert!(!live.finish().is_empty());
    }
}

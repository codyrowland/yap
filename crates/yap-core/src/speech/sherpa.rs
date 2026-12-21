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
    OfflineCohereTranscribeModelConfig, OfflineMoonshineModelConfig, OfflineQwen3ASRModelConfig,
    OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig, OnlineRecognizer,
    OnlineRecognizerConfig, OnlineStream, OnlineTransducerModelConfig,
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
/// Yap's default shared Sherpa libraries are CPU-only; only the optional
/// `sherpa-cuda` worker build enables the CUDA execution provider.
pub fn compiled_providers() -> &'static [SherpaProvider] {
    if cfg!(feature = "sherpa-cuda") {
        &[SherpaProvider::Cuda, SherpaProvider::Cpu]
    } else {
        &[SherpaProvider::Cpu]
    }
}

/// Returns true when a model family + on-disk layout benefits from and supports
/// ONNX Runtime CUDA acceleration.
///
/// - `FluidVoice` (Fluid Speech Pro) uses `MatMulNBits` + FP `Conv` + FP `LSTM`,
///   which accelerate ~10x on ONNX Runtime CUDA without dynamic unsigned INT8 ops.
/// - Floating-point `Parakeet` / `Cohere` exports accelerate on CUDA.
/// - Dynamic INT8 `Parakeet` / `Cohere` / `Nemotron` and `Moonshine` stay on CPU.
pub fn is_cuda_compatible(family: Family, layout: Option<TransducerLayout>) -> bool {
    match family {
        Family::FluidVoice | Family::Qwen3Asr => true,
        Family::Parakeet => matches!(layout, Some(TransducerLayout::FloatingPoint { .. })),
        Family::Cohere => matches!(layout, Some(TransducerLayout::FloatingPoint { .. })),
        Family::Whisper | Family::Moonshine | Family::Nemotron => false,
    }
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

    let cuda_compatible = is_cuda_compatible(family, layout);
    if cuda_compatible && available.contains(&SherpaProvider::Cuda) {
        return (SherpaProvider::Cuda, None);
    }
    if available.contains(&SherpaProvider::CoreMl) && family == Family::Parakeet {
        return (SherpaProvider::CoreMl, None);
    }
    if available.contains(&SherpaProvider::DirectMl)
        && matches!(family, Family::Parakeet | Family::FluidVoice)
    {
        return (SherpaProvider::DirectMl, None);
    }

    let note = if acceleration == Acceleration::Gpu {
        if !cuda_compatible && available.contains(&SherpaProvider::Cuda) {
            Some(format!(
                "{} INT8 weights use CPU because dynamic unsigned integer ops do not accelerate on CUDA",
                family.name()
            ))
        } else if !cuda_compatible {
            Some(format!("{} runs on CPU", family.name()))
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

/// The 14 ISO-639-1 language codes supported by Cohere Transcribe.
const COHERE_LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FluidLayout {
    Verbatim,
    Clean,
}

fn detect_fluid_layout(folder: &Path) -> Result<FluidLayout> {
    let shared_weights = [
        "encoder-model.int8.onnx.data",
        "decoder.int8.onnx.data",
        "joiner.int8.onnx.data",
        "vocab.txt",
    ];
    if let Some(missing) = shared_weights
        .iter()
        .find(|name| !folder.join(name).is_file())
    {
        return Err(SpeechError::ModelNotFound(format!(
            "The Fluid Speech model is incomplete ({missing} is missing)"
        )));
    }
    let clean_graphs = [
        "encoder-model.clean.int8.onnx",
        "decoder.clean.int8.onnx",
        "joiner.clean.int8.onnx",
    ];
    if clean_graphs.iter().all(|name| folder.join(name).is_file()) {
        return Ok(FluidLayout::Clean);
    }
    let verbatim_graphs = [
        "encoder-model.int8.onnx",
        "decoder.int8.onnx",
        "joiner.int8.onnx",
    ];
    if verbatim_graphs
        .iter()
        .all(|name| folder.join(name).is_file())
    {
        return Ok(FluidLayout::Verbatim);
    }
    let missing = verbatim_graphs
        .iter()
        .find(|name| !folder.join(name).is_file())
        .copied()
        .unwrap_or("encoder-model.int8.onnx");
    Err(SpeechError::ModelNotFound(format!(
        "The Fluid Speech model is incomplete ({missing} is missing)"
    )))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Qwen3Layout {
    Int8,
    FloatingPoint,
}

fn detect_qwen3_layout(folder: &Path) -> Result<Qwen3Layout> {
    if !folder.join("conv_frontend.onnx").is_file() {
        return Err(SpeechError::ModelNotFound(
            "The Qwen3-ASR model is incomplete (conv_frontend.onnx is missing)".to_owned(),
        ));
    }
    let tokenizer_dir = folder.join("tokenizer");
    for required in ["vocab.json", "merges.txt", "tokenizer_config.json"] {
        if !tokenizer_dir.join(required).is_file() {
            return Err(SpeechError::ModelNotFound(format!(
                "The Qwen3-ASR model is incomplete (tokenizer/{required} is missing)"
            )));
        }
    }
    if folder.join("encoder.onnx").is_file() && folder.join("decoder.onnx").is_file() {
        return Ok(Qwen3Layout::FloatingPoint);
    }
    if folder.join("encoder.int8.onnx").is_file() && folder.join("decoder.int8.onnx").is_file() {
        return Ok(Qwen3Layout::Int8);
    }
    let missing = if !folder.join("encoder.int8.onnx").is_file() {
        "encoder.int8.onnx"
    } else {
        "decoder.int8.onnx"
    };
    Err(SpeechError::ModelNotFound(format!(
        "The Qwen3-ASR model is incomplete ({missing} is missing)"
    )))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CohereLayout {
    V1Int8,
    V2Int8,
    V2Float,
}

fn detect_cohere_layout(folder: &Path) -> Result<CohereLayout> {
    if !folder.join("tokens.txt").is_file() {
        return Err(SpeechError::ModelNotFound(
            "The Cohere Transcribe model is incomplete (tokens.txt is missing)".to_owned(),
        ));
    }
    if folder.join("cohere-encoder.onnx").is_file() && folder.join("cohere-decoder.onnx").is_file()
    {
        return Ok(CohereLayout::V2Float);
    }
    if folder.join("cohere-encoder.int8.onnx").is_file()
        && folder.join("cohere-decoder.int8.onnx").is_file()
    {
        return Ok(CohereLayout::V2Int8);
    }
    if folder.join("encoder.int8.onnx").is_file()
        && folder.join("encoder.int8.onnx.data").is_file()
        && folder.join("decoder.int8.onnx").is_file()
    {
        return Ok(CohereLayout::V1Int8);
    }
    let missing = if !folder.join("encoder.int8.onnx").is_file() {
        "encoder.int8.onnx"
    } else if !folder.join("encoder.int8.onnx.data").is_file() {
        "encoder.int8.onnx.data"
    } else {
        "decoder.int8.onnx"
    };
    Err(SpeechError::ModelNotFound(format!(
        "The Cohere Transcribe model is incomplete ({missing} is missing)"
    )))
}

fn resolve_cohere_language(layout: CohereLayout, language: Option<&str>) -> Result<String> {
    let Some(raw) = language.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(match layout {
            // Cohere Transcribe v1 requires an explicit language code.
            CohereLayout::V1Int8 => "en".to_owned(),
            CohereLayout::V2Int8 | CohereLayout::V2Float => "auto".to_owned(),
        });
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "auto" {
        return Ok(match layout {
            CohereLayout::V1Int8 => "en".to_owned(),
            CohereLayout::V2Int8 | CohereLayout::V2Float => "auto".to_owned(),
        });
    }
    let base = lower.split(['-', '_']).next().unwrap_or(&lower);
    if COHERE_LANGUAGES.contains(&base) {
        return Ok(base.to_owned());
    }
    Err(SpeechError::InvalidConfig(format!(
        "Cohere Transcribe does not support language '{raw}' (supported: {})",
        COHERE_LANGUAGES.join(", ")
    )))
}

pub(super) struct OfflineSherpa {
    recognizer: OfflineRecognizer,
    model_id: String,
    cohere_language: Option<String>,
    execution: ExecutionInfo,
}

impl OfflineSherpa {
    pub(super) fn load(
        family: Family,
        model_id: String,
        folder: &Path,
        language: Option<&str>,
        acceleration: Acceleration,
    ) -> Result<Self> {
        let mut config = OfflineRecognizerConfig::default();
        let mut tokens_name: Option<&str> = Some("tokens.txt");
        let mut cohere_language = None;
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
            Family::FluidVoice => {
                let (encoder, decoder, joiner) = match detect_fluid_layout(folder)? {
                    FluidLayout::Verbatim => (
                        "encoder-model.int8.onnx",
                        "decoder.int8.onnx",
                        "joiner.int8.onnx",
                    ),
                    FluidLayout::Clean => (
                        "encoder-model.clean.int8.onnx",
                        "decoder.clean.int8.onnx",
                        "joiner.clean.int8.onnx",
                    ),
                };
                config.model_config.transducer = OfflineTransducerModelConfig {
                    encoder: file(folder, encoder),
                    decoder: file(folder, decoder),
                    joiner: file(folder, joiner),
                };
                config.model_config.model_type = Some("nemo_transducer".to_owned());
                tokens_name = Some("vocab.txt");
                Some(TransducerLayout::Int8)
            }
            Family::Cohere => {
                let cohere_layout = detect_cohere_layout(folder)?;
                let lang = resolve_cohere_language(cohere_layout, language)?;
                let (encoder, decoder, transducer_layout) = match cohere_layout {
                    CohereLayout::V1Int8 => (
                        "encoder.int8.onnx",
                        "decoder.int8.onnx",
                        TransducerLayout::Int8,
                    ),
                    CohereLayout::V2Int8 => (
                        "cohere-encoder.int8.onnx",
                        "cohere-decoder.int8.onnx",
                        TransducerLayout::Int8,
                    ),
                    CohereLayout::V2Float => (
                        "cohere-encoder.onnx",
                        "cohere-decoder.onnx",
                        TransducerLayout::FloatingPoint {
                            external_weights: false,
                        },
                    ),
                };
                config.model_config.cohere_transcribe = OfflineCohereTranscribeModelConfig {
                    encoder: file(folder, encoder),
                    decoder: file(folder, decoder),
                    language: Some(lang.clone()),
                    use_punct: true,
                    use_itn: true,
                };
                cohere_language = Some(lang);
                Some(transducer_layout)
            }
            Family::Qwen3Asr => {
                let (encoder, decoder, transducer_layout) = match detect_qwen3_layout(folder)? {
                    Qwen3Layout::Int8 => (
                        "encoder.int8.onnx",
                        "decoder.int8.onnx",
                        TransducerLayout::Int8,
                    ),
                    Qwen3Layout::FloatingPoint => (
                        "encoder.onnx",
                        "decoder.onnx",
                        TransducerLayout::FloatingPoint {
                            external_weights: false,
                        },
                    ),
                };
                config.model_config.qwen3_asr = OfflineQwen3ASRModelConfig {
                    conv_frontend: file(folder, "conv_frontend.onnx"),
                    encoder: file(folder, encoder),
                    decoder: file(folder, decoder),
                    tokenizer: file(folder, "tokenizer"),
                    max_total_len: 1024,
                    max_new_tokens: 256,
                    ..Default::default()
                };
                tokens_name = None;
                Some(transducer_layout)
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
        config.model_config.tokens = match tokens_name {
            Some(name) => file(folder, name),
            None => Some(String::new()),
        };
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
            cohere_language,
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
        if let Some(language) = &self.cohere_language {
            stream.set_option("language", language);
        }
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
        let error = OfflineSherpa::load(
            Family::Parakeet,
            "p".into(),
            folder,
            None,
            Acceleration::Cpu,
        )
        .err()
        .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("encoder.int8.onnx"), "{error}");
        let error = OfflineSherpa::load(
            Family::FluidVoice,
            "f".into(),
            folder,
            None,
            Acceleration::Cpu,
        )
        .err()
        .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(
            error.to_string().contains("encoder-model.int8.onnx.data"),
            "{error}"
        );
        let error =
            OfflineSherpa::load(Family::Cohere, "c".into(), folder, None, Acceleration::Cpu)
                .err()
                .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("tokens.txt"), "{error}");
        let error = OfflineSherpa::load(
            Family::Moonshine,
            "m".into(),
            folder,
            None,
            Acceleration::Cpu,
        )
        .err()
        .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("encoder_model.ort"), "{error}");
        assert!(matches!(
            StreamingSherpa::load("n".into(), folder, None, Acceleration::Cpu),
            Err(SpeechError::ModelNotFound(_))
        ));
        let error = OfflineSherpa::load(
            Family::Qwen3Asr,
            "q".into(),
            folder,
            None,
            Acceleration::Cpu,
        )
        .err()
        .unwrap();
        assert!(matches!(error, SpeechError::ModelNotFound(_)));
        assert!(error.to_string().contains("conv_frontend.onnx"), "{error}");
    }

    #[test]
    fn cohere_language_resolution_validates_v1_and_v2_codes() {
        assert_eq!(
            resolve_cohere_language(CohereLayout::V1Int8, None).unwrap(),
            "en"
        );
        assert_eq!(
            resolve_cohere_language(CohereLayout::V1Int8, Some("auto")).unwrap(),
            "en"
        );
        assert_eq!(
            resolve_cohere_language(CohereLayout::V2Int8, None).unwrap(),
            "auto"
        );
        assert_eq!(
            resolve_cohere_language(CohereLayout::V2Float, None).unwrap(),
            "auto"
        );
        assert_eq!(
            resolve_cohere_language(CohereLayout::V1Int8, Some("en-US")).unwrap(),
            "en"
        );
        assert_eq!(
            resolve_cohere_language(CohereLayout::V1Int8, Some("FR")).unwrap(),
            "fr"
        );
        assert!(matches!(
            resolve_cohere_language(CohereLayout::V1Int8, Some("sv")),
            Err(SpeechError::InvalidConfig(_))
        ));
    }

    #[test]
    fn provider_resolution_only_selects_matching_runtimes_and_rejects_int8_on_cuda() {
        // Fluid Speech Pro and Qwen3-ASR use MatMulNBits and accelerate on CUDA.
        for family in [Family::FluidVoice, Family::Qwen3Asr] {
            let (provider, note) = resolve_provider(
                family,
                Some(TransducerLayout::Int8),
                Acceleration::Gpu,
                &[SherpaProvider::Cpu, SherpaProvider::Cuda],
            );
            assert_eq!(provider, SherpaProvider::Cuda);
            assert!(note.is_none());
        }

        // Dynamic INT8 Cohere stays on CPU even when CUDA is available.
        let (provider, _) = resolve_provider(
            Family::Cohere,
            Some(TransducerLayout::Int8),
            Acceleration::Gpu,
            &[SherpaProvider::Cpu, SherpaProvider::Cuda],
        );
        assert_eq!(provider, SherpaProvider::Cpu);

        // Floating-point Cohere selects CUDA when available.
        let (provider, note) = resolve_provider(
            Family::Cohere,
            Some(TransducerLayout::FloatingPoint {
                external_weights: false,
            }),
            Acceleration::Gpu,
            &[SherpaProvider::Cpu, SherpaProvider::Cuda],
        );
        assert_eq!(provider, SherpaProvider::Cuda);
        assert!(note.is_none());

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
                OfflineSherpa::load(family, id.into(), &root.join(id), None, Acceleration::Cpu)
                    .unwrap();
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

    /// Downloads `YAP_TEST_MODEL_ID` via `models::download` into
    /// `YAP_TEST_MODEL_DIR`, verifies SHA-256/layout, loads it through
    /// `load_local_config`, and benchmarks transcription on `YAP_TEST_PCM`.
    #[cfg(feature = "downloads")]
    #[test]
    #[ignore = "downloads a real catalog model and benchmarks it on synthetic speech"]
    fn download_and_benchmark_catalog_model() {
        let id = std::env::var("YAP_TEST_MODEL_ID").unwrap();
        let dir = std::path::PathBuf::from(std::env::var("YAP_TEST_MODEL_DIR").unwrap());
        let pcm = std::fs::read(std::env::var("YAP_TEST_PCM").unwrap()).unwrap();
        let language = std::env::var("YAP_TEST_LANG").ok();
        let runs: usize = std::env::var("YAP_TEST_RUNS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5);
        let samples = pcm
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect::<Vec<_>>();

        let model = models::model(&id).expect("unknown model id");
        let cancelled = AtomicBool::new(false);
        let t_dl = std::time::Instant::now();
        let mut last_pct = 0_u64;
        let path = models::download(model, &dir, &cancelled, |done| {
            let pct = done.saturating_mul(100) / model.bytes.max(1);
            if pct >= last_pct + 25 {
                last_pct = pct;
                eprintln!("[{id}] download {pct}% ({done}/{})", model.bytes);
            }
        })
        .expect("model download failed");
        eprintln!(
            "[{id}] ready at {} in {:.1}s",
            path.display(),
            t_dl.elapsed().as_secs_f64()
        );
        assert!(models::installed(model, &dir));

        let t_load = std::time::Instant::now();
        let config = crate::SpeechConfig::local_with_acceleration(path, Acceleration::Cpu, None);
        let mut provider =
            crate::load_local_config(&config, language.as_deref()).expect("model load failed");
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

        let t_first = std::time::Instant::now();
        let first = provider
            .transcribe(&samples, &cancelled)
            .expect("first transcribe failed");
        let first_ms = t_first.elapsed().as_secs_f64() * 1000.0;

        let mut warm = Vec::with_capacity(runs);
        for _ in 0..runs {
            let t = std::time::Instant::now();
            let result = provider
                .transcribe(&samples, &cancelled)
                .expect("warm transcribe failed");
            warm.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(result.text, first.text);
        }
        warm.sort_by(f64::total_cmp);
        let median_ms = warm[warm.len() / 2];
        eprintln!(
            "[{id}] load={load_ms:.0}ms first={first_ms:.0}ms warm_median={median_ms:.0}ms text={:?}",
            first.text
        );
        assert!(
            first.text.to_ascii_lowercase().contains("player health"),
            "[{id}] unexpected transcript: {:?}",
            first.text
        );
    }
}

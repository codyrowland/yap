//! Downloadable on-device models.
//!
//! - Whisper (whisper.cpp): one `.bin` file per size, from Hugging Face.
//! - Parakeet, Moonshine and Nemotron (sherpa-onnx): a `.tar.bz2` per size
//!   from the sherpa-onnx `asr-models` GitHub release, unpacked into a folder
//!   named after the model id. Only the files the recognizer needs are
//!   extracted (see [`required_files`]).
//!
//! Downloading itself is enabled by the downloads feature.

use std::fs;
#[cfg(feature = "downloads")]
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(feature = "downloads")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "downloads")]
use crate::download;
use crate::{Result, SpeechError};

pub(crate) const COMPLETE_MARKER: &str = ".yap-complete";

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Whisper,
    /// NVIDIA Parakeet TDT, offline transducer.
    Parakeet,
    /// FluidVoice Fluid Speech Pro, dictation-tuned offline FastConformer-TDT.
    FluidVoice,
    /// Cohere Labs Cohere Transcribe, offline Conformer encoder-decoder.
    Cohere,
    /// Alibaba Qwen3-ASR, offline audio-encoder + Qwen3 LLM decoder.
    Qwen3Asr,
    /// Useful Sensors Moonshine v2, offline encoder + merged decoder.
    Moonshine,
    /// NVIDIA Nemotron streaming transducer: decodes while you speak.
    Nemotron,
}

impl Family {
    /// Whether this build includes the runtime for this family.
    pub fn available(self) -> bool {
        match self {
            Self::Whisper => cfg!(feature = "local-whisper"),
            _ => cfg!(feature = "local-sherpa"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Family::Whisper => "Whisper",
            Family::Parakeet => "Parakeet",
            Family::FluidVoice => "Fluid Speech",
            Family::Cohere => "Cohere Transcribe",
            Family::Qwen3Asr => "Qwen3-ASR",
            Family::Moonshine => "Moonshine",
            Family::Nemotron => "Nemotron",
        }
    }

    /// Whisper ships as one file; the sherpa-onnx families live in a folder.
    pub fn archived(self) -> bool {
        self != Family::Whisper
    }

    /// Nemotron models stream: they produce text while recording.
    pub fn streaming(self) -> bool {
        self == Family::Nemotron
    }
}

/// How a model's artifacts are fetched when downloading.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DownloadSource {
    /// Single file from Hugging Face (`ggerganov/whisper.cpp`).
    WhisperFile,
    /// `.tar.bz2` archive from `k2-fsa/sherpa-onnx` `asr-models` release.
    SherpaArchive,
    /// Individual pinned files downloaded from an immutable base URL into the model folder.
    MultiFile { base_url: &'static str },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Precision {
    Ggml,
    Gguf,
    Int8,
    Fp16,
    Fp32,
}

/// One required file inside a multi-file model directory, with optional
/// per-file size/SHA-256 verification and external ONNX weights tracking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VariantFile {
    pub name: &'static str,
    pub bytes: Option<u64>,
    pub sha256: Option<&'static str>,
    pub external_weights: bool,
}

impl VariantFile {
    pub const fn named(name: &'static str) -> Self {
        Self {
            name,
            bytes: None,
            sha256: None,
            external_weights: false,
        }
    }

    pub const fn pinned(name: &'static str, bytes: u64, sha256: &'static str) -> Self {
        Self {
            name,
            bytes: Some(bytes),
            sha256: Some(sha256),
            external_weights: false,
        }
    }

    pub const fn external_weights(
        name: &'static str,
        bytes: Option<u64>,
        sha256: Option<&'static str>,
    ) -> Self {
        Self {
            name,
            bytes,
            sha256,
            external_weights: true,
        }
    }
}

pub struct Model {
    pub id: &'static str,
    pub family: Family,
    pub precision: Precision,
    pub source: DownloadSource,
    /// Name shown in the UI after the family name.
    pub label: &'static str,
    pub note: &'static str,
    /// The downloaded file: the model itself (Whisper), an archive (Parakeet/Cohere),
    /// or empty for multi-file Hugging Face downloads (Fluid Speech).
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    /// Per-variant files required inside a multi-file model folder (empty for
    /// single-file Whisper models).
    pub files: &'static [VariantFile],
}

const TRANSDUCER_FILES: &[&str] = &[
    "encoder.int8.onnx",
    "decoder.int8.onnx",
    "joiner.int8.onnx",
    "tokens.txt",
];
const TRANSDUCER_INT8_VARIANT: &[VariantFile] = &[
    VariantFile::named("encoder.int8.onnx"),
    VariantFile::named("decoder.int8.onnx"),
    VariantFile::named("joiner.int8.onnx"),
    VariantFile::named("tokens.txt"),
];
const FLUID_SPEECH_PRO_FILES: &[&str] = &[
    "encoder-model.int8.onnx",
    "encoder-model.int8.onnx.data",
    "decoder.int8.onnx",
    "decoder.int8.onnx.data",
    "joiner.int8.onnx",
    "joiner.int8.onnx.data",
    "vocab.txt",
];
const FLUID_SPEECH_PRO_VARIANT: &[VariantFile] = &[
    VariantFile::pinned(
        "encoder-model.int8.onnx",
        955_592,
        "07ad77459bd3bb165c2c53e978ed1dfd64c6e129b18af2ec5ee38343be1d4451",
    ),
    VariantFile::external_weights(
        "encoder-model.int8.onnx.data",
        Some(745_971_712),
        Some("d2f8bfbb1fa399f207cde85aa3fabee0d67f6730cb31cbf31832c10de69f9c3c"),
    ),
    VariantFile::pinned(
        "decoder.int8.onnx",
        4_797,
        "0bd3e225124a8a90373e500f62516270fd85fdf42237aa569489b232d21cac08",
    ),
    VariantFile::external_weights(
        "decoder.int8.onnx.data",
        Some(47_251_456),
        Some("632c3cbf59d3e52d2f7f4dda3bf8e28c045f7a3bb3dbef0f44529ba63926efaa"),
    ),
    VariantFile::pinned(
        "joiner.int8.onnx",
        2_754,
        "c0e995b659ed5e15fc0c38408ee56cd9a03e6d3329f304c32b9d5017c8cdd381",
    ),
    VariantFile::external_weights(
        "joiner.int8.onnx.data",
        Some(6_564_352),
        Some("7473427ab99417fae8cf7025ba11507cb5dcc223194bae2f79064dde0936d0af"),
    ),
    VariantFile::pinned(
        "vocab.txt",
        93_939,
        "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    ),
];
const FLUID_SPEECH_PRO_CLEAN_VARIANT: &[VariantFile] = &[
    VariantFile::pinned(
        "encoder-model.clean.int8.onnx",
        1_293_960,
        "cc9ffaba4d01f3ba4ca276aa7d8b38719266522b426ee093d7f60513823f5b2b",
    ),
    VariantFile::external_weights(
        "encoder-model.int8.onnx.data",
        Some(745_971_712),
        Some("d2f8bfbb1fa399f207cde85aa3fabee0d67f6730cb31cbf31832c10de69f9c3c"),
    ),
    VariantFile::pinned(
        "decoder.clean.int8.onnx",
        4_797,
        "38b69847defd184b0b4924d161b70cf9b454a2ba2cdf776226f74acc519a7d84",
    ),
    VariantFile::external_weights(
        "decoder.int8.onnx.data",
        Some(47_251_456),
        Some("632c3cbf59d3e52d2f7f4dda3bf8e28c045f7a3bb3dbef0f44529ba63926efaa"),
    ),
    VariantFile::pinned(
        "joiner.clean.int8.onnx",
        2_760,
        "397e03c1de42926dc09a82ad0db3c65de92fb3600141bf5f0ab430a4161962f6",
    ),
    VariantFile::external_weights(
        "joiner.int8.onnx.data",
        Some(6_564_352),
        Some("7473427ab99417fae8cf7025ba11507cb5dcc223194bae2f79064dde0936d0af"),
    ),
    VariantFile::pinned(
        "vocab.txt",
        93_939,
        "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    ),
];
const COHERE_V1_FILES: &[&str] = &[
    "encoder.int8.onnx",
    "encoder.int8.onnx.data",
    "decoder.int8.onnx",
    "tokens.txt",
];
const COHERE_V1_VARIANT: &[VariantFile] = &[
    VariantFile::named("encoder.int8.onnx"),
    VariantFile::external_weights("encoder.int8.onnx.data", None, None),
    VariantFile::named("decoder.int8.onnx"),
    VariantFile::named("tokens.txt"),
];
const COHERE_V2_VARIANT: &[VariantFile] = &[
    VariantFile::named("cohere-encoder.int8.onnx"),
    VariantFile::named("cohere-decoder.int8.onnx"),
    VariantFile::named("tokens.txt"),
];
const COHERE_V2_FP_VARIANT: &[VariantFile] = &[
    VariantFile::named("cohere-encoder.onnx"),
    VariantFile::named("cohere-decoder.onnx"),
    VariantFile::named("tokens.txt"),
];
const COHERE_V2_GGUF_VARIANT: &[VariantFile] = &[
    VariantFile::pinned(
        "cohere-transcribe-2.0-Q8_0.gguf",
        160_930_880,
        "5f116bff673ecc27741874ee67d1a21e81afac19ea6bdf0444a49d91dbf1077b",
    ),
    VariantFile::external_weights(
        "mmproj-cohere-transcribe-2.0-Q8_0.gguf",
        Some(2_105_130_240),
        Some("0e454afa0be67a1bd0b9bd9ee04ddd3edaec613a0ba709d0ef9b067000b94a7a"),
    ),
];
const QWEN3_ASR_FILES: &[&str] = &[
    "conv_frontend.onnx",
    "encoder.int8.onnx",
    "decoder.int8.onnx",
    "decoder.q8a4g4.onnx.data",
    "tokenizer/merges.txt",
    "tokenizer/tokenizer_config.json",
    "tokenizer/vocab.json",
];
const QWEN3_ASR_1_7B_VARIANT: &[VariantFile] = &[
    VariantFile::pinned(
        "conv_frontend.onnx",
        48_080_441,
        "fa894a4ba53da6a4238f2a6ca0b09362e505d39cecbd646051b033e2e8d7e2fb",
    ),
    VariantFile::pinned(
        "encoder.int8.onnx",
        314_222_162,
        "436fbd910a0c8914851e5ac1354e807be9f283d08a5da728adaa609731c41469",
    ),
    VariantFile::pinned(
        "decoder.int8.onnx",
        894_226,
        "3fe2fa1e02234e073802f1518dcdee52f7de71da5760aec1bedba0871b5ab385",
    ),
    VariantFile::external_weights(
        "decoder.q8a4g4.onnx.data",
        Some(1_939_988_480),
        Some("67cc4a922100d65b77e87f0a41bf28b579cd2aa1a633625eeaa7b15c8c66ef6f"),
    ),
    VariantFile::pinned(
        "tokenizer/merges.txt",
        1_671_853,
        "8831e4f1a044471340f7c0a83d7bd71306a5b867e95fd870f74d0c5308a904d5",
    ),
    VariantFile::pinned(
        "tokenizer/tokenizer_config.json",
        12_487,
        "4942d005604266809309cabc9f4e9cb89ce855d59b14681fdc0e1cc62ea26c4c",
    ),
    VariantFile::pinned(
        "tokenizer/vocab.json",
        2_776_833,
        "ca10d7e9fb3ed18575dd1e277a2579c16d108e32f27439684afa0e10b1440910",
    ),
];
const MOONSHINE_FILES: &[&str] = &[
    "encoder_model.ort",
    "decoder_model_merged.ort",
    "tokens.txt",
];
const MOONSHINE_VARIANT: &[VariantFile] = &[
    VariantFile::named("encoder_model.ort"),
    VariantFile::named("decoder_model_merged.ort"),
    VariantFile::named("tokens.txt"),
];

/// Files a model folder must contain, found by name inside the archive or folder.
pub fn required_files(family: Family) -> &'static [&'static str] {
    match family {
        Family::Whisper => &[],
        Family::Parakeet | Family::Nemotron => TRANSDUCER_FILES,
        Family::FluidVoice => FLUID_SPEECH_PRO_FILES,
        Family::Cohere => COHERE_V1_FILES,
        Family::Qwen3Asr => QWEN3_ASR_FILES,
        Family::Moonshine => MOONSHINE_FILES,
    }
}

/// Per-variant file specifications for `model` (supports distinct precision
/// variants and external ONNX tensor weight files without colliding with INT8
/// installs).
pub fn variant_files(model: &Model) -> &'static [VariantFile] {
    model.files
}

/// True when `model` requires an external ONNX tensor data file (such as
/// `encoder.weights` or `encoder-model.int8.onnx.data`) alongside its graph file.
pub fn has_external_weights(model: &Model) -> bool {
    model.files.iter().any(|file| file.external_weights)
}

/// Default recommended on-device model for new installs (CPU-first, fast, high accuracy).
pub const DEFAULT_MODEL_ID: &str = "cohere-transcribe-2.0-nano";

pub const MODELS: [Model; 19] = [
    Model {
        id: "tiny",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "tiny",
        note: "Fastest · lowest accuracy",
        filename: "ggml-tiny.bin",
        bytes: 77_691_713,
        sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        files: &[],
    },
    Model {
        id: "base",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "base",
        note: "Fast · short notes",
        filename: "ggml-base.bin",
        bytes: 147_951_465,
        sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        files: &[],
    },
    Model {
        id: "small",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "small",
        note: "Balanced",
        filename: "ggml-small.bin",
        bytes: 487_601_967,
        sha256: "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        files: &[],
    },
    Model {
        id: "medium",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "medium",
        note: "Accurate · slower",
        filename: "ggml-medium.bin",
        bytes: 1_533_763_059,
        sha256: "6c14d5adee5f86394037b4e4e8b59f1673b6cee10e3cf0b11bbdbee79c156208",
        files: &[],
    },
    Model {
        id: "large-v3",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "large-v3",
        note: "Most accurate · slowest",
        filename: "ggml-large-v3.bin",
        bytes: 3_095_033_483,
        sha256: "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
        files: &[],
    },
    Model {
        id: "large-v3-turbo",
        family: Family::Whisper,
        precision: Precision::Ggml,
        source: DownloadSource::WhisperFile,
        label: "large-v3-turbo",
        note: "Near large-v3 accuracy · much faster",
        filename: "ggml-large-v3-turbo.bin",
        bytes: 1_624_555_275,
        sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        files: &[],
    },
    Model {
        id: "parakeet-tdt-0.6b-v3",
        family: Family::Parakeet,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "TDT 0.6B v3",
        note: "25 European languages · detects language · fast on CPU",
        filename: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2",
        bytes: 488_251_891,
        sha256: "a2bc508667e1016024d4a335627c1f3d866a0b9e70a2279fed299b18e756e3d1",
        files: TRANSDUCER_INT8_VARIANT,
    },
    Model {
        id: "parakeet-tdt-0.6b-v2",
        family: Family::Parakeet,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "TDT 0.6B v2",
        note: "English only · very low latency",
        filename: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2",
        bytes: 482_440_461,
        sha256: "6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714",
        files: TRANSDUCER_INT8_VARIANT,
    },
    Model {
        id: "fluid-speech-pro",
        family: Family::FluidVoice,
        precision: Precision::Int8,
        source: DownloadSource::MultiFile {
            base_url: "https://huggingface.co/FluidVoice-Labs/fluid-speech-pro-onnx/resolve/fa588e9f87f1b9ad0ca2e2d8f7eaf84dc3803581",
        },
        label: "Pro",
        note: "25 European languages · verbatim · GPU-accelerated",
        filename: "",
        bytes: 800_844_602,
        sha256: "",
        files: FLUID_SPEECH_PRO_VARIANT,
    },
    Model {
        id: "fluid-speech-pro-clean",
        family: Family::FluidVoice,
        precision: Precision::Int8,
        source: DownloadSource::MultiFile {
            base_url: "https://huggingface.co/FluidVoice-Labs/fluid-speech-pro-onnx/resolve/fa588e9f87f1b9ad0ca2e2d8f7eaf84dc3803581",
        },
        label: "Pro (Clean)",
        note: "25 European languages · removes fillers & repeats · GPU-accelerated",
        filename: "",
        bytes: 801_182_976,
        sha256: "",
        files: FLUID_SPEECH_PRO_CLEAN_VARIANT,
    },
    Model {
        id: "cohere-transcribe-2.0-nano",
        family: Family::Cohere,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "2.0 Nano",
        note: "14 languages · auto-detects language · recommended, fast on CPU",
        filename: "sherpa-onnx-cohere-transcribe-2.0-nano-int8.tar.bz2",
        bytes: 515_904_224,
        sha256: "9ebcb7a6e2717f685111d515e39e872bc54e9c2bd45c2b16a52e8b619b9cafb3",
        files: COHERE_V2_VARIANT,
    },
    Model {
        id: "cohere-transcribe-2.0-nano-fp",
        family: Family::Cohere,
        precision: Precision::Fp32,
        source: DownloadSource::SherpaArchive,
        label: "2.0 Nano (GPU)",
        note: "14 languages · auto-detects language · full precision · GPU-accelerated",
        filename: "sherpa-onnx-cohere-transcribe-2.0-nano.tar.bz2",
        bytes: 643_198_551,
        sha256: "ec4960bec0400d68f454dfc506b01e6e4f6dc9722822c6789b5c769c8cf6c8bf",
        files: COHERE_V2_FP_VARIANT,
    },
    Model {
        id: "cohere-transcribe-2.0",
        family: Family::Cohere,
        precision: Precision::Gguf,
        source: DownloadSource::MultiFile {
            base_url: "https://huggingface.co/ggml-org/cohere-transcribe-2.0-GGUF/resolve/b26fe47af11efd31155c56ae45299a56840fcfb8",
        },
        label: "2.0 (2B)",
        note: "14 languages · highest accuracy · CPU or GPU (Vulkan/Metal)",
        filename: "",
        bytes: 2_266_061_120,
        sha256: "",
        files: COHERE_V2_GGUF_VARIANT,
    },
    Model {
        id: "cohere-transcribe-14-lang",
        family: Family::Cohere,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "14-lang (2B)",
        note: "14 languages · uses spoken-language setting · high accuracy",
        filename: "sherpa-onnx-cohere-transcribe-14-lang-int8-2026-04-01.tar.bz2",
        bytes: 1_699_791_751,
        sha256: "bd582588d50685a795dcd2807ab77e11361b8312d96c53884682def45ab4206d",
        files: COHERE_V1_VARIANT,
    },
    Model {
        id: "qwen3-asr-1.7b",
        family: Family::Qwen3Asr,
        precision: Precision::Int8,
        source: DownloadSource::MultiFile {
            base_url: "https://huggingface.co/mccma/sherpa-onnx-qwen3-asr-1.7B-q8-2026-12-10/resolve/f3a7b44c355ddfa4c2ecdd571e16a2bd7c127b24",
        },
        label: "1.7B (Q8)",
        note: "30 languages & 22 dialects · auto-detects language · GPU-accelerated",
        filename: "",
        bytes: 2_307_646_482,
        sha256: "",
        files: QWEN3_ASR_1_7B_VARIANT,
    },
    Model {
        id: "moonshine-tiny-en",
        family: Family::Moonshine,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "tiny",
        note: "English · smallest · runs on any laptop",
        filename: "sherpa-onnx-moonshine-tiny-en-quantized-2026-02-27.tar.bz2",
        bytes: 29_858_559,
        sha256: "9ec31b342d8fa3240c3b81b8f82e1cf7e3ac467c93ca5a999b741d5887164f8d",
        files: MOONSHINE_VARIANT,
    },
    Model {
        id: "moonshine-base-en",
        family: Family::Moonshine,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "base",
        note: "English · better accuracy, still light",
        filename: "sherpa-onnx-moonshine-base-en-quantized-2026-02-27.tar.bz2",
        bytes: 111_266_225,
        sha256: "43232c1d13013d37317163baec3135bd771a186a4356f28c889bab453bb0e891",
        files: MOONSHINE_VARIANT,
    },
    Model {
        id: "nemotron-streaming-en-0.6b",
        family: Family::Nemotron,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "Speech Streaming EN 0.6B",
        note: "English · text appears while you speak",
        filename: "sherpa-onnx-nemotron-speech-streaming-en-0.6b-560ms-int8-2026-04-25.tar.bz2",
        bytes: 463_945_051,
        sha256: "78e2b79fcf7271553a74402a76b771b09ea40117a39566a79f52235b23db6358",
        files: TRANSDUCER_INT8_VARIANT,
    },
    Model {
        id: "nemotron-3.5-streaming-0.6b",
        family: Family::Nemotron,
        precision: Precision::Int8,
        source: DownloadSource::SherpaArchive,
        label: "3.5 ASR Streaming 0.6B",
        note: "Multilingual · uses the spoken-language setting · live text",
        filename: "sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11.tar.bz2",
        bytes: 475_271_763,
        sha256: "c6bf5e0df765f9d5b43bc9e0536d4b4b3e7d40bdf5ecf13e45f134c51c05ae3a",
        files: TRANSDUCER_INT8_VARIANT,
    },
];

pub fn model(id: &str) -> Option<&'static Model> {
    MODELS.iter().find(|model| model.id == id)
}

/// The model a saved `local_model_path` points at, matched by its final path
/// component (a Whisper file name or a sherpa-onnx model folder name).
pub fn for_path(path: &Path) -> Option<&'static Model> {
    let name = path.file_name()?.to_str()?;
    MODELS.iter().find(|model| {
        if model.family.archived() {
            model.id == name
        } else {
            model.filename == name
        }
    })
}

/// Whether the spoken-language setting applies. Parakeet and Fluid Speech
/// detect the language themselves; Moonshine and Nemotron EN are English only.
pub fn accepts_language(model: &Model) -> bool {
    model.family == Family::Whisper
        || model.family == Family::Cohere
        || model.id == "nemotron-3.5-streaming-0.6b"
}

/// True when `model` runs through Yap's local `llama-server` GGUF multimodal
/// ASR runtime (e.g. Cohere Transcribe 2.0 2B).
pub fn uses_llama_server(model: &Model) -> bool {
    model.precision == Precision::Gguf
}

/// True when a Sherpa model's ONNX graph benefits from and accelerates on
/// ONNX Runtime CUDA (e.g. Fluid Speech Pro's `MatMulNBits` + FP Conv/LSTM,
/// or floating-point Cohere/Parakeet variants). Dynamic INT8 models that rely
/// on CPU-only unsigned ops stay on CPU.
pub fn supports_sherpa_cuda(model: &Model) -> bool {
    match model.family {
        Family::FluidVoice | Family::Qwen3Asr => true,
        Family::Parakeet | Family::Cohere => {
            matches!(model.precision, Precision::Fp16 | Precision::Fp32)
        }
        Family::Whisper | Family::Moonshine | Family::Nemotron => false,
    }
}

/// Whether a saved `local_model_path` points at a complete download: a
/// Whisper file, or a sherpa-onnx model folder with all its files. Paths that
/// are not in the catalog (a custom whisper.cpp file) only need to exist.
pub fn path_installed(path: &Path) -> bool {
    match (for_path(path), path.parent()) {
        (Some(model), Some(directory)) => installed(model, directory),
        _ => path.is_file(),
    }
}

/// "Whisper large-v3-turbo", "Parakeet TDT 0.6B v3", "Moonshine tiny".
pub fn display_name(model: &Model) -> String {
    format!("{} {}", model.family.name(), model.label)
}

/// Where an installed model lives: a file for Whisper, a folder otherwise.
pub fn path(model: &Model, directory: &Path) -> PathBuf {
    if model.family.archived() {
        directory.join(model.id)
    } else {
        directory.join(model.filename)
    }
}

#[cfg(feature = "downloads")]
fn url(model: &Model) -> String {
    match model.source {
        DownloadSource::WhisperFile => format!(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}",
            model.filename
        ),
        DownloadSource::SherpaArchive => format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/{}",
            model.filename
        ),
        DownloadSource::MultiFile { base_url } => base_url.to_owned(),
    }
}

/// Checks whether a multi-file model folder has its completion marker and every
/// required variant file (including external weights and pinned sizes).
pub fn folder_complete(files: &[VariantFile], folder: &Path) -> bool {
    folder.join(COMPLETE_MARKER).is_file()
        && files.iter().all(|file| {
            let file_path = folder.join(file.name);
            fs::metadata(&file_path).is_ok_and(|meta| {
                meta.is_file() && file.bytes.is_none_or(|expected| meta.len() == expected)
            })
        })
}

/// Verifies every pinned file size and SHA-256 inside `folder` against `files`.
#[cfg(feature = "downloads")]
pub fn verify_variant_files(files: &[VariantFile], folder: &Path) -> Result<()> {
    for file in files {
        let path = folder.join(file.name);
        if !path.is_file() {
            return Err(SpeechError::Io(format!(
                "Model folder is missing {}",
                file.name
            )));
        }
        if let Some(expected_sha) = file.sha256 {
            let (bytes, digest) = download::sha256_file(&path)?;
            if file.bytes.is_some_and(|expected| bytes != expected) {
                return Err(SpeechError::Io(format!(
                    "Model file {} had unexpected size",
                    file.name
                )));
            }
            if digest != expected_sha {
                return Err(SpeechError::Io(format!(
                    "Model file {} failed integrity check",
                    file.name
                )));
            }
        } else if let Some(expected_bytes) = file.bytes {
            let meta = fs::metadata(&path).map_err(|error| SpeechError::Io(error.to_string()))?;
            if meta.len() != expected_bytes {
                return Err(SpeechError::Io(format!(
                    "Model file {} had unexpected size",
                    file.name
                )));
            }
        }
    }
    Ok(())
}

pub fn installed(model: &Model, directory: &Path) -> bool {
    let path = path(model, directory);
    if model.family.archived() {
        folder_complete(variant_files(model), &path)
    } else {
        fs::metadata(&path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == model.bytes)
    }
}

/// Deletes a downloaded model. Missing files are not an error.
pub fn remove(model: &Model, directory: &Path) -> Result<()> {
    let path = path(model, directory);
    let result = if model.family.archived() {
        fs::remove_dir_all(&path)
    } else {
        fs::remove_file(&path)
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SpeechError::Io(error.to_string())),
    }
}

/// Downloads, verifies and (for Parakeet) unpacks a model. `progress` gets
/// the number of bytes downloaded so far.
#[cfg(feature = "downloads")]
pub fn download(
    model: &Model,
    directory: &Path,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> Result<PathBuf> {
    fs::create_dir_all(directory).map_err(|error| SpeechError::Io(error.to_string()))?;
    let final_path = path(model, directory);
    if !model.family.archived() && installed(model, directory) {
        let mut file =
            File::open(&final_path).map_err(|error| SpeechError::Io(error.to_string()))?;
        if download::verify(&mut file, model.sha256).is_ok() {
            return Ok(final_path);
        }
    }
    if model.family.archived() && installed(model, directory) {
        return Ok(final_path);
    }

    if let DownloadSource::MultiFile { base_url } = model.source {
        let mut completed_bytes = 0_u64;
        download::into_folder(&final_path, |staging| {
            for file in variant_files(model) {
                if cancelled.load(Ordering::Relaxed) {
                    return Err(SpeechError::Cancelled);
                }
                let expected_bytes = file.bytes.ok_or_else(|| {
                    SpeechError::InvalidConfig(format!("Model file {} is missing size", file.name))
                })?;
                let expected_sha = file.sha256.ok_or_else(|| {
                    SpeechError::InvalidConfig(format!(
                        "Model file {} is missing SHA-256",
                        file.name
                    ))
                })?;
                let file_url = format!("{base_url}/{}", file.name);
                let target = staging.join(file.name);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| SpeechError::Io(error.to_string()))?;
                }
                download::fetch(
                    &file_url,
                    &target,
                    expected_bytes,
                    expected_sha,
                    cancelled,
                    &mut |file_downloaded| progress(completed_bytes + file_downloaded),
                )?;
                completed_bytes = completed_bytes.saturating_add(expected_bytes);
            }
            verify_variant_files(variant_files(model), staging)?;
            Ok(())
        })?;
        return Ok(final_path);
    }

    let partial = directory.join(format!("{}.part", model.filename));
    let result = (|| {
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }

        download::fetch(
            &url(model),
            &partial,
            model.bytes,
            model.sha256,
            cancelled,
            &mut progress,
        )?;
        if model.family.archived() {
            let wanted: Vec<&str> = variant_files(model).iter().map(|file| file.name).collect();
            download::unpack_tar_bz2(&partial, &final_path, &wanted, cancelled)?;
            verify_variant_files(variant_files(model), &final_path)?;
        } else {
            fs::rename(&partial, &final_path)
                .map_err(|error| SpeechError::Io(error.to_string()))?;
        }
        Ok(final_path.clone())
    })();
    // The archive is only needed until it is unpacked.
    if result.is_err() || model.family.archived() {
        let _ = fs::remove_file(partial);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "downloads")]
    use crate::download::{staging_dir, unpack_tar_bz2};
    #[cfg(feature = "downloads")]
    use std::io::Write;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("yap-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn model_ids_only_resolve_to_known_files() {
        assert_eq!(model("base").unwrap().filename, "ggml-base.bin");
        assert!(model("../../secret").is_none());
        let ids = MODELS
            .iter()
            .map(|model| model.id)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(), MODELS.len());
    }

    #[test]
    fn saved_paths_map_back_to_models() {
        let directory = Path::new(r"C:\Users\Test\models");
        for model in &MODELS {
            assert_eq!(for_path(&path(model, directory)).unwrap().id, model.id);
        }
        assert!(for_path(Path::new(r"C:\other\custom.bin")).is_none());
        assert_eq!(
            display_name(model("parakeet-tdt-0.6b-v3").unwrap()),
            "Parakeet TDT 0.6B v3"
        );
        let default_model = model(DEFAULT_MODEL_ID).expect("default model must exist in catalog");
        assert_eq!(default_model.family, Family::Cohere);
        assert!(
            !supports_sherpa_cuda(default_model),
            "default model must run on CPU without requiring GPU runtimes"
        );
    }

    #[test]
    fn folder_models_count_as_installed() {
        let directory = temp_dir("path-installed");
        let model = model("parakeet-tdt-0.6b-v3").unwrap();
        let folder = path(model, &directory);
        assert!(!path_installed(&folder));
        fs::create_dir_all(&folder).unwrap();
        for file in required_files(model.family) {
            fs::write(folder.join(file), b"x").unwrap();
        }
        assert!(!path_installed(&folder), "unfinished unpack must not count");
        fs::write(folder.join(COMPLETE_MARKER), []).unwrap();
        assert!(path_installed(&folder));
        let custom = directory.join("my-finetune.bin");
        assert!(!path_installed(&custom));
        fs::write(&custom, b"x").unwrap();
        assert!(path_installed(&custom));
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(feature = "downloads")]
    fn archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, *data).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut compressed = Vec::new();
        let mut encoder = bzip2::write::BzEncoder::new(&mut compressed, bzip2::Compression::fast());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap();
        compressed
    }

    #[cfg(feature = "downloads")]
    #[test]
    fn unpacks_only_the_needed_parakeet_files() {
        let directory = temp_dir("unpack");
        let source = directory.join("model.tar.bz2");
        fs::write(
            &source,
            archive(&[
                ("sherpa-onnx-nemo-parakeet/encoder.int8.onnx", b"e"),
                ("sherpa-onnx-nemo-parakeet/decoder.int8.onnx", b"d"),
                ("sherpa-onnx-nemo-parakeet/joiner.int8.onnx", b"j"),
                ("sherpa-onnx-nemo-parakeet/tokens.txt", b"t"),
                ("sherpa-onnx-nemo-parakeet/test_wavs/0.wav", b"w"),
            ]),
        )
        .unwrap();
        let destination = directory.join("parakeet-tdt-0.6b-v3");
        unpack_tar_bz2(
            &source,
            &destination,
            TRANSDUCER_FILES,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(installed(
            model("parakeet-tdt-0.6b-v3").unwrap(),
            &directory
        ));
        assert_eq!(fs::read(destination.join("tokens.txt")).unwrap(), b"t");
        assert!(!destination.join("0.wav").exists());
        assert!(!destination.join("test_wavs").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(feature = "downloads")]
    #[test]
    fn unpacks_moonshine_v2_files() {
        let directory = temp_dir("moonshine");
        let source = directory.join("model.tar.bz2");
        fs::write(
            &source,
            archive(&[
                ("m/encoder_model.ort", b"e"),
                ("m/decoder_model_merged.ort", b"d"),
                ("m/tokens.txt", b"t"),
                ("m/LICENSE", b"l"),
            ]),
        )
        .unwrap();
        let model = model("moonshine-tiny-en").unwrap();
        unpack_tar_bz2(
            &source,
            &path(model, &directory),
            required_files(model.family),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(installed(model, &directory));
        assert!(!path(model, &directory).join("LICENSE").exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn every_family_has_files_and_only_nemotron_streams() {
        for model in &MODELS {
            assert_eq!(
                model.family.archived(),
                !required_files(model.family).is_empty()
            );
            assert_eq!(model.family.archived(), !variant_files(model).is_empty());
            assert_eq!(model.family.streaming(), model.family == Family::Nemotron);
            match model.source {
                DownloadSource::MultiFile { base_url } => {
                    assert!(base_url.starts_with("https://"), "{}", model.id);
                    let mut sum = 0_u64;
                    for file in variant_files(model) {
                        let bytes = file.bytes.expect("multi-file entry must pin bytes");
                        let sha = file.sha256.expect("multi-file entry must pin sha256");
                        assert_eq!(sha.len(), 64, "{}/{}", model.id, file.name);
                        sum += bytes;
                    }
                    assert_eq!(sum, model.bytes, "{}", model.id);
                }
                _ => {
                    assert_eq!(model.sha256.len(), 64, "{}", model.id);
                }
            }
        }
    }

    #[test]
    fn variant_files_track_external_weights_and_verify_sizes() {
        let directory = temp_dir("variant-ext");
        let fp_dir = directory.join("parakeet-tdt-0.6b-v3-fp32");
        let int8_dir = path(model("parakeet-tdt-0.6b-v3").unwrap(), &directory);
        assert_ne!(fp_dir, int8_dir);

        const FP_VARIANT: &[VariantFile] = &[
            VariantFile::named("encoder.onnx"),
            VariantFile::external_weights("encoder.weights", Some(5), None),
            VariantFile::named("decoder.onnx"),
            VariantFile::named("joiner.onnx"),
            VariantFile::named("tokens.txt"),
        ];
        assert!(FP_VARIANT.iter().any(|file| file.external_weights));

        fs::create_dir_all(&fp_dir).unwrap();
        for name in ["encoder.onnx", "decoder.onnx", "joiner.onnx", "tokens.txt"] {
            fs::write(fp_dir.join(name), b"x").unwrap();
        }
        fs::write(fp_dir.join(COMPLETE_MARKER), []).unwrap();
        assert!(
            !folder_complete(FP_VARIANT, &fp_dir),
            "missing external weights must fail completeness"
        );
        fs::write(fp_dir.join("encoder.weights"), b"123").unwrap();
        assert!(
            !folder_complete(FP_VARIANT, &fp_dir),
            "size-mismatched external weights must fail completeness"
        );
        fs::write(fp_dir.join("encoder.weights"), b"12345").unwrap();
        assert!(folder_complete(FP_VARIANT, &fp_dir));
        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(feature = "downloads")]
    #[test]
    fn incomplete_parakeet_archive_leaves_nothing_installed() {
        let directory = temp_dir("incomplete");
        let source = directory.join("model.tar.bz2");
        fs::write(&source, archive(&[("x/encoder.int8.onnx", b"e")])).unwrap();
        let destination = directory.join("parakeet-tdt-0.6b-v3");
        let error = unpack_tar_bz2(
            &source,
            &destination,
            TRANSDUCER_FILES,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(error, SpeechError::Io(_)));
        assert!(error.to_string().contains("missing"), "{error}");
        assert!(!destination.exists());
        assert!(!staging_dir(&destination).exists());
        fs::remove_dir_all(directory).unwrap();
    }
}

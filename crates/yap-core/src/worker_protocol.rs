//! Bounded, versioned framing protocol for optional out-of-process GPU workers
//! communicating with Yap Desktop over private parent-child pipes.
//!
//! Each frame has the wire layout:
//! - 4 bytes: magic (`b"YAPW"`)
//! - 4 bytes: big-endian `header_len` (UTF-8 JSON, bounded by [`MAX_HEADER_BYTES`])
//! - 4 bytes: big-endian `binary_len` (optional binary payload, bounded by [`MAX_BINARY_BYTES`])
//! - `header_len` bytes: header payload
//! - `binary_len` bytes: binary payload (for `Transcribe`: little-endian `f32` mono 16 kHz PCM)

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::speech::ExecutionInfo;

pub const PROTOCOL_VERSION: u32 = 1;
pub const FRAME_MAGIC: [u8; 4] = *b"YAPW";
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// 32 MiB accommodates over 8 minutes of 16 kHz mono f32 PCM (Yap caps at 5 minutes).
pub const MAX_BINARY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuAdapter {
    pub index: u32,
    pub name: String,
    pub backend: String,
    pub vram_total_mb: Option<u64>,
    pub vram_free_mb: Option<u64>,
    pub driver_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerErrorCode {
    ProtocolMismatch,
    InvalidRequest,
    ModelNotFound,
    DeviceUnavailable,
    OutOfMemory,
    InferenceFailed,
    Cancelled,
}

impl WorkerErrorCode {
    /// True when the failure is specific to the GPU device or worker runtime
    /// and a single retry on local CPU may succeed for an uncancelled request.
    pub fn allows_cpu_fallback(self) -> bool {
        matches!(
            self,
            Self::DeviceUnavailable | Self::OutOfMemory | Self::InferenceFailed
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerRequest {
    Hello {
        protocol_version: u32,
    },
    LoadModel {
        request_id: u64,
        model_id: String,
        artifact: String,
        language: Option<String>,
        gpu_device: Option<u32>,
    },
    Transcribe {
        request_id: u64,
        recording_id: u64,
        sample_count: usize,
    },
    Cancel {
        recording_id: u64,
    },
    UnloadModel,
    Shutdown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerResponse {
    Ready {
        protocol_version: u32,
        worker_version: String,
        runtime_version: String,
        backend: String,
        adapters: Vec<GpuAdapter>,
    },
    ModelLoaded {
        request_id: u64,
        model_id: String,
        execution: ExecutionInfo,
    },
    Transcript {
        request_id: u64,
        recording_id: u64,
        text: String,
        model_id: String,
        execution: ExecutionInfo,
    },
    Cancelled {
        request_id: u64,
        recording_id: u64,
    },
    Unloaded,
    Error {
        request_id: Option<u64>,
        recording_id: Option<u64>,
        code: WorkerErrorCode,
        message: String,
    },
}

/// Writes one bounded frame (`header` bytes + optional `binary` payload) and flushes.
pub fn write_frame(writer: &mut impl Write, header: &[u8], binary: &[u8]) -> io::Result<()> {
    if header.len() > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker frame header exceeds maximum size",
        ));
    }
    if binary.len() > MAX_BINARY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker frame payload exceeds maximum size",
        ));
    }
    let mut prefix = [0_u8; 12];
    prefix[0..4].copy_from_slice(&FRAME_MAGIC);
    prefix[4..8].copy_from_slice(&(header.len() as u32).to_be_bytes());
    prefix[8..12].copy_from_slice(&(binary.len() as u32).to_be_bytes());
    writer.write_all(&prefix)?;
    writer.write_all(header)?;
    if !binary.is_empty() {
        writer.write_all(binary)?;
    }
    writer.flush()
}

/// Reads one bounded frame. Returns `Ok(None)` on clean EOF before the next frame.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut prefix = [0_u8; 12];
    match reader.read_exact(&mut prefix[..1]) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    reader.read_exact(&mut prefix[1..])?;
    if prefix[0..4] != FRAME_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid worker frame magic",
        ));
    }
    let header_len = u32::from_be_bytes(prefix[4..8].try_into().unwrap()) as usize;
    let binary_len = u32::from_be_bytes(prefix[8..12].try_into().unwrap()) as usize;
    if header_len == 0 || header_len > MAX_HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker frame header length out of bounds",
        ));
    }
    if binary_len > MAX_BINARY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worker frame payload length out of bounds",
        ));
    }
    let mut header = vec![0_u8; header_len];
    reader.read_exact(&mut header)?;
    let mut binary = vec![0_u8; binary_len];
    if binary_len > 0 {
        reader.read_exact(&mut binary)?;
    }
    Ok(Some((header, binary)))
}

/// Encodes mono f32 samples into little-endian bytes for a `Transcribe` frame.
pub fn encode_pcm_f32(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Decodes little-endian f32 PCM bytes and verifies the declared sample count.
pub fn decode_pcm_f32(bytes: &[u8], expected_samples: usize) -> io::Result<Vec<f32>> {
    let expected_bytes = expected_samples
        .checked_mul(4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "sample count overflow"))?;
    if bytes.len() != expected_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PCM payload size does not match sample_count",
        ));
    }
    let (chunks, remainder) = bytes.as_chunks::<4>();
    if !remainder.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unaligned PCM payload",
        ));
    }
    Ok(chunks.iter().copied().map(f32::from_le_bytes).collect())
}

/// Returns true when a Vulkan adapter name or log line identifies a CPU
/// software rasterizer (such as llvmpipe, lavapipe, SwiftShader, or Microsoft
/// Basic Render Driver) rather than a real GPU.
pub fn is_software_vulkan_device(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("llvmpipe")
        || lower.contains("lavapipe")
        || lower.contains("swiftshader")
        || lower.contains("microsoft basic render")
        || lower.contains("software rasterizer")
}

/// Native backend execution evidence parsed from `whisper.cpp` / `ggml` logs.
///
/// Used both by `yap-gpu-worker` (for CUDA, Vulkan, and Metal workers) and by
/// in-process Metal builds on Apple Silicon to prove that the requested GPU
/// backend actually allocated model buffers and executed rather than silently
/// falling back to CPU.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BackendEvidence {
    pub backend: Option<String>,
    pub device_label: Option<String>,
    pub gpu_buffer_allocated: bool,
    pub saw_cpu_fallback: bool,
    pub saw_software_vulkan: bool,
    pub adapters_seen: Vec<String>,
}

impl BackendEvidence {
    pub const fn new() -> Self {
        Self {
            backend: None,
            device_label: None,
            gpu_buffer_allocated: false,
            saw_cpu_fallback: false,
            saw_software_vulkan: false,
            adapters_seen: Vec::new(),
        }
    }

    /// Clears per-load backend evidence while preserving previously discovered
    /// adapter names from process-wide backend initialization.
    pub fn reset_for_load(&mut self) {
        self.backend = None;
        self.device_label = None;
        self.gpu_buffer_allocated = false;
        self.saw_cpu_fallback = false;
        self.saw_software_vulkan = false;
    }

    fn record_adapter(&mut self, name: &str) {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !self.adapters_seen.iter().any(|seen| seen == trimmed) {
            self.adapters_seen.push(trimmed.to_owned());
        }
    }

    fn classify_backend_token(token: &str) -> Option<&'static str> {
        if token.starts_with("CUDA") {
            Some("cuda")
        } else if token.starts_with("Vulkan") {
            Some("vulkan")
        } else if token == "Metal" || token.starts_with("Metal_") || token.starts_with("MTL") {
            Some("metal")
        } else {
            None
        }
    }

    /// Parses one native `whisper.cpp` or `ggml` log line.
    pub fn observe_line(&mut self, line: &str) {
        let lower = line.to_ascii_lowercase();

        // e.g. "whisper_init_state: using CUDA0 backend"
        //      "whisper_init_state: using Vulkan0 backend"
        //      "whisper_init_state: using Metal backend"
        //      "whisper_init_state: using CPU backend"
        if let Some(rest) = line.split("using ").nth(1)
            && let Some(backend_name) = rest.split(" backend").next()
        {
            let token = backend_name.trim();
            if let Some(backend) = Self::classify_backend_token(token) {
                self.backend = Some(backend.to_owned());
                self.device_label = Some(token.to_owned());
            } else if token.eq_ignore_ascii_case("CPU") {
                self.saw_cpu_fallback = true;
            }
        }

        // e.g. "whisper_model_load:        CUDA0 total size =   147.37 MB"
        //      "whisper_model_load:      Vulkan0 total size =   147.37 MB"
        //      "whisper_model_load:        Metal total size =   147.37 MB"
        //      "whisper_model_load: Metal_Private total size =  147.37 MB"
        if let Some(before) = line.split(" total size =").next()
            && line.contains(" total size =")
            && let Some(token) = before.split_whitespace().last()
        {
            if let Some(backend) = Self::classify_backend_token(token) {
                self.backend = Some(backend.to_owned());
                self.device_label = Some(token.to_owned());
                self.gpu_buffer_allocated = true;
            } else if token.eq_ignore_ascii_case("CPU") {
                self.saw_cpu_fallback = true;
            }
        }

        if (lower.contains("cuda") || lower.contains("vulkan") || lower.contains("metal"))
            && lower.contains("buffer size")
        {
            self.gpu_buffer_allocated = true;
        }

        // CUDA: "  Device 0: NVIDIA GeForce RTX 3080, compute capability 8.6, VMM: yes"
        if let Some(idx) = line.find("Device ")
            && let Some(colon) = line[idx..].find(':')
        {
            let rest = line[idx + colon + 1..].trim();
            let name = rest.split(',').next().unwrap_or(rest).trim();
            self.record_adapter(name);
        }

        // Vulkan: "ggml_vulkan: 0 = AMD Radeon RX 7900 XTX (radv) | uma: 0 | ..."
        if let Some(rest) = line.split("ggml_vulkan:").nth(1) {
            let trimmed = rest.trim();
            if trimmed.contains("Device type is CPU") {
                self.saw_software_vulkan = true;
            } else if let Some((idx_str, rhs)) = trimmed.split_once('=')
                && idx_str.trim().chars().all(|c| c.is_ascii_digit())
                && !idx_str.trim().is_empty()
            {
                let before_pipe = rhs.split('|').next().unwrap_or(rhs).trim();
                let name = before_pipe
                    .rsplit_once(" (")
                    .map(|(head, _)| head.trim())
                    .unwrap_or(before_pipe);
                if is_software_vulkan_device(name) {
                    self.saw_software_vulkan = true;
                }
                self.record_adapter(name);
            }
        }

        // Metal: "ggml_metal_device_init: GPU name:   Apple M3 Pro"
        if let Some(rest) = line.split("GPU name:").nth(1) {
            self.record_adapter(rest.trim());
        }
    }

    /// Resolves verified `ExecutionInfo` for an expected GPU backend
    /// (`"cuda"`, `"vulkan"`, or `"metal"`).
    pub fn resolve(
        &self,
        expected_backend: &str,
        gpu_device: Option<u32>,
        probed_adapters: &[GpuAdapter],
    ) -> ExecutionInfo {
        let index = gpu_device.unwrap_or(0) as usize;
        let adapter_name = probed_adapters
            .iter()
            .find(|adapter| adapter.index as usize == index)
            .map(|adapter| adapter.name.clone())
            .or_else(|| self.adapters_seen.get(index).cloned())
            .or_else(|| {
                (expected_backend == "metal")
                    .then(|| self.adapters_seen.first().cloned())
                    .flatten()
            });

        let default_label = || match expected_backend {
            "cuda" => format!("CUDA{index}"),
            "vulkan" => format!("Vulkan{index}"),
            "metal" => "Apple Metal".to_owned(),
            other => format!("{other}{index}"),
        };

        if expected_backend == "vulkan" && self.saw_software_vulkan {
            return ExecutionInfo::cpu(
                true,
                Some(
                    "Vulkan selected a CPU software rasterizer instead of a hardware GPU"
                        .to_owned(),
                ),
            );
        }

        if self.backend.as_deref() == Some(expected_backend) {
            return ExecutionInfo {
                backend: expected_backend.to_owned(),
                device: adapter_name
                    .or_else(|| self.device_label.clone())
                    .unwrap_or_else(default_label),
                verified: true,
                note: None,
            };
        }

        if self.saw_cpu_fallback {
            return ExecutionInfo::cpu(
                true,
                Some(format!(
                    "{} backend fell back to CPU during model load",
                    expected_backend.to_ascii_uppercase()
                )),
            );
        }

        ExecutionInfo {
            backend: expected_backend.to_owned(),
            device: adapter_name.unwrap_or_else(default_label),
            verified: false,
            note: Some("GPU execution could not be verified from native runtime logs".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frames_round_trip_and_return_none_at_clean_eof() {
        let mut buf = Vec::new();
        let pcm = encode_pcm_f32(&[0.25, -0.5, 1.0]);
        write_frame(&mut buf, br#"{"type":"hello"}"#, &pcm).unwrap();

        let mut cursor = Cursor::new(buf);
        let (header, binary) = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(header, br#"{"type":"hello"}"#);
        assert_eq!(decode_pcm_f32(&binary, 3).unwrap(), vec![0.25, -0.5, 1.0]);
        assert!(read_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn rejects_bad_magic_and_oversized_frames() {
        let mut bad = Cursor::new(b"NOPE\x00\x00\x00\x02\x00\x00\x00\x00{}".to_vec());
        assert!(read_frame(&mut bad).is_err());

        let mut huge_header = Vec::new();
        huge_header.extend_from_slice(&FRAME_MAGIC);
        huge_header.extend_from_slice(&((MAX_HEADER_BYTES as u32) + 1).to_be_bytes());
        huge_header.extend_from_slice(&0_u32.to_be_bytes());
        assert!(read_frame(&mut Cursor::new(huge_header)).is_err());

        let mut huge_binary = Vec::new();
        huge_binary.extend_from_slice(&FRAME_MAGIC);
        huge_binary.extend_from_slice(&2_u32.to_be_bytes());
        huge_binary.extend_from_slice(&((MAX_BINARY_BYTES as u32) + 1).to_be_bytes());
        assert!(read_frame(&mut Cursor::new(huge_binary)).is_err());
    }

    #[test]
    fn decode_pcm_checks_sample_count() {
        let bytes = encode_pcm_f32(&[0.1, 0.2]);
        assert!(decode_pcm_f32(&bytes, 2).is_ok());
        assert!(decode_pcm_f32(&bytes, 3).is_err());
        assert!(decode_pcm_f32(&bytes[..3], 1).is_err());
    }

    #[test]
    fn backend_evidence_verifies_cuda_vulkan_and_metal_logs() {
        let mut cuda = BackendEvidence::new();
        cuda.observe_line("ggml_cuda_init: found 1 CUDA devices:");
        cuda.observe_line("  Device 0: NVIDIA GeForce RTX 3080, compute capability 8.6, VMM: yes");
        cuda.observe_line("whisper_model_load:        CUDA0 total size =   147.37 MB");
        let exec = cuda.resolve("cuda", None, &[]);
        assert_eq!(exec.backend, "cuda");
        assert_eq!(exec.device, "NVIDIA GeForce RTX 3080");
        assert!(exec.verified);

        let mut vulkan = BackendEvidence::new();
        vulkan.observe_line("ggml_vulkan: Found 1 Vulkan devices:");
        vulkan.observe_line(
            "ggml_vulkan: 0 = AMD Radeon RX 7900 XTX (radv) | uma: 0 | fp16: 1 | bf16: 0",
        );
        vulkan.observe_line("whisper_model_load:      Vulkan0 total size =  1624.50 MB");
        let exec = vulkan.resolve("vulkan", Some(0), &[]);
        assert_eq!(exec.backend, "vulkan");
        assert_eq!(exec.device, "AMD Radeon RX 7900 XTX");
        assert!(exec.verified);

        let mut metal = BackendEvidence::new();
        metal.observe_line("ggml_metal_device_init: GPU name:   Apple M3 Pro");
        metal.observe_line("whisper_model_load: Metal_Private total size =   809.10 MB");
        let exec = metal.resolve("metal", None, &[]);
        assert_eq!(exec.backend, "metal");
        assert_eq!(exec.device, "Apple M3 Pro");
        assert!(exec.verified);
    }

    #[test]
    fn backend_evidence_rejects_software_vulkan_and_cpu_fallback() {
        let mut sw = BackendEvidence::new();
        sw.observe_line("ggml_vulkan: 0 = llvmpipe (LLVM 17.0.6, 256 bits) (llvmpipe) | uma: 1");
        sw.observe_line(
            "ggml_vulkan: Warning: Device type is CPU. This is probably not the device you want.",
        );
        sw.observe_line("whisper_model_load:      Vulkan0 total size =   147.37 MB");
        let exec = sw.resolve("vulkan", None, &[]);
        assert_eq!(exec.backend, "cpu");
        assert!(
            exec.note
                .as_deref()
                .unwrap_or_default()
                .contains("software rasterizer")
        );

        let mut fallback = BackendEvidence::new();
        fallback.observe_line("whisper_init_state: using CPU backend");
        let exec = fallback.resolve("metal", None, &[]);
        assert_eq!(exec.backend, "cpu");
        assert!(exec.note.as_deref().unwrap_or_default().contains("METAL"));
    }
}

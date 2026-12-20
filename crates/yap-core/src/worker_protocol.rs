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
}

//! Optional out-of-process GPU speech worker for Yap.
//!
//! Communicates with Yap Desktop over private parent-child stdin/stdout pipes
//! using the bounded, versioned framing protocol in `yap_core::worker_protocol`.
//! Keeps the selected Whisper model warm across dictations, verifies GPU
//! execution from native ggml/whisper backend logs, and aborts inference
//! promptly on `Cancel`.

use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use yap_core::worker_protocol::{
    GpuAdapter, PROTOCOL_VERSION, WorkerErrorCode, WorkerRequest, WorkerResponse, decode_pcm_f32,
    read_frame, write_frame,
};
use yap_core::{Acceleration, ExecutionInfo, SpeechConfig, SpeechError, SpeechProvider};

const WORKER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn runtime_version() -> &'static str {
    if cfg!(feature = "cuda") {
        "whisper-cuda-0.16"
    } else {
        "whisper-cpu-0.16"
    }
}

fn compiled_backend() -> &'static str {
    if cfg!(feature = "cuda") {
        "cuda"
    } else {
        "cpu"
    }
}

#[derive(Default)]
struct BackendEvidence {
    backend: Option<String>,
    device_label: Option<String>,
    gpu_buffer_allocated: bool,
    saw_cpu_fallback: bool,
    adapters_seen: Vec<String>,
}

static EVIDENCE: Mutex<BackendEvidence> = Mutex::new(BackendEvidence {
    backend: None,
    device_label: None,
    gpu_buffer_allocated: false,
    saw_cpu_fallback: false,
    adapters_seen: Vec::new(),
});

struct WorkerLogger {
    verbose_stderr: bool,
}

impl WorkerLogger {
    fn observe_line(line: &str) {
        let Ok(mut evidence) = EVIDENCE.lock() else {
            return;
        };
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = line.split("using ").nth(1)
            && let Some(backend_name) = rest.split(" backend").next()
        {
            let token = backend_name.trim();
            if token.starts_with("CUDA") {
                evidence.backend = Some("cuda".to_owned());
                evidence.device_label = Some(token.to_owned());
            } else if token.eq_ignore_ascii_case("CPU") {
                evidence.saw_cpu_fallback = true;
            }
        }
        // `whisper_init_from_file_with_params_no_state` loads model weights onto
        // CUDA before `create_state` runs, logging e.g.:
        //   "whisper_model_load:        CUDA0 total size =   147.37 MB"
        if let Some(before) = line.split(" total size =").next()
            && line.contains(" total size =")
            && let Some(token) = before.split_whitespace().last()
        {
            if token.starts_with("CUDA") {
                evidence.backend = Some("cuda".to_owned());
                evidence.device_label = Some(token.to_owned());
                evidence.gpu_buffer_allocated = true;
            } else if token.eq_ignore_ascii_case("CPU") {
                evidence.saw_cpu_fallback = true;
            }
        }
        if lower.contains("cuda") && lower.contains("buffer size") {
            evidence.gpu_buffer_allocated = true;
        }
        if let Some(idx) = line.find("Device ")
            && let Some(colon) = line[idx..].find(':')
        {
            let rest = line[idx + colon + 1..].trim();
            let name = rest.split(',').next().unwrap_or(rest).trim();
            if !name.is_empty() && !evidence.adapters_seen.iter().any(|seen| seen == name) {
                evidence.adapters_seen.push(name.to_owned());
            }
        }
    }
}

impl log::Log for WorkerLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let message = format!("{}", record.args());
        Self::observe_line(&message);
        if self.verbose_stderr {
            let _ = writeln!(io::stderr(), "[whisper] {message}");
        }
    }

    fn flush(&self) {}
}

fn reset_evidence() {
    if let Ok(mut evidence) = EVIDENCE.lock() {
        evidence.backend = None;
        evidence.device_label = None;
        evidence.gpu_buffer_allocated = false;
        evidence.saw_cpu_fallback = false;
    }
}

fn resolve_execution(
    provider_info: ExecutionInfo,
    gpu_device: Option<u32>,
    probed_adapters: &[GpuAdapter],
) -> ExecutionInfo {
    let Ok(evidence) = EVIDENCE.lock() else {
        return provider_info;
    };
    let index = gpu_device.unwrap_or(0) as usize;
    let adapter_name = probed_adapters
        .iter()
        .find(|adapter| adapter.index as usize == index)
        .map(|adapter| adapter.name.clone())
        .or_else(|| evidence.adapters_seen.get(index).cloned());

    if cfg!(feature = "cuda") {
        if evidence.backend.as_deref() == Some("cuda") {
            return ExecutionInfo {
                backend: "cuda".to_owned(),
                device: adapter_name
                    .or_else(|| evidence.device_label.clone())
                    .unwrap_or_else(|| format!("CUDA{index}")),
                verified: true,
                note: None,
            };
        }
        if evidence.saw_cpu_fallback {
            return ExecutionInfo::cpu(
                true,
                Some("CUDA backend fell back to CPU during model load".to_owned()),
            );
        }
        return ExecutionInfo {
            backend: "cuda".to_owned(),
            device: adapter_name.unwrap_or_else(|| format!("CUDA{index}")),
            verified: false,
            note: Some("GPU execution could not be verified from native runtime logs".to_owned()),
        };
    }

    provider_info
}

/// Probes NVIDIA adapters via `nvidia-smi` (installed with standard NVIDIA
/// display drivers, without requiring CUDA Toolkit).
fn probe_adapters() -> Vec<GpuAdapter> {
    if !cfg!(feature = "cuda") {
        return Vec::new();
    }
    let mut command = Command::new("nvidia-smi");
    command.args([
        "--query-gpu=index,name,memory.total,memory.free,driver_version",
        "--format=csv,noheader,nounits",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(output) = command.output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_nvidia_smi(&String::from_utf8_lossy(&output.stdout))
}

fn parse_nvidia_smi(stdout: &str) -> Vec<GpuAdapter> {
    let mut adapters = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 5 {
            continue;
        }
        let Ok(index) = parts[0].parse::<u32>() else {
            continue;
        };
        adapters.push(GpuAdapter {
            index,
            name: parts[1].to_owned(),
            backend: "cuda".to_owned(),
            vram_total_mb: parts[2].parse::<u64>().ok(),
            vram_free_mb: parts[3].parse::<u64>().ok(),
            driver_version: (!parts[4].is_empty()).then(|| parts[4].to_owned()),
        });
    }
    adapters
}

fn classify_error(error: &SpeechError) -> WorkerErrorCode {
    match error {
        SpeechError::Cancelled => WorkerErrorCode::Cancelled,
        SpeechError::ModelNotFound(_) => WorkerErrorCode::ModelNotFound,
        SpeechError::ModelUnavailable(_) => WorkerErrorCode::DeviceUnavailable,
        SpeechError::InvalidConfig(_) | SpeechError::InvalidAudio(_) => {
            WorkerErrorCode::InvalidRequest
        }
        SpeechError::Inference(message) => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("out of memory") || lower.contains("oom") || lower.contains("alloc") {
                WorkerErrorCode::OutOfMemory
            } else if lower.contains("cuda")
                && (lower.contains("driver") || lower.contains("no device"))
            {
                WorkerErrorCode::DeviceUnavailable
            } else {
                WorkerErrorCode::InferenceFailed
            }
        }
        SpeechError::Network(_) | SpeechError::InvalidCredentials(_) | SpeechError::Io(_) => {
            WorkerErrorCode::InferenceFailed
        }
    }
}

fn send_response(
    writer: &Mutex<BufWriter<io::Stdout>>,
    response: &WorkerResponse,
) -> io::Result<()> {
    let header = serde_json::to_vec(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut out = writer
        .lock()
        .map_err(|_| io::Error::other("stdout lock poisoned"))?;
    write_frame(&mut *out, &header, &[])
}

#[derive(Eq, PartialEq)]
struct LoadedKey {
    artifact: PathBuf,
    language: Option<String>,
    gpu_device: Option<u32>,
}

struct LoadedModel {
    key: LoadedKey,
    model_id: String,
    provider: Box<dyn SpeechProvider>,
    execution: ExecutionInfo,
}

enum WorkItem {
    Hello {
        protocol_version: u32,
    },
    LoadModel {
        request_id: u64,
        model_id: String,
        artifact: PathBuf,
        language: Option<String>,
        gpu_device: Option<u32>,
    },
    Transcribe {
        request_id: u64,
        recording_id: u64,
        samples: Vec<f32>,
        cancelled: Arc<AtomicBool>,
    },
    UnloadModel,
    Shutdown,
}

fn main() {
    let verbose = std::env::var("YAP_WORKER_LOG").is_ok_and(|value| value == "1");
    let logger = Box::leak(Box::new(WorkerLogger {
        verbose_stderr: verbose,
    }));
    let _ = log::set_logger(logger);
    log::set_max_level(log::LevelFilter::Info);
    whisper_rs::install_logging_hooks();

    let adapters = probe_adapters();
    let writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let active_cancel: Arc<Mutex<Option<(u64, Arc<AtomicBool>)>>> = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel::<WorkItem>();

    let worker_writer = Arc::clone(&writer);
    let worker_active = Arc::clone(&active_cancel);
    let worker_adapters = adapters.clone();
    let inference_thread = std::thread::spawn(move || {
        let mut loaded: Option<LoadedModel> = None;

        for item in rx {
            match item {
                WorkItem::Hello { protocol_version } => {
                    let response = if protocol_version != PROTOCOL_VERSION {
                        WorkerResponse::Error {
                            request_id: None,
                            recording_id: None,
                            code: WorkerErrorCode::ProtocolMismatch,
                            message: format!(
                                "Worker expects protocol v{PROTOCOL_VERSION}, got v{protocol_version}"
                            ),
                        }
                    } else {
                        WorkerResponse::Ready {
                            protocol_version: PROTOCOL_VERSION,
                            worker_version: WORKER_VERSION.to_owned(),
                            runtime_version: runtime_version().to_owned(),
                            backend: compiled_backend().to_owned(),
                            adapters: worker_adapters.clone(),
                        }
                    };
                    if send_response(&worker_writer, &response).is_err() {
                        break;
                    }
                }
                WorkItem::LoadModel {
                    request_id,
                    model_id,
                    artifact,
                    language,
                    gpu_device,
                } => {
                    let key = LoadedKey {
                        artifact: artifact.clone(),
                        language: language.clone(),
                        gpu_device,
                    };
                    if let Some(existing) = &loaded
                        && existing.key == key
                    {
                        let response = WorkerResponse::ModelLoaded {
                            request_id,
                            model_id: existing.model_id.clone(),
                            execution: existing.execution.clone(),
                        };
                        if send_response(&worker_writer, &response).is_err() {
                            break;
                        }
                        continue;
                    }

                    // Release previous model before allocating VRAM for the next one.
                    loaded = None;
                    if cfg!(feature = "cuda") {
                        if worker_adapters.is_empty() {
                            let response = WorkerResponse::Error {
                                request_id: Some(request_id),
                                recording_id: None,
                                code: WorkerErrorCode::DeviceUnavailable,
                                message: "No compatible NVIDIA GPU adapter was detected".to_owned(),
                            };
                            if send_response(&worker_writer, &response).is_err() {
                                break;
                            }
                            continue;
                        }
                        if let Some(dev) = gpu_device
                            && !worker_adapters.iter().any(|adapter| adapter.index == dev)
                        {
                            let response = WorkerResponse::Error {
                                request_id: Some(request_id),
                                recording_id: None,
                                code: WorkerErrorCode::DeviceUnavailable,
                                message: format!("GPU adapter #{dev} is not available"),
                            };
                            if send_response(&worker_writer, &response).is_err() {
                                break;
                            }
                            continue;
                        }
                    }

                    reset_evidence();
                    let acceleration = if cfg!(feature = "cuda") {
                        Acceleration::Gpu
                    } else {
                        Acceleration::Cpu
                    };
                    let config = SpeechConfig::local_with_acceleration(
                        artifact.clone(),
                        acceleration,
                        gpu_device,
                    );
                    let response = match yap_core::load_local_config(&config, language.as_deref()) {
                        Ok(provider) => {
                            let execution = resolve_execution(
                                provider.execution_info(),
                                gpu_device,
                                &worker_adapters,
                            );
                            loaded = Some(LoadedModel {
                                key,
                                model_id: model_id.clone(),
                                provider,
                                execution: execution.clone(),
                            });
                            WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution,
                            }
                        }
                        Err(error) => WorkerResponse::Error {
                            request_id: Some(request_id),
                            recording_id: None,
                            code: classify_error(&error),
                            message: error.to_string(),
                        },
                    };
                    if send_response(&worker_writer, &response).is_err() {
                        break;
                    }
                }
                WorkItem::Transcribe {
                    request_id,
                    recording_id,
                    samples,
                    cancelled,
                } => {
                    if cancelled.load(Ordering::Acquire) {
                        let _ = send_response(
                            &worker_writer,
                            &WorkerResponse::Cancelled {
                                request_id,
                                recording_id,
                            },
                        );
                        continue;
                    }

                    let response = match loaded.as_mut() {
                        None => WorkerResponse::Error {
                            request_id: Some(request_id),
                            recording_id: Some(recording_id),
                            code: WorkerErrorCode::InvalidRequest,
                            message: "No model is loaded in the GPU worker".to_owned(),
                        },
                        Some(model) => match model.provider.transcribe(&samples, &cancelled) {
                            Ok(transcript) => {
                                if cancelled.load(Ordering::Acquire) {
                                    WorkerResponse::Cancelled {
                                        request_id,
                                        recording_id,
                                    }
                                } else {
                                    WorkerResponse::Transcript {
                                        request_id,
                                        recording_id,
                                        text: transcript.text,
                                        model_id: transcript.model_id,
                                        execution: model.execution.clone(),
                                    }
                                }
                            }
                            Err(SpeechError::Cancelled) => WorkerResponse::Cancelled {
                                request_id,
                                recording_id,
                            },
                            Err(error) => WorkerResponse::Error {
                                request_id: Some(request_id),
                                recording_id: Some(recording_id),
                                code: classify_error(&error),
                                message: error.to_string(),
                            },
                        },
                    };
                    if let Ok(mut slot) = worker_active.lock()
                        && slot.as_ref().is_some_and(|(id, _)| *id == recording_id)
                    {
                        *slot = None;
                    }
                    if send_response(&worker_writer, &response).is_err() {
                        break;
                    }
                }
                WorkItem::UnloadModel => {
                    loaded = None;
                    if send_response(&worker_writer, &WorkerResponse::Unloaded).is_err() {
                        break;
                    }
                }
                WorkItem::Shutdown => {
                    drop(loaded.take());
                    break;
                }
            }
        }
    });

    let mut stdin = BufReader::new(io::stdin());
    while let Ok(Some((header, binary))) = read_frame(&mut stdin) {
        let request: WorkerRequest = match serde_json::from_slice(&header) {
            Ok(request) => request,
            Err(error) => {
                let _ = send_response(
                    &writer,
                    &WorkerResponse::Error {
                        request_id: None,
                        recording_id: None,
                        code: WorkerErrorCode::InvalidRequest,
                        message: format!("Invalid worker request: {error}"),
                    },
                );
                continue;
            }
        };

        match request {
            WorkerRequest::Hello { protocol_version } => {
                if tx.send(WorkItem::Hello { protocol_version }).is_err() {
                    break;
                }
            }
            WorkerRequest::LoadModel {
                request_id,
                model_id,
                artifact,
                language,
                gpu_device,
            } => {
                if tx
                    .send(WorkItem::LoadModel {
                        request_id,
                        model_id,
                        artifact: PathBuf::from(artifact),
                        language,
                        gpu_device,
                    })
                    .is_err()
                {
                    break;
                }
            }
            WorkerRequest::Transcribe {
                request_id,
                recording_id,
                sample_count,
            } => match decode_pcm_f32(&binary, sample_count) {
                Ok(samples) => {
                    let cancelled = Arc::new(AtomicBool::new(false));
                    if let Ok(mut slot) = active_cancel.lock() {
                        *slot = Some((recording_id, Arc::clone(&cancelled)));
                    }
                    if tx
                        .send(WorkItem::Transcribe {
                            request_id,
                            recording_id,
                            samples,
                            cancelled,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = send_response(
                        &writer,
                        &WorkerResponse::Error {
                            request_id: Some(request_id),
                            recording_id: Some(recording_id),
                            code: WorkerErrorCode::InvalidRequest,
                            message: error.to_string(),
                        },
                    );
                }
            },
            WorkerRequest::Cancel { recording_id } => {
                if let Ok(slot) = active_cancel.lock()
                    && let Some((active_id, flag)) = slot.as_ref()
                    && (recording_id == 0 || *active_id == recording_id)
                {
                    flag.store(true, Ordering::Release);
                }
            }
            WorkerRequest::UnloadModel => {
                if tx.send(WorkItem::UnloadModel).is_err() {
                    break;
                }
            }
            WorkerRequest::Shutdown => {
                let _ = tx.send(WorkItem::Shutdown);
                break;
            }
        }
    }

    // Cancel any in-flight work if stdin closed unexpectedly.
    if let Ok(slot) = active_cancel.lock()
        && let Some((_, flag)) = slot.as_ref()
    {
        flag.store(true, Ordering::Release);
    }
    drop(tx);
    let _ = inference_thread.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_csv_output() {
        let sample = "0, NVIDIA GeForce RTX 3080, 12288, 11400, 595.71\n1, NVIDIA RTX A2000, 6144, 6000, 595.71\n";
        let adapters = parse_nvidia_smi(sample);
        assert_eq!(adapters.len(), 2);
        assert_eq!(adapters[0].index, 0);
        assert_eq!(adapters[0].name, "NVIDIA GeForce RTX 3080");
        assert_eq!(adapters[0].vram_total_mb, Some(12288));
        assert_eq!(adapters[0].vram_free_mb, Some(11400));
        assert_eq!(adapters[0].driver_version.as_deref(), Some("595.71"));
        assert_eq!(adapters[1].index, 1);
    }

    #[test]
    fn observes_cuda_backend_and_device_evidence_from_native_logs() {
        reset_evidence();
        WorkerLogger::observe_line("ggml_cuda_init: found 1 CUDA devices:");
        WorkerLogger::observe_line(
            "  Device 0: NVIDIA GeForce RTX 3080, compute capability 8.6, VMM: yes",
        );
        WorkerLogger::observe_line("whisper_model_load:        CUDA0 total size =   147.37 MB");
        let evidence = EVIDENCE.lock().unwrap();
        assert_eq!(evidence.backend.as_deref(), Some("cuda"));
        assert_eq!(evidence.device_label.as_deref(), Some("CUDA0"));
        assert!(evidence.gpu_buffer_allocated);
        assert_eq!(
            evidence.adapters_seen.first().map(String::as_str),
            Some("NVIDIA GeForce RTX 3080")
        );
    }
}

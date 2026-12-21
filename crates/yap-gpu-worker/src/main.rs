//! Optional out-of-process GPU speech worker for Yap.
//!
//! Communicates with Yap Desktop over private parent-child stdin/stdout pipes
//! using the bounded, versioned framing protocol in `yap_core::worker_protocol`.
//! Keeps the selected Whisper model warm across dictations, verifies GPU
//! execution from native ggml/whisper backend logs, and aborts inference
//! promptly on `Cancel`.

use std::io::{self, BufReader, BufWriter, Write};
use std::path::PathBuf;
#[cfg(any(feature = "cuda", feature = "sherpa-cuda", feature = "metal"))]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

#[cfg(feature = "vulkan")]
use yap_core::worker_protocol::is_software_vulkan_device;
use yap_core::worker_protocol::{
    BackendEvidence, GpuAdapter, PROTOCOL_VERSION, WorkerErrorCode, WorkerRequest, WorkerResponse,
    decode_pcm_f32, read_frame, write_frame,
};
use yap_core::{Acceleration, ExecutionInfo, SpeechConfig, SpeechError, SpeechProvider};

const WORKER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn runtime_version() -> &'static str {
    if cfg!(feature = "cuda") {
        "whisper-cuda-0.16"
    } else if cfg!(feature = "vulkan") {
        "whisper-vulkan-0.16"
    } else if cfg!(feature = "metal") {
        "whisper-metal-0.16"
    } else if cfg!(feature = "sherpa-cuda") {
        "sherpa-cuda-2.0"
    } else {
        "whisper-cpu-0.16"
    }
}

fn compiled_backend() -> &'static str {
    if cfg!(any(feature = "cuda", feature = "sherpa-cuda")) {
        "cuda"
    } else if cfg!(feature = "vulkan") {
        "vulkan"
    } else if cfg!(feature = "metal") {
        "metal"
    } else {
        "cpu"
    }
}

/// Checks whether ONNX Runtime actually loaded its CUDA Execution Provider
/// library into this worker process (native OS-level proof that Sherpa/ORT did
/// not silently fall back to CPU-only initialization).
#[cfg(feature = "sherpa-cuda")]
fn ort_cuda_provider_loaded() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> *mut core::ffi::c_void;
        }
        let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
        let ort_cuda = wide("onnxruntime_providers_cuda.dll");
        let cublas = wide("cublas64_13.dll");
        let cudnn = wide("cudnn64_9.dll");
        unsafe {
            !GetModuleHandleW(ort_cuda.as_ptr()).is_null()
                && !GetModuleHandleW(cublas.as_ptr()).is_null()
                && !GetModuleHandleW(cudnn.as_ptr()).is_null()
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string("/proc/self/maps").is_ok_and(|maps| {
            maps.contains("libonnxruntime_providers_cuda.so") && maps.contains("libcublas.so")
        })
    }
}

fn is_gpu_compiled() -> bool {
    compiled_backend() != "cpu"
}

static EVIDENCE: Mutex<BackendEvidence> = Mutex::new(BackendEvidence::new());

struct WorkerLogger {
    verbose_stderr: bool,
}

impl WorkerLogger {
    fn observe_line(line: &str) {
        if let Ok(mut evidence) = EVIDENCE.lock() {
            evidence.observe_line(line);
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
        evidence.reset_for_load();
    }
}

fn resolve_execution(
    provider_info: ExecutionInfo,
    gpu_device: Option<u32>,
    probed_adapters: &[GpuAdapter],
) -> ExecutionInfo {
    if !is_gpu_compiled() {
        return provider_info;
    }
    #[cfg(feature = "sherpa-cuda")]
    {
        if provider_info.backend != "cuda" {
            return provider_info;
        }
        let index = gpu_device.unwrap_or(0);
        let adapter_name = probed_adapters
            .iter()
            .find(|adapter| adapter.index == index)
            .map(|adapter| adapter.name.clone())
            .unwrap_or_else(|| format!("CUDA{index}"));
        if ort_cuda_provider_loaded() {
            return ExecutionInfo {
                backend: "cuda".to_owned(),
                device: adapter_name,
                verified: true,
                note: None,
            };
        }
        return ExecutionInfo {
            backend: "cuda".to_owned(),
            device: adapter_name,
            verified: false,
            note: Some(
                "ONNX Runtime CUDA provider libraries were not loaded into the worker".to_owned(),
            ),
        };
    }
    #[cfg(not(feature = "sherpa-cuda"))]
    {
        let Ok(evidence) = EVIDENCE.lock() else {
            return provider_info;
        };
        evidence.resolve(compiled_backend(), gpu_device, probed_adapters)
    }
}

/// Probes hardware GPU adapters for the compiled backend without requiring
/// developer toolkits.
fn probe_adapters() -> Vec<GpuAdapter> {
    #[cfg(any(feature = "cuda", feature = "sherpa-cuda"))]
    {
        return probe_cuda_adapters();
    }
    #[cfg(all(
        feature = "vulkan",
        not(feature = "cuda"),
        not(feature = "sherpa-cuda")
    ))]
    {
        return probe_vulkan_adapters();
    }
    #[cfg(all(
        feature = "metal",
        not(feature = "cuda"),
        not(feature = "sherpa-cuda"),
        not(feature = "vulkan")
    ))]
    {
        return probe_metal_adapters();
    }
    #[allow(unreachable_code)]
    Vec::new()
}

#[cfg(any(feature = "cuda", feature = "sherpa-cuda"))]
fn probe_cuda_adapters() -> Vec<GpuAdapter> {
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

#[cfg(feature = "vulkan")]
fn probe_vulkan_adapters() -> Vec<GpuAdapter> {
    let devices = whisper_rs::vulkan::list_devices();
    let mut adapters = Vec::new();
    for dev in devices {
        if dev.id < 0 || is_software_vulkan_device(&dev.name) {
            continue;
        }
        adapters.push(GpuAdapter {
            index: dev.id as u32,
            name: dev.name.trim().to_owned(),
            backend: "vulkan".to_owned(),
            vram_total_mb: (dev.vram.total > 0).then_some((dev.vram.total / (1024 * 1024)) as u64),
            vram_free_mb: (dev.vram.free > 0).then_some((dev.vram.free / (1024 * 1024)) as u64),
            driver_version: None,
        });
    }
    adapters
}

#[cfg(all(feature = "metal", not(feature = "cuda"), not(feature = "vulkan")))]
fn probe_metal_adapters() -> Vec<GpuAdapter> {
    let name = Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Apple Metal".to_owned());
    vec![GpuAdapter {
        index: 0,
        name,
        backend: "metal".to_owned(),
        vram_total_mb: None,
        vram_free_mb: None,
        driver_version: None,
    }]
}

#[cfg(any(test, feature = "cuda", feature = "sherpa-cuda"))]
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
            } else if (lower.contains("cuda")
                || lower.contains("vulkan")
                || lower.contains("metal"))
                && (lower.contains("driver")
                    || lower.contains("no device")
                    || lower.contains("not found")
                    || lower.contains("unavailable"))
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
    // Debug level is needed so ggml_vulkan's device enumeration and CPU-device
    // warnings reach `BackendEvidence::observe_line`.
    log::set_max_level(log::LevelFilter::Debug);
    #[cfg(feature = "whisper")]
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
                    if is_gpu_compiled() {
                        if worker_adapters.is_empty() {
                            let response = WorkerResponse::Error {
                                request_id: Some(request_id),
                                recording_id: None,
                                code: WorkerErrorCode::DeviceUnavailable,
                                message: format!(
                                    "No compatible {} GPU adapter was detected",
                                    compiled_backend().to_ascii_uppercase()
                                ),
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
                    let acceleration = if is_gpu_compiled() {
                        Acceleration::Gpu
                    } else {
                        Acceleration::Cpu
                    };
                    let selected_device = if is_gpu_compiled() {
                        gpu_device.or_else(|| worker_adapters.first().map(|a| a.index))
                    } else {
                        None
                    };
                    let config = SpeechConfig::local_with_acceleration(
                        artifact.clone(),
                        acceleration,
                        selected_device,
                    );
                    let response = match yap_core::load_local_config(&config, language.as_deref()) {
                        Ok(provider) => {
                            let execution = resolve_execution(
                                provider.execution_info(),
                                selected_device,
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

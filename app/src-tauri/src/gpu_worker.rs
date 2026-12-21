//! Optional out-of-process GPU worker supervision, bounded pipe IPC client,
//! backend status tracking, and safe local CPU fallback.
//!
//! Keeping GPU execution in a separate worker process keeps the main desktop
//! binary free of mandatory CUDA dependencies and guarantees that Yap starts
//! and dictates on CPU even when the worker is absent, incompatible, or removed.

use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use yap_core::worker_protocol::{
    GpuAdapter, PROTOCOL_VERSION, WorkerErrorCode, WorkerRequest, WorkerResponse, encode_pcm_f32,
    read_frame, write_frame,
};
use yap_core::{
    Acceleration, ExecutionInfo, LocalEngine, Result as CoreResult, SpeechConfig, SpeechError,
    SpeechProvider, Transcript,
};

#[cfg(windows)]
pub const WORKER_EXE: &str = "yap-gpu-worker.exe";
#[cfg(not(windows))]
pub const WORKER_EXE: &str = "yap-gpu-worker";

pub const WORKER_RUNTIME_SUBDIR: &str = "whisper-cuda";
pub const WORKER_PATH_ENV: &str = "YAP_GPU_WORKER_PATH";

/// Locates an optional verified Whisper GPU worker binary without failing if
/// absent or damaged. Uses `YAP_GPU_WORKER_PATH` for local development or
/// checks managed installations (`whisper-cuda`, then `whisper-vulkan`) under
/// `<app_data_dir>/runtimes/`.
pub fn find_worker_binary(app_data_dir: &Path) -> Option<PathBuf> {
    crate::gpu_runtime::resolve_any_verified_worker_binary(app_data_dir)
}

/// Locates an optional verified Sherpa ONNX CUDA worker binary without failing
/// if absent or damaged (`YAP_SHERPA_GPU_WORKER_PATH` or
/// `<app_data_dir>/runtimes/sherpa-cuda/`).
pub fn find_sherpa_worker_binary(app_data_dir: &Path) -> Option<PathBuf> {
    crate::gpu_runtime::resolve_verified_sherpa_worker_binary(app_data_dir)
}

/// User-visible distinction between requested acceleration and actual execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccelerationStatus {
    pub requested: Acceleration,
    pub active_backend: String,
    pub active_device: String,
    pub verified: bool,
    pub worker_installed: bool,
    pub adapters: Vec<GpuAdapter>,
    pub runtime_version: Option<String>,
    pub fallback_reason: Option<String>,
}

impl AccelerationStatus {
    pub fn cpu(
        requested: Acceleration,
        worker_installed: bool,
        fallback_reason: Option<String>,
    ) -> Self {
        Self {
            requested,
            active_backend: "cpu".to_owned(),
            active_device: "CPU".to_owned(),
            verified: true,
            worker_installed,
            adapters: Vec::new(),
            runtime_version: Some("cpu".to_owned()),
            fallback_reason,
        }
    }
}

/// Cache key identifying a loaded local provider by model, language, backend,
/// adapter and runtime version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EngineCacheKey {
    pub speech: SpeechConfig,
    pub language: Option<String>,
    pub backend: String,
    pub adapter: String,
    pub runtime_version: String,
}

impl EngineCacheKey {
    pub fn new(
        speech: SpeechConfig,
        language: Option<String>,
        execution: &ExecutionInfo,
        runtime_version: impl Into<String>,
    ) -> Self {
        Self {
            speech,
            language,
            backend: execution.backend.clone(),
            adapter: execution.device.clone(),
            runtime_version: runtime_version.into(),
        }
    }
}

/// Handle to a spawned child process (or fake in-process worker in tests).
pub trait ProcessGuard: Send {
    fn exit_reason(&mut self) -> Option<String>;
    fn kill(&mut self);
}

pub struct SpawnedProcess {
    pub stdin: Box<dyn Write + Send>,
    pub stdout: Box<dyn Read + Send>,
    pub guard: Box<dyn ProcessGuard>,
}

pub type Spawner = Arc<dyn Fn(&Path, &Path) -> Result<SpawnedProcess, String> + Send + Sync>;

pub type BinaryResolver = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

pub type CpuLoader =
    Arc<dyn Fn(&SpeechConfig, Option<&str>) -> CoreResult<Box<dyn SpeechProvider>> + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct WorkerConfig {
    pub hello_timeout: Duration,
    pub load_timeout: Duration,
    pub transcribe_timeout: Duration,
    pub cancel_grace: Duration,
    pub idle_timeout: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            hello_timeout: Duration::from_secs(15),
            load_timeout: Duration::from_secs(60),
            transcribe_timeout: Duration::from_secs(120),
            cancel_grace: Duration::from_millis(500),
            idle_timeout: Duration::from_secs(300),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerHandshake {
    pub worker_version: String,
    pub runtime_version: String,
    pub backend: String,
    pub adapters: Vec<GpuAdapter>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerCallError {
    NotInstalled,
    Cancelled,
    Timeout(String),
    Crashed(String),
    Protocol(String),
    Worker {
        code: WorkerErrorCode,
        message: String,
    },
}

impl WorkerCallError {
    pub fn allows_cpu_fallback(&self) -> bool {
        match self {
            Self::NotInstalled | Self::Timeout(_) | Self::Crashed(_) | Self::Protocol(_) => true,
            Self::Cancelled => false,
            Self::Worker { code, .. } => code.allows_cpu_fallback(),
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NotInstalled => "GPU worker runtime is not installed".to_owned(),
            Self::Cancelled => "Cancelled".to_owned(),
            Self::Timeout(message)
            | Self::Crashed(message)
            | Self::Protocol(message)
            | Self::Worker { message, .. } => message.clone(),
        }
    }
}

struct RunningWorker {
    stdin: Arc<Mutex<BufWriter<Box<dyn Write + Send>>>>,
    responses: mpsc::Receiver<Result<WorkerResponse, String>>,
    guard: Box<dyn ProcessGuard>,
    handshake: WorkerHandshake,
    last_used: Instant,
    busy: bool,
}

impl RunningWorker {
    fn send(&self, request: &WorkerRequest, binary: &[u8]) -> Result<(), WorkerCallError> {
        let header = serde_json::to_vec(request)
            .map_err(|error| WorkerCallError::Protocol(error.to_string()))?;
        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| WorkerCallError::Crashed("Worker pipe lock poisoned".to_owned()))?;
        write_frame(&mut *stdin, &header, binary)
            .map_err(|error| WorkerCallError::Crashed(format!("Worker pipe closed: {error}")))
    }

    fn kill_and_reason(&mut self, default: &str) -> String {
        let reason = self.guard.exit_reason();
        self.guard.kill();
        reason.unwrap_or_else(|| default.to_owned())
    }
}

impl Drop for RunningWorker {
    fn drop(&mut self) {
        let _ = self.send(&WorkerRequest::Shutdown, &[]);
        self.guard.kill();
    }
}

/// Owns the optional GPU worker lifecycle: discovery, startup handshake, warm
/// reuse across dictations, cancellation, idle shutdown, and status reporting.
pub struct WorkerManager {
    resolve_binary: BinaryResolver,
    spawner: Spawner,
    config: WorkerConfig,
    worker: Mutex<Option<RunningWorker>>,
    status: Mutex<AccelerationStatus>,
    next_request_id: AtomicU64,
    next_recording_id: AtomicU64,
}

impl WorkerManager {
    pub fn new(resolve_binary: BinaryResolver, spawner: Spawner, config: WorkerConfig) -> Self {
        let installed = resolve_binary().is_some();
        Self {
            resolve_binary,
            spawner,
            config,
            worker: Mutex::new(None),
            status: Mutex::new(AccelerationStatus::cpu(Acceleration::Cpu, installed, None)),
            next_request_id: AtomicU64::new(1),
            next_recording_id: AtomicU64::new(1),
        }
    }

    pub fn worker_installed(&self) -> bool {
        (self.resolve_binary)().is_some()
    }

    pub fn status(&self) -> AccelerationStatus {
        let installed = self.worker_installed();
        let mut current = self
            .status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_else(|_| AccelerationStatus::cpu(Acceleration::Cpu, installed, None));
        current.worker_installed = installed;
        current
    }

    pub fn set_status(&self, status: AccelerationStatus) {
        if let Ok(mut slot) = self.status.lock() {
            *slot = status;
        }
    }

    pub fn next_recording_id(&self) -> u64 {
        self.next_recording_id.fetch_add(1, Ordering::Relaxed)
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    fn spawn_and_handshake(&self) -> Result<RunningWorker, WorkerCallError> {
        let binary = (self.resolve_binary)().ok_or(WorkerCallError::NotInstalled)?;
        let runtime_dir = binary
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let spawned = (self.spawner)(&binary, &runtime_dir).map_err(WorkerCallError::Crashed)?;
        let stdin = Arc::new(Mutex::new(BufWriter::new(spawned.stdin)));
        let (tx, rx) = mpsc::channel();
        let mut reader = BufReader::new(spawned.stdout);
        std::thread::spawn(move || {
            loop {
                match read_frame(&mut reader) {
                    Ok(Some((header, _binary))) => {
                        let parsed = serde_json::from_slice::<WorkerResponse>(&header)
                            .map_err(|error| format!("Invalid worker response: {error}"));
                        if tx.send(parsed).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = tx.send(Err(format!("Worker pipe read failed: {error}")));
                        break;
                    }
                }
            }
        });

        let mut running = RunningWorker {
            stdin,
            responses: rx,
            guard: spawned.guard,
            handshake: WorkerHandshake {
                worker_version: String::new(),
                runtime_version: String::new(),
                backend: String::new(),
                adapters: Vec::new(),
            },
            last_used: Instant::now(),
            busy: false,
        };

        running.send(
            &WorkerRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            &[],
        )?;

        let started = Instant::now();
        loop {
            let remaining = self.config.hello_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let reason = running.kill_and_reason("GPU worker timed out during startup");
                return Err(WorkerCallError::Timeout(reason));
            }
            match running
                .responses
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(Ok(WorkerResponse::Ready {
                    protocol_version,
                    worker_version,
                    runtime_version,
                    backend,
                    adapters,
                })) => {
                    if protocol_version != PROTOCOL_VERSION {
                        running.guard.kill();
                        return Err(WorkerCallError::Protocol(format!(
                            "Unsupported worker protocol v{protocol_version}"
                        )));
                    }
                    running.handshake = WorkerHandshake {
                        worker_version,
                        runtime_version,
                        backend,
                        adapters,
                    };
                    running.last_used = Instant::now();
                    return Ok(running);
                }
                Ok(Ok(WorkerResponse::Error { code, message, .. })) => {
                    running.guard.kill();
                    return Err(WorkerCallError::Worker { code, message });
                }
                Ok(Ok(_other)) => {
                    running.guard.kill();
                    return Err(WorkerCallError::Protocol(
                        "Unexpected worker response during handshake".to_owned(),
                    ));
                }
                Ok(Err(message)) => {
                    let reason = running.kill_and_reason(&message);
                    return Err(WorkerCallError::Crashed(reason));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = running.kill_and_reason("GPU worker exited during startup");
                    return Err(WorkerCallError::Crashed(reason));
                }
            }
        }
    }

    /// Probes the installed worker without loading any model weights.
    pub fn probe(&self) -> Result<WorkerHandshake, WorkerCallError> {
        let mut slot = self
            .worker
            .lock()
            .map_err(|_| WorkerCallError::Crashed("Worker lock poisoned".to_owned()))?;
        if let Some(running) = slot.as_ref() {
            return Ok(running.handshake.clone());
        }
        let running = self.spawn_and_handshake()?;
        let handshake = running.handshake.clone();
        *slot = Some(running);
        Ok(handshake)
    }

    /// Loads (or reuses) a Whisper model in the worker process.
    pub fn load_model(
        &self,
        model_id: &str,
        artifact: &Path,
        language: Option<&str>,
        gpu_device: Option<u32>,
        cancelled: &AtomicBool,
    ) -> Result<(ExecutionInfo, WorkerHandshake), WorkerCallError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerCallError::Cancelled);
        }
        let mut slot = self
            .worker
            .lock()
            .map_err(|_| WorkerCallError::Crashed("Worker lock poisoned".to_owned()))?;
        if slot.is_none() {
            *slot = Some(self.spawn_and_handshake()?);
        }
        let request_id = self.next_request_id();
        let running = slot.as_mut().unwrap();
        running.busy = true;
        let send_result = running.send(
            &WorkerRequest::LoadModel {
                request_id,
                model_id: model_id.to_owned(),
                artifact: artifact.to_string_lossy().into_owned(),
                language: language.map(str::to_owned),
                gpu_device,
            },
            &[],
        );
        if let Err(error) = send_result {
            *slot = None;
            return Err(error);
        }

        let started = Instant::now();
        loop {
            if cancelled.load(Ordering::Acquire) {
                // Kill worker if cancelled mid-load so we do not block waiting on weight loading.
                *slot = None;
                return Err(WorkerCallError::Cancelled);
            }
            let remaining = self.config.load_timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let reason = running.kill_and_reason("GPU worker timed out while loading model");
                *slot = None;
                return Err(WorkerCallError::Timeout(reason));
            }
            match running
                .responses
                .recv_timeout(remaining.min(Duration::from_millis(25)))
            {
                Ok(Ok(WorkerResponse::ModelLoaded {
                    request_id: resp_id,
                    execution,
                    ..
                })) => {
                    if resp_id != request_id {
                        continue;
                    }
                    running.busy = false;
                    running.last_used = Instant::now();
                    let handshake = running.handshake.clone();
                    return Ok((execution, handshake));
                }
                Ok(Ok(WorkerResponse::Error {
                    request_id: resp_id,
                    code,
                    message,
                    ..
                })) => {
                    if resp_id.is_some() && resp_id != Some(request_id) {
                        continue;
                    }
                    running.busy = false;
                    running.last_used = Instant::now();
                    if matches!(
                        code,
                        WorkerErrorCode::DeviceUnavailable | WorkerErrorCode::OutOfMemory
                    ) {
                        *slot = None;
                    }
                    return Err(WorkerCallError::Worker { code, message });
                }
                Ok(Ok(_stale)) => continue,
                Ok(Err(message)) => {
                    let reason = running.kill_and_reason(&message);
                    *slot = None;
                    return Err(WorkerCallError::Crashed(reason));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = running.kill_and_reason("GPU worker stopped while loading model");
                    *slot = None;
                    return Err(WorkerCallError::Crashed(reason));
                }
            }
        }
    }

    /// Runs one transcription request on the loaded worker model with bounded
    /// timeout, unique recording ID validation, and cooperative cancellation.
    pub fn transcribe(
        &self,
        recording_id: u64,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
    ) -> Result<(Transcript, ExecutionInfo), WorkerCallError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(WorkerCallError::Cancelled);
        }
        let mut slot = self
            .worker
            .lock()
            .map_err(|_| WorkerCallError::Crashed("Worker lock poisoned".to_owned()))?;
        let Some(running) = slot.as_mut() else {
            return Err(WorkerCallError::Crashed(
                "GPU worker is not running".to_owned(),
            ));
        };

        let request_id = self.next_request_id();
        let pcm = encode_pcm_f32(samples_16k_mono);
        running.busy = true;
        if let Err(error) = running.send(
            &WorkerRequest::Transcribe {
                request_id,
                recording_id,
                sample_count: samples_16k_mono.len(),
            },
            &pcm,
        ) {
            *slot = None;
            return Err(error);
        }

        let started = Instant::now();
        let mut cancel_sent_at: Option<Instant> = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                match cancel_sent_at {
                    None => {
                        let _ = running.send(&WorkerRequest::Cancel { recording_id }, &[]);
                        cancel_sent_at = Some(Instant::now());
                    }
                    Some(at) if at.elapsed() >= self.config.cancel_grace => {
                        // Hung or slow-to-abort worker: kill immediately so Cancel never blocks.
                        *slot = None;
                        return Err(WorkerCallError::Cancelled);
                    }
                    Some(_) => {}
                }
            }

            let remaining = self
                .config
                .transcribe_timeout
                .saturating_sub(started.elapsed());
            if remaining.is_zero() {
                let reason = running.kill_and_reason("GPU worker timed out during transcription");
                *slot = None;
                return Err(WorkerCallError::Timeout(reason));
            }

            match running
                .responses
                .recv_timeout(remaining.min(Duration::from_millis(25)))
            {
                Ok(Ok(WorkerResponse::Transcript {
                    request_id: resp_id,
                    recording_id: resp_rec_id,
                    text,
                    model_id,
                    execution,
                })) => {
                    // Drop late or duplicate results from a different request or recording.
                    if resp_id != request_id || resp_rec_id != recording_id {
                        continue;
                    }
                    running.busy = false;
                    running.last_used = Instant::now();
                    if cancelled.load(Ordering::Acquire) {
                        return Err(WorkerCallError::Cancelled);
                    }
                    return Ok((Transcript { text, model_id }, execution));
                }
                Ok(Ok(WorkerResponse::Cancelled {
                    request_id: resp_id,
                    recording_id: resp_rec_id,
                })) => {
                    if resp_id != request_id || resp_rec_id != recording_id {
                        continue;
                    }
                    running.busy = false;
                    running.last_used = Instant::now();
                    return Err(WorkerCallError::Cancelled);
                }
                Ok(Ok(WorkerResponse::Error {
                    request_id: resp_id,
                    recording_id: resp_rec_id,
                    code,
                    message,
                })) => {
                    if (resp_id.is_some() && resp_id != Some(request_id))
                        || (resp_rec_id.is_some() && resp_rec_id != Some(recording_id))
                    {
                        continue;
                    }
                    running.busy = false;
                    running.last_used = Instant::now();
                    if cancelled.load(Ordering::Acquire) || code == WorkerErrorCode::Cancelled {
                        return Err(WorkerCallError::Cancelled);
                    }
                    if code.allows_cpu_fallback() {
                        *slot = None;
                    }
                    return Err(WorkerCallError::Worker { code, message });
                }
                Ok(Ok(_stale)) => continue,
                Ok(Err(message)) => {
                    let reason = running.kill_and_reason(&message);
                    *slot = None;
                    return if cancelled.load(Ordering::Acquire) {
                        Err(WorkerCallError::Cancelled)
                    } else {
                        Err(WorkerCallError::Crashed(reason))
                    };
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let reason = running.kill_and_reason("GPU worker crashed during transcription");
                    *slot = None;
                    return if cancelled.load(Ordering::Acquire) {
                        Err(WorkerCallError::Cancelled)
                    } else {
                        Err(WorkerCallError::Crashed(reason))
                    };
                }
            }
        }
    }

    /// Unloads any model held by the worker to free GPU memory.
    pub fn unload_model(&self) {
        if let Ok(mut slot) = self.worker.lock()
            && let Some(running) = slot.as_mut()
            && !running.busy
        {
            if running.send(&WorkerRequest::UnloadModel, &[]).is_ok() {
                let _ = running.responses.recv_timeout(Duration::from_secs(2));
                running.last_used = Instant::now();
            } else {
                *slot = None;
            }
        }
    }

    /// Shuts down and kills the worker process, releasing all GPU resources.
    pub fn stop(&self) {
        if let Ok(mut slot) = self.worker.lock() {
            *slot = None;
        }
    }

    /// Stops an idle worker once `idle_timeout` has elapsed since last use.
    pub fn reap_if_idle(&self) -> bool {
        let Ok(mut slot) = self.worker.lock() else {
            return false;
        };
        let expired = slot.as_ref().is_some_and(|running| {
            !running.busy && running.last_used.elapsed() >= self.config.idle_timeout
        });
        if expired {
            *slot = None;
            return true;
        }
        false
    }

    /// Returns whether a worker process is currently alive.
    pub fn is_running(&self) -> bool {
        self.worker.lock().is_ok_and(|slot| slot.is_some())
    }
}

/// `SpeechProvider` backed by the optional GPU worker, with a single local CPU
/// fallback on device errors or worker crashes when the request is uncancelled.
pub struct WorkerSpeechProvider {
    manager: Arc<WorkerManager>,
    model_id: String,
    artifact: PathBuf,
    language: Option<String>,
    requested: Acceleration,
    gpu_device: Option<u32>,
    execution: ExecutionInfo,
    adapters: Vec<GpuAdapter>,
    runtime_version: String,
    cpu_loader: CpuLoader,
    /// When a previous dictation fell back to CPU after a worker failure, keep
    /// the local CPU provider warm for subsequent dictations until settings change.
    fallback_cpu: Option<Box<dyn SpeechProvider>>,
}

impl WorkerSpeechProvider {
    /// Attempts to open a Whisper or GPU-capable Sherpa model through its GPU
    /// worker according to the requested acceleration mode (`Auto` or `Gpu`).
    pub fn load(
        manager: Arc<WorkerManager>,
        config: &SpeechConfig,
        language: Option<&str>,
        cpu_loader: CpuLoader,
        cancelled: &AtomicBool,
    ) -> CoreResult<(Box<dyn SpeechProvider>, EngineCacheKey)> {
        let SpeechConfig::Local {
            engine: engine @ (LocalEngine::Whisper | LocalEngine::SherpaOffline),
            model_id,
            artifact,
            acceleration,
            gpu_device,
        } = config
        else {
            return Err(SpeechError::InvalidConfig(
                "GPU worker only supports offline Whisper and Sherpa models".to_owned(),
            ));
        };

        let installed = manager.worker_installed();
        let cpu_config =
            SpeechConfig::local_with_acceleration(artifact.clone(), Acceleration::Cpu, None);

        if *acceleration == Acceleration::Cpu {
            manager.stop();
            let provider = cpu_loader(&cpu_config, language)?;
            let exec = provider.execution_info();
            manager.set_status(AccelerationStatus::cpu(Acceleration::Cpu, installed, None));
            let key =
                EngineCacheKey::new(config.clone(), language.map(str::to_owned), &exec, "cpu");
            return Ok((provider, key));
        }

        let artifact_present = match engine {
            LocalEngine::Whisper => artifact.is_file(),
            LocalEngine::SherpaOffline => artifact.is_dir(),
            LocalEngine::SherpaStreaming | LocalEngine::LlamaServer => false,
        };
        if !artifact_present {
            return Err(SpeechError::ModelNotFound(
                "Select an installed on-device model".to_owned(),
            ));
        }

        match manager.load_model(model_id, artifact, language, *gpu_device, cancelled) {
            Ok((execution, handshake)) => {
                // In Automatic mode, require verified GPU execution with a detected adapter.
                if *acceleration == Acceleration::Auto
                    && (!execution.verified || execution.backend == "cpu")
                {
                    let reason = execution.note.clone().unwrap_or_else(|| {
                        "GPU acceleration could not be verified; using CPU".to_owned()
                    });
                    manager.unload_model();
                    let provider = cpu_loader(&cpu_config, language)?;
                    let cpu_exec = ExecutionInfo::cpu(true, Some(reason.clone()));
                    manager.set_status(AccelerationStatus {
                        requested: *acceleration,
                        active_backend: "cpu".to_owned(),
                        active_device: "CPU".to_owned(),
                        verified: true,
                        worker_installed: installed,
                        adapters: handshake.adapters,
                        runtime_version: Some("cpu".to_owned()),
                        fallback_reason: Some(reason),
                    });
                    let key = EngineCacheKey::new(
                        config.clone(),
                        language.map(str::to_owned),
                        &cpu_exec,
                        "cpu",
                    );
                    return Ok((provider, key));
                }

                let runtime_version = handshake.runtime_version.clone();
                let status = AccelerationStatus {
                    requested: *acceleration,
                    active_backend: execution.backend.clone(),
                    active_device: execution.device.clone(),
                    verified: execution.verified,
                    worker_installed: installed,
                    adapters: handshake.adapters.clone(),
                    runtime_version: Some(runtime_version.clone()),
                    fallback_reason: execution.note.clone(),
                };
                manager.set_status(status);
                let key = EngineCacheKey::new(
                    config.clone(),
                    language.map(str::to_owned),
                    &execution,
                    runtime_version.clone(),
                );
                let provider = Self {
                    manager,
                    model_id: model_id.clone(),
                    artifact: artifact.clone(),
                    language: language.map(str::to_owned),
                    requested: *acceleration,
                    gpu_device: *gpu_device,
                    execution,
                    adapters: handshake.adapters,
                    runtime_version,
                    cpu_loader,
                    fallback_cpu: None,
                };
                Ok((Box::new(provider), key))
            }
            Err(WorkerCallError::Cancelled) => Err(SpeechError::Cancelled),
            Err(error) if error.allows_cpu_fallback() => {
                if cancelled.load(Ordering::Acquire) {
                    return Err(SpeechError::Cancelled);
                }
                let reason = error.message();
                let provider = cpu_loader(&cpu_config, language)?;
                let cpu_exec = ExecutionInfo::cpu(true, Some(reason.clone()));
                manager.set_status(AccelerationStatus::cpu(
                    *acceleration,
                    installed,
                    Some(reason),
                ));
                let key = EngineCacheKey::new(
                    config.clone(),
                    language.map(str::to_owned),
                    &cpu_exec,
                    "cpu",
                );
                Ok((provider, key))
            }
            Err(error) => Err(SpeechError::Inference(error.message())),
        }
    }

    fn retry_once_on_cpu(
        &mut self,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
        reason: String,
    ) -> CoreResult<Transcript> {
        if cancelled.load(Ordering::Acquire) {
            return Err(SpeechError::Cancelled);
        }
        self.manager.stop();
        let cpu_config =
            SpeechConfig::local_with_acceleration(self.artifact.clone(), Acceleration::Cpu, None);
        let mut cpu = (self.cpu_loader)(&cpu_config, self.language.as_deref())?;
        if cancelled.load(Ordering::Acquire) {
            return Err(SpeechError::Cancelled);
        }
        let transcript = cpu.transcribe(samples_16k_mono, cancelled)?;
        self.execution = ExecutionInfo::cpu(true, Some(reason.clone()));
        self.manager.set_status(AccelerationStatus {
            requested: self.requested,
            active_backend: "cpu".to_owned(),
            active_device: "CPU".to_owned(),
            verified: true,
            worker_installed: self.manager.worker_installed(),
            adapters: self.adapters.clone(),
            runtime_version: Some("cpu".to_owned()),
            fallback_reason: Some(reason),
        });
        self.fallback_cpu = Some(cpu);
        Ok(transcript)
    }
}

impl SpeechProvider for WorkerSpeechProvider {
    fn transcribe(
        &mut self,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
    ) -> CoreResult<Transcript> {
        if cancelled.load(Ordering::Acquire) {
            return Err(SpeechError::Cancelled);
        }
        if let Some(cpu) = self.fallback_cpu.as_mut() {
            return cpu.transcribe(samples_16k_mono, cancelled);
        }

        // If the worker was reaped while idle between dictations, transparently reload it.
        if !self.manager.is_running() {
            match self.manager.load_model(
                &self.model_id,
                &self.artifact,
                self.language.as_deref(),
                self.gpu_device,
                cancelled,
            ) {
                Ok((execution, handshake)) => {
                    self.execution = execution.clone();
                    self.adapters = handshake.adapters.clone();
                    self.runtime_version = handshake.runtime_version.clone();
                    self.manager.set_status(AccelerationStatus {
                        requested: self.requested,
                        active_backend: execution.backend,
                        active_device: execution.device,
                        verified: execution.verified,
                        worker_installed: self.manager.worker_installed(),
                        adapters: handshake.adapters,
                        runtime_version: Some(handshake.runtime_version),
                        fallback_reason: execution.note,
                    });
                }
                Err(WorkerCallError::Cancelled) => return Err(SpeechError::Cancelled),
                Err(error) if error.allows_cpu_fallback() => {
                    return self.retry_once_on_cpu(samples_16k_mono, cancelled, error.message());
                }
                Err(error) => return Err(SpeechError::Inference(error.message())),
            }
        }

        let recording_id = self.manager.next_recording_id();
        match self
            .manager
            .transcribe(recording_id, samples_16k_mono, cancelled)
        {
            Ok((transcript, execution)) => {
                self.execution = execution;
                Ok(transcript)
            }
            Err(WorkerCallError::Cancelled) => Err(SpeechError::Cancelled),
            Err(error) if error.allows_cpu_fallback() => {
                self.retry_once_on_cpu(samples_16k_mono, cancelled, error.message())
            }
            Err(error) => Err(SpeechError::Inference(error.message())),
        }
    }

    fn execution_info(&self) -> ExecutionInfo {
        self.execution.clone()
    }
}

struct CachedEngine {
    key: EngineCacheKey,
    engine: Box<dyn SpeechProvider>,
    last_used: Instant,
}

/// Thread-safe cache for a single loaded local engine keyed by resolved model,
/// language, backend, adapter, and runtime version, with generation tracking to
/// discard stale background preloads after settings changes.
pub struct LocalEngineCache {
    slot: Mutex<Option<CachedEngine>>,
    generation: AtomicU64,
}

impl Default for LocalEngineCache {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalEngineCache {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            generation: AtomicU64::new(1),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Bumps the generation counter so any in-flight preload for older settings
    /// will be discarded instead of populating the cache.
    pub fn invalidate(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Takes the cached provider if its `speech` and `language` (and optional
    /// expected runtime version) match, otherwise drops any stale entry and
    /// invokes `load` while holding the cache lock so concurrent callers do not
    /// load the same model twice.
    pub fn take_or_load<F>(
        &self,
        speech: &SpeechConfig,
        language: &Option<String>,
        expected_runtime: Option<&str>,
        load: F,
    ) -> Result<(EngineCacheKey, Box<dyn SpeechProvider>), String>
    where
        F: FnOnce() -> Result<(EngineCacheKey, Box<dyn SpeechProvider>), String>,
    {
        let mut cache = self.slot.lock().map_err(|error| error.to_string())?;
        match cache.take() {
            Some(entry)
                if &entry.key.speech == speech
                    && &entry.key.language == language
                    && expected_runtime.is_none_or(|rt| entry.key.runtime_version == rt) =>
            {
                Ok((entry.key, entry.engine))
            }
            other => {
                // Free the previous model before loading another one.
                drop(other);
                load()
            }
        }
    }

    /// Preloads a model in place while holding the cache lock so a concurrent
    /// dictation waits for the preload and reuses the loaded model instead of
    /// loading a second copy. Discards the result if `generation` is stale.
    pub fn preload<F>(
        &self,
        generation: u64,
        speech: &SpeechConfig,
        language: &Option<String>,
        expected_runtime: Option<&str>,
        load: F,
    ) -> Result<bool, String>
    where
        F: FnOnce() -> Result<(EngineCacheKey, Box<dyn SpeechProvider>), String>,
    {
        if self.generation.load(Ordering::Acquire) != generation {
            return Ok(false);
        }
        let mut cache = self.slot.lock().map_err(|error| error.to_string())?;
        if self.generation.load(Ordering::Acquire) != generation {
            return Ok(false);
        }
        if let Some(entry) = cache.as_ref()
            && &entry.key.speech == speech
            && &entry.key.language == language
            && expected_runtime.is_none_or(|rt| entry.key.runtime_version == rt)
        {
            return Ok(true);
        }
        // Free any previous model before loading the next one.
        *cache = None;
        let (key, engine) = load()?;
        if self.generation.load(Ordering::Acquire) != generation {
            drop(engine);
            return Ok(false);
        }
        *cache = Some(CachedEngine {
            key,
            engine,
            last_used: Instant::now(),
        });
        Ok(true)
    }

    /// Stores a loaded engine only if `generation` is still current.
    /// Returns `true` if kept, `false` if discarded as stale.
    pub fn keep_if_current(
        &self,
        generation: u64,
        key: EngineCacheKey,
        engine: Box<dyn SpeechProvider>,
    ) -> bool {
        if self.generation.load(Ordering::Acquire) != generation {
            return false;
        }
        if let Ok(mut cache) = self.slot.lock() {
            if self.generation.load(Ordering::Acquire) != generation {
                return false;
            }
            *cache = Some(CachedEngine {
                key,
                engine,
                last_used: Instant::now(),
            });
            return true;
        }
        false
    }

    /// Drops an idle GPU-resident cached engine (such as `llama-server` or
    /// in-process Metal) after `idle_timeout` so GPU VRAM is released when Yap
    /// is not in use. CPU models stay warm in RAM; out-of-process Whisper and
    /// Sherpa workers are reaped independently by `WorkerManager`.
    pub fn reap_if_idle_gpu(&self, idle_timeout: Duration) -> bool {
        let Ok(mut cache) = self.slot.lock() else {
            return false;
        };
        let should_reap = cache.as_ref().is_some_and(|entry| {
            let owns_gpu_memory = entry.key.backend != "cpu"
                && (matches!(
                    entry.key.speech,
                    SpeechConfig::Local {
                        engine: LocalEngine::LlamaServer,
                        ..
                    }
                ) || entry.key.runtime_version.ends_with("-builtin"));
            owns_gpu_memory && entry.last_used.elapsed() >= idle_timeout
        });
        if should_reap {
            *cache = None;
            return true;
        }
        false
    }

    pub fn unload(&self) {
        self.invalidate();
        if let Ok(mut cache) = self.slot.lock() {
            *cache = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::Condvar;
    use std::sync::atomic::AtomicUsize;

    /// In-memory duplex byte pipe for deterministic fake-worker tests.
    struct PipeInner {
        buf: VecDeque<u8>,
        closed: bool,
    }

    struct Pipe {
        state: Mutex<PipeInner>,
        cv: Condvar,
    }

    impl Pipe {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(PipeInner {
                    buf: VecDeque::new(),
                    closed: false,
                }),
                cv: Condvar::new(),
            })
        }

        fn close(&self) {
            if let Ok(mut state) = self.state.lock() {
                state.closed = true;
                self.cv.notify_all();
            }
        }
    }

    struct PipeWriter(Arc<Pipe>);
    struct PipeReader(Arc<Pipe>);

    impl Write for PipeWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let mut state = self.0.state.lock().unwrap();
            if state.closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"));
            }
            state.buf.extend(data);
            self.0.cv.notify_all();
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for PipeWriter {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    impl Read for PipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let mut state = self.0.state.lock().unwrap();
            while state.buf.is_empty() && !state.closed {
                state = self.0.cv.wait(state).unwrap();
            }
            if state.buf.is_empty() {
                return Ok(0);
            }
            let count = out.len().min(state.buf.len());
            for byte in out.iter_mut().take(count) {
                *byte = state.buf.pop_front().unwrap();
            }
            Ok(count)
        }
    }

    struct FakeGuard {
        in_pipe: Arc<Pipe>,
        out_pipe: Arc<Pipe>,
        exit_reason: Option<String>,
        killed: Arc<AtomicBool>,
    }

    impl ProcessGuard for FakeGuard {
        fn exit_reason(&mut self) -> Option<String> {
            self.exit_reason.clone()
        }

        fn kill(&mut self) {
            self.killed.store(true, Ordering::SeqCst);
            self.in_pipe.close();
            self.out_pipe.close();
        }
    }

    fn send_resp(out: &mut PipeWriter, resp: &WorkerResponse) -> bool {
        let header = serde_json::to_vec(resp).unwrap();
        write_frame(out, &header, &[]).is_ok()
    }

    fn fake_spawner<F>(exit_reason: Option<String>, handler: F) -> (Spawner, Arc<AtomicBool>)
    where
        F: Fn(PipeReader, PipeWriter, Arc<AtomicBool>) + Send + Sync + 'static,
    {
        let killed = Arc::new(AtomicBool::new(false));
        let killed_ret = Arc::clone(&killed);
        let handler = Arc::new(handler);
        let spawner: Spawner = Arc::new(move |_bin, _dir| {
            let in_pipe = Pipe::new();
            let out_pipe = Pipe::new();
            let guard = FakeGuard {
                in_pipe: Arc::clone(&in_pipe),
                out_pipe: Arc::clone(&out_pipe),
                exit_reason: exit_reason.clone(),
                killed: Arc::clone(&killed),
            };
            let h = Arc::clone(&handler);
            let k = Arc::clone(&killed);
            let worker_in = PipeReader(Arc::clone(&in_pipe));
            let worker_out = PipeWriter(Arc::clone(&out_pipe));
            std::thread::spawn(move || h(worker_in, worker_out, k));
            Ok(SpawnedProcess {
                stdin: Box::new(PipeWriter(in_pipe)),
                stdout: Box::new(PipeReader(out_pipe)),
                guard: Box::new(guard),
            })
        });
        (spawner, killed_ret)
    }

    struct FakeCpuProvider {
        calls: Arc<AtomicUsize>,
        reply: String,
    }

    impl SpeechProvider for FakeCpuProvider {
        fn transcribe(&mut self, _: &[f32], cancelled: &AtomicBool) -> CoreResult<Transcript> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if cancelled.load(Ordering::Acquire) {
                return Err(SpeechError::Cancelled);
            }
            Ok(Transcript {
                text: self.reply.clone(),
                model_id: "base".to_owned(),
            })
        }

        fn execution_info(&self) -> ExecutionInfo {
            ExecutionInfo::cpu(true, None)
        }
    }

    fn fake_cpu_loader(calls: Arc<AtomicUsize>, reply: &str) -> CpuLoader {
        let reply = reply.to_owned();
        Arc::new(move |config, _| {
            assert!(matches!(
                config,
                SpeechConfig::Local {
                    acceleration: Acceleration::Cpu,
                    ..
                }
            ));
            Ok(Box::new(FakeCpuProvider {
                calls: Arc::clone(&calls),
                reply: reply.clone(),
            }))
        })
    }

    fn temp_model_file(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("yap-gpu-test-{name}-{}.bin", std::process::id()));
        std::fs::write(&path, b"ggml").unwrap();
        path
    }

    fn test_config() -> WorkerConfig {
        WorkerConfig {
            hello_timeout: Duration::from_secs(2),
            load_timeout: Duration::from_secs(2),
            transcribe_timeout: Duration::from_millis(300),
            cancel_grace: Duration::from_millis(120),
            idle_timeout: Duration::from_millis(60),
        }
    }

    fn rtx_adapters() -> Vec<GpuAdapter> {
        vec![
            GpuAdapter {
                index: 0,
                name: "NVIDIA GeForce RTX 3080".to_owned(),
                backend: "cuda".to_owned(),
                vram_total_mb: Some(12288),
                vram_free_mb: Some(11000),
                driver_version: Some("595.71".to_owned()),
            },
            GpuAdapter {
                index: 1,
                name: "NVIDIA RTX A2000".to_owned(),
                backend: "cuda".to_owned(),
                vram_total_mb: Some(6144),
                vram_free_mb: Some(5900),
                driver_version: Some("595.71".to_owned()),
            },
        ]
    }

    #[test]
    fn cpu_mode_never_probes_or_spawns_worker() {
        let spawned = Arc::new(AtomicUsize::new(0));
        let spawned_clone = Arc::clone(&spawned);
        let spawner: Spawner = Arc::new(move |_, _| {
            spawned_clone.fetch_add(1, Ordering::SeqCst);
            Err("must not spawn in CPU mode".to_owned())
        });
        let model = temp_model_file("cpu-only");
        let binary_path = model.clone();
        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Cpu, None);
        let (mut provider, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "cpu ok"),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(spawned.load(Ordering::SeqCst), 0);
        assert_eq!(key.backend, "cpu");
        assert_eq!(
            provider
                .transcribe(&[0.1; 1600], &AtomicBool::new(false))
                .unwrap()
                .text,
            "cpu ok"
        );
        assert_eq!(cpu_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn verified_gpu_worker_handles_multiple_adapters_rapid_runs_and_drops_stale_results() {
        let model = temp_model_file("verified-gpu");
        let binary_path = model.clone();
        let (spawner, _killed) = fake_spawner(None, |mut rx, mut tx, _| {
            let mut active_device = "NVIDIA GeForce RTX 3080".to_owned();
            while let Ok(Some((header, _))) = read_frame(&mut rx) {
                let req: WorkerRequest = serde_json::from_slice(&header).unwrap();
                match req {
                    WorkerRequest::Hello { .. } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Ready {
                                protocol_version: PROTOCOL_VERSION,
                                worker_version: "0.1.0".to_owned(),
                                runtime_version: "whisper-cuda-0.16".to_owned(),
                                backend: "cuda".to_owned(),
                                adapters: rtx_adapters(),
                            },
                        );
                    }
                    WorkerRequest::LoadModel {
                        request_id,
                        model_id,
                        gpu_device,
                        ..
                    } => {
                        active_device = if gpu_device == Some(1) {
                            "NVIDIA RTX A2000".to_owned()
                        } else {
                            "NVIDIA GeForce RTX 3080".to_owned()
                        };
                        send_resp(
                            &mut tx,
                            &WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: active_device.clone(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                    }
                    WorkerRequest::Transcribe {
                        request_id,
                        recording_id,
                        ..
                    } => {
                        // Emit a stale/duplicate response first to prove it is dropped.
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Transcript {
                                request_id: 999_999,
                                recording_id: 888_888,
                                text: "STALE".to_owned(),
                                model_id: "base".to_owned(),
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: active_device.clone(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Transcript {
                                request_id,
                                recording_id,
                                text: format!("run-{recording_id}"),
                                model_id: "base".to_owned(),
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: active_device.clone(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                    }
                    WorkerRequest::Shutdown => break,
                    _ => {}
                }
            }
        });

        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config =
            SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Gpu, Some(1));
        let (mut provider, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "cpu"),
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!(key.backend, "cuda");
        assert_eq!(key.adapter, "NVIDIA RTX A2000");
        assert_eq!(key.runtime_version, "whisper-cuda-0.16");
        let status = manager.status();
        assert!(status.verified);
        assert_eq!(status.adapters.len(), 2);
        assert_eq!(status.active_device, "NVIDIA RTX A2000");

        // Rapid successive recordings reuse the warm worker and match unique IDs.
        let cancelled = AtomicBool::new(false);
        for expected in 1..=5 {
            let result = provider.transcribe(&[0.1; 1600], &cancelled).unwrap();
            assert_eq!(result.text, format!("run-{expected}"));
        }
        assert_eq!(cpu_calls.load(Ordering::SeqCst), 0);

        // Idle shutdown reaps the worker to release VRAM.
        std::thread::sleep(Duration::from_millis(80));
        assert!(manager.reap_if_idle());
        assert!(!manager.is_running());

        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn oom_and_missing_dll_fall_back_once_to_cpu_when_uncancelled() {
        let model = temp_model_file("oom-fallback");
        let binary_path = model.clone();
        let (spawner, _) = fake_spawner(None, |mut rx, mut tx, _| {
            while let Ok(Some((header, _))) = read_frame(&mut rx) {
                let req: WorkerRequest = serde_json::from_slice(&header).unwrap();
                match req {
                    WorkerRequest::Hello { .. } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Ready {
                                protocol_version: PROTOCOL_VERSION,
                                worker_version: "0.1.0".to_owned(),
                                runtime_version: "whisper-cuda-0.16".to_owned(),
                                backend: "cuda".to_owned(),
                                adapters: rtx_adapters(),
                            },
                        );
                    }
                    WorkerRequest::LoadModel {
                        request_id,
                        model_id,
                        ..
                    } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: "NVIDIA GeForce RTX 3080".to_owned(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                    }
                    WorkerRequest::Transcribe {
                        request_id,
                        recording_id,
                        ..
                    } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Error {
                                request_id: Some(request_id),
                                recording_id: Some(recording_id),
                                code: WorkerErrorCode::OutOfMemory,
                                message: "CUDA out of memory".to_owned(),
                            },
                        );
                    }
                    WorkerRequest::Shutdown => break,
                    _ => {}
                }
            }
        });

        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Auto, None);
        let (mut provider, _) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "recovered on cpu"),
            &AtomicBool::new(false),
        )
        .unwrap();

        let text = provider
            .transcribe(&[0.1; 1600], &AtomicBool::new(false))
            .unwrap()
            .text;
        assert_eq!(text, "recovered on cpu");
        assert_eq!(cpu_calls.load(Ordering::SeqCst), 1);
        let status = manager.status();
        assert_eq!(status.active_backend, "cpu");
        assert_eq!(
            status.fallback_reason.as_deref(),
            Some("CUDA out of memory")
        );

        // Missing DLL on startup also falls back cleanly to CPU with explanation.
        let binary_path2 = model.clone();
        let (dll_spawner, _) = fake_spawner(
            Some("Required CUDA runtime DLL was not found".to_owned()),
            |_rx, _tx, _| {
                // Exit immediately without responding, simulating 0xC0000135 DLL load failure.
            },
        );
        let manager2 = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path2.clone())),
            dll_spawner,
            test_config(),
        ));
        let cpu_calls2 = Arc::new(AtomicUsize::new(0));
        let (mut provider2, key2) = WorkerSpeechProvider::load(
            Arc::clone(&manager2),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls2), "cpu after missing dll"),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(key2.backend, "cpu");
        assert_eq!(
            manager2.status().fallback_reason.as_deref(),
            Some("Required CUDA runtime DLL was not found")
        );
        assert_eq!(
            provider2
                .transcribe(&[0.1; 1600], &AtomicBool::new(false))
                .unwrap()
                .text,
            "cpu after missing dll"
        );
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn cancel_during_inference_or_hung_worker_never_retries_on_cpu_or_returns_text() {
        let model = temp_model_file("cancel-hung");
        let binary_path = model.clone();
        let (spawner, killed) = fake_spawner(None, |mut rx, mut tx, killed_flag| {
            while let Ok(Some((header, _))) = read_frame(&mut rx) {
                let req: WorkerRequest = serde_json::from_slice(&header).unwrap();
                match req {
                    WorkerRequest::Hello { .. } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Ready {
                                protocol_version: PROTOCOL_VERSION,
                                worker_version: "0.1.0".to_owned(),
                                runtime_version: "whisper-cuda-0.16".to_owned(),
                                backend: "cuda".to_owned(),
                                adapters: rtx_adapters(),
                            },
                        );
                    }
                    WorkerRequest::LoadModel {
                        request_id,
                        model_id,
                        ..
                    } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: "NVIDIA GeForce RTX 3080".to_owned(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                    }
                    WorkerRequest::Transcribe { .. } => {
                        // Simulate a hung worker that ignores Cancel until killed.
                        while !killed_flag.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        break;
                    }
                    WorkerRequest::Shutdown => break,
                    _ => {}
                }
            }
        });

        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Auto, None);
        let (mut provider, _) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "must not run"),
            &AtomicBool::new(false),
        )
        .unwrap();

        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            flag.store(true, Ordering::Release);
        });

        let result = provider.transcribe(&[0.1; 1600], &cancelled);
        cancel_thread.join().unwrap();
        assert!(matches!(result, Err(SpeechError::Cancelled)));
        assert!(
            killed.load(Ordering::SeqCst),
            "hung worker must be killed on Cancel"
        );
        assert_eq!(
            cpu_calls.load(Ordering::SeqCst),
            0,
            "cancelled request must NEVER fall back to CPU"
        );
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn hung_worker_without_cancel_times_out_kills_worker_and_falls_back_to_cpu() {
        let model = temp_model_file("hung-timeout");
        let binary_path = model.clone();
        let (spawner, killed) = fake_spawner(None, |mut rx, mut tx, killed_flag| {
            while let Ok(Some((header, _))) = read_frame(&mut rx) {
                let req: WorkerRequest = serde_json::from_slice(&header).unwrap();
                match req {
                    WorkerRequest::Hello { .. } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Ready {
                                protocol_version: PROTOCOL_VERSION,
                                worker_version: "0.1.0".to_owned(),
                                runtime_version: "whisper-cuda-0.16".to_owned(),
                                backend: "cuda".to_owned(),
                                adapters: rtx_adapters(),
                            },
                        );
                    }
                    WorkerRequest::LoadModel {
                        request_id,
                        model_id,
                        ..
                    } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: "NVIDIA GeForce RTX 3080".to_owned(),
                                    verified: true,
                                    note: None,
                                },
                            },
                        );
                    }
                    WorkerRequest::Transcribe { .. } => {
                        while !killed_flag.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        break;
                    }
                    WorkerRequest::Shutdown => break,
                    _ => {}
                }
            }
        });

        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Auto, None);
        let (mut provider, _) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "cpu fallback after timeout"),
            &AtomicBool::new(false),
        )
        .unwrap();

        let transcript = provider
            .transcribe(&[0.1; 1600], &AtomicBool::new(false))
            .unwrap();
        assert_eq!(transcript.text, "cpu fallback after timeout");
        assert!(killed.load(Ordering::SeqCst));
        assert_eq!(cpu_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn auto_mode_rejects_unverified_gpu_execution_and_reports_reason() {
        let model = temp_model_file("unverified");
        let binary_path = model.clone();
        let (spawner, _) = fake_spawner(None, |mut rx, mut tx, _| {
            while let Ok(Some((header, _))) = read_frame(&mut rx) {
                let req: WorkerRequest = serde_json::from_slice(&header).unwrap();
                match req {
                    WorkerRequest::Hello { .. } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::Ready {
                                protocol_version: PROTOCOL_VERSION,
                                worker_version: "0.1.0".to_owned(),
                                runtime_version: "whisper-cuda-0.16".to_owned(),
                                backend: "cuda".to_owned(),
                                adapters: rtx_adapters(),
                            },
                        );
                    }
                    WorkerRequest::LoadModel {
                        request_id,
                        model_id,
                        ..
                    } => {
                        send_resp(
                            &mut tx,
                            &WorkerResponse::ModelLoaded {
                                request_id,
                                model_id,
                                execution: ExecutionInfo {
                                    backend: "cuda".to_owned(),
                                    device: "CUDA0".to_owned(),
                                    verified: false,
                                    note: Some("unverified backend".to_owned()),
                                },
                            },
                        );
                    }
                    WorkerRequest::UnloadModel => {
                        send_resp(&mut tx, &WorkerResponse::Unloaded);
                    }
                    WorkerRequest::Shutdown => break,
                    _ => {}
                }
            }
        });

        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(binary_path.clone())),
            spawner,
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Auto, None);
        let (_, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "cpu"),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(key.backend, "cpu");
        assert_eq!(
            manager.status().fallback_reason.as_deref(),
            Some("unverified backend")
        );
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn missing_worker_binary_falls_back_cleanly_to_cpu() {
        let model = temp_model_file("no-worker");
        let manager = Arc::new(WorkerManager::new(
            Arc::new(|| None),
            Arc::new(|_, _| Err("should not be called".to_owned())),
            test_config(),
        ));
        let cpu_calls = Arc::new(AtomicUsize::new(0));
        let config = SpeechConfig::local_with_acceleration(model.clone(), Acceleration::Gpu, None);
        let (mut provider, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            fake_cpu_loader(Arc::clone(&cpu_calls), "cpu without worker"),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(key.backend, "cpu");
        assert!(!manager.status().worker_installed);
        assert!(manager.status().fallback_reason.is_some());
        assert_eq!(
            provider
                .transcribe(&[0.1; 1600], &AtomicBool::new(false))
                .unwrap()
                .text,
            "cpu without worker"
        );
        let _ = std::fs::remove_file(model);
    }

    #[test]
    fn engine_cache_discards_stale_preload_and_reloads_on_model_or_runtime_change() {
        let cache = Arc::new(LocalEngineCache::new());
        let base = SpeechConfig::local_with_acceleration(
            "models/ggml-base.bin".into(),
            Acceleration::Gpu,
            None,
        );
        let small = SpeechConfig::local_with_acceleration(
            "models/ggml-small.bin".into(),
            Acceleration::Gpu,
            None,
        );
        let lang_en = Some("en".to_owned());
        let exec = ExecutionInfo {
            backend: "cuda".to_owned(),
            device: "NVIDIA GeForce RTX 3080".to_owned(),
            verified: true,
            note: None,
        };

        // Preload for gen1 gets invalidated by a settings change before completion.
        let gen1 = cache.invalidate();
        let gen2 = cache.invalidate();
        let calls = Arc::new(AtomicUsize::new(0));
        let key_base =
            EngineCacheKey::new(base.clone(), lang_en.clone(), &exec, "whisper-cuda-0.16");
        let kept_stale = cache.keep_if_current(
            gen1,
            key_base.clone(),
            Box::new(FakeCpuProvider {
                calls: Arc::clone(&calls),
                reply: "stale".to_owned(),
            }),
        );
        assert!(!kept_stale, "stale preload must be discarded");

        // Current generation preload is kept and reused.
        let kept_current = cache.keep_if_current(
            gen2,
            key_base.clone(),
            Box::new(FakeCpuProvider {
                calls: Arc::clone(&calls),
                reply: "warm-base".to_owned(),
            }),
        );
        assert!(kept_current);

        let loads = Arc::new(AtomicUsize::new(0));
        let (reused_key, mut reused) = cache
            .take_or_load(&base, &lang_en, Some("whisper-cuda-0.16"), || {
                loads.fetch_add(1, Ordering::SeqCst);
                unreachable!("should reuse warm engine")
            })
            .unwrap();
        assert_eq!(reused_key, key_base);
        assert_eq!(
            reused
                .transcribe(&[0.1; 1600], &AtomicBool::new(false))
                .unwrap()
                .text,
            "warm-base"
        );
        assert!(cache.keep_if_current(gen2, reused_key, reused));

        // Changing runtime version forces a reload even for the same model path.
        let (_, _) = cache
            .take_or_load(&base, &lang_en, Some("whisper-cuda-0.17"), || {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok((
                    EngineCacheKey::new(base.clone(), lang_en.clone(), &exec, "whisper-cuda-0.17"),
                    Box::new(FakeCpuProvider {
                        calls: Arc::clone(&calls),
                        reply: "reloaded".to_owned(),
                    }),
                ))
            })
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        // Switching model forces a reload too.
        let (_, _) = cache
            .take_or_load(&small, &lang_en, None, || {
                loads.fetch_add(1, Ordering::SeqCst);
                Ok((
                    EngineCacheKey::new(small.clone(), lang_en.clone(), &exec, "whisper-cuda-0.17"),
                    Box::new(FakeCpuProvider {
                        calls: Arc::clone(&calls),
                        reply: "small".to_owned(),
                    }),
                ))
            })
            .unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_preload_serializes_loads_without_loading_twice() {
        let cache = Arc::new(LocalEngineCache::new());
        let base = SpeechConfig::local("models/ggml-base.bin".into());
        let lang = Some("en".to_owned());
        let exec = ExecutionInfo::cpu(true, None);
        let loads = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let generation = cache.generation();

        let cache1 = Arc::clone(&cache);
        let base1 = base.clone();
        let lang1 = lang.clone();
        let exec1 = exec.clone();
        let loads1 = Arc::clone(&loads);
        let calls1 = Arc::clone(&calls);

        let t1 = std::thread::spawn(move || {
            let kept = cache1
                .preload(generation, &base1, &lang1, None, || {
                    loads1.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(60));
                    Ok((
                        EngineCacheKey::new(base1.clone(), lang1.clone(), &exec1, "cpu"),
                        Box::new(FakeCpuProvider {
                            calls: calls1,
                            reply: "loaded-once".to_owned(),
                        }),
                    ))
                })
                .unwrap();
            assert!(kept);
        });

        // Give t1 a moment to enter preload and hold the cache lock.
        std::thread::sleep(Duration::from_millis(15));
        let (_key, mut engine) = cache
            .take_or_load(&base, &lang, None, || {
                loads.fetch_add(1, Ordering::SeqCst);
                unreachable!("dictation must wait for and reuse in-flight preload")
            })
            .unwrap();
        t1.join().unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        assert_eq!(
            engine
                .transcribe(&[0.1; 1600], &AtomicBool::new(false))
                .unwrap()
                .text,
            "loaded-once"
        );
    }

    /// End-to-end test against a real built `yap-gpu-worker` executable.
    /// Set `YAP_GPU_WORKER_PATH`, `YAP_TEST_MODEL`, and `YAP_TEST_PCM`.
    #[test]
    #[ignore = "requires built yap-gpu-worker, Whisper model, and synthetic PCM fixture"]
    fn real_worker_end_to_end_cuda_and_cpu_without_worker() {
        use std::process::{Child, Command, Stdio};

        struct ChildGuard(Option<Child>);
        impl ProcessGuard for ChildGuard {
            fn exit_reason(&mut self) -> Option<String> {
                let exit = self.0.as_mut()?.try_wait().ok()??;
                Some(format!("worker exited ({exit})"))
            }
            fn kill(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                self.kill();
            }
        }

        let worker_path = PathBuf::from(std::env::var("YAP_GPU_WORKER_PATH").unwrap());
        let model_path = PathBuf::from(std::env::var("YAP_TEST_MODEL").unwrap());
        let pcm_bytes = std::fs::read(std::env::var("YAP_TEST_PCM").unwrap()).unwrap();
        let samples: Vec<f32> = pcm_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();

        let spawner: Spawner = Arc::new(|binary, runtime_dir| {
            let mut command = Command::new(binary);
            command
                .current_dir(runtime_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            let mut child = command.spawn().map_err(|e| e.to_string())?;
            let stdin = child.stdin.take().unwrap();
            let stdout = child.stdout.take().unwrap();
            Ok(SpawnedProcess {
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                guard: Box::new(ChildGuard(Some(child))),
            })
        });

        let cpu_loader: CpuLoader = Arc::new(|cfg, lang| yap_core::load_local_config(cfg, lang));

        // 1. Real GPU worker via Automatic mode.
        let wp = worker_path.clone();
        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || Some(wp.clone())),
            Arc::clone(&spawner),
            WorkerConfig::default(),
        ));
        let config =
            SpeechConfig::local_with_acceleration(model_path.clone(), Acceleration::Auto, None);
        let load_started = Instant::now();
        let (mut provider, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            Arc::clone(&cpu_loader),
            &AtomicBool::new(false),
        )
        .unwrap();
        let load_ms = load_started.elapsed().as_millis();
        let status = manager.status();
        println!(
            "REAL WORKER: backend={} device={} verified={} runtime={:?} load_ms={load_ms} adapters={}",
            status.active_backend,
            status.active_device,
            status.verified,
            status.runtime_version,
            status.adapters.len(),
        );
        assert_eq!(key.backend, "cuda");
        assert!(
            status.verified,
            "expected verified CUDA execution: {status:?}"
        );
        assert!(!status.adapters.is_empty());

        let cancelled = AtomicBool::new(false);
        let first_started = Instant::now();
        let first = provider.transcribe(&samples, &cancelled).unwrap();
        let first_ms = first_started.elapsed().as_millis();
        assert!(
            first.text.to_ascii_lowercase().contains("player health"),
            "unexpected GPU transcript: {}",
            first.text
        );

        let mut warm = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let out = provider.transcribe(&samples, &cancelled).unwrap();
            warm.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(out.text.to_ascii_lowercase().contains("player health"));
        }
        warm.sort_by(f64::total_cmp);
        let median = (warm[4] + warm[5]) / 2.0;
        println!(
            "REAL WORKER PIPE: first_ms={first_ms} warm_median_ms={median:.1} warm_p95_ms={:.1}",
            warm[9]
        );

        // Pre-cancelled call must return Cancelled without returning text.
        let precancel = AtomicBool::new(true);
        assert!(matches!(
            provider.transcribe(&samples, &precancel),
            Err(SpeechError::Cancelled)
        ));
        manager.stop();
        assert!(!manager.is_running());

        // 2. Worker removed -> same config cleanly falls back to CPU and transcribes.
        let manager_no_worker = Arc::new(WorkerManager::new(
            Arc::new(|| None),
            spawner,
            WorkerConfig::default(),
        ));
        let (mut cpu_provider, cpu_key) = WorkerSpeechProvider::load(
            Arc::clone(&manager_no_worker),
            &config,
            Some("en"),
            cpu_loader,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(cpu_key.backend, "cpu");
        assert!(!manager_no_worker.status().worker_installed);
        let cpu_out = cpu_provider.transcribe(&samples, &cancelled).unwrap();
        assert!(
            cpu_out.text.to_ascii_lowercase().contains("player health"),
            "unexpected CPU fallback transcript: {}",
            cpu_out.text
        );
    }

    #[test]
    fn local_engine_cache_reaps_idle_gpu_but_keeps_cpu_warm() {
        struct DropTracker(Arc<AtomicBool>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        impl SpeechProvider for DropTracker {
            fn transcribe(
                &mut self,
                _samples: &[f32],
                _cancelled: &AtomicBool,
            ) -> CoreResult<Transcript> {
                Ok(Transcript {
                    text: "ok".to_owned(),
                    model_id: "test".to_owned(),
                })
            }
        }

        let cache = LocalEngineCache::new();
        let generation = cache.generation();

        // 1. GPU llama-server engine should be reaped once idle timeout elapses.
        let gpu_dropped = Arc::new(AtomicBool::new(false));
        let llama_speech = SpeechConfig::Local {
            engine: LocalEngine::LlamaServer,
            model_id: "cohere-transcribe-2.0".to_owned(),
            artifact: PathBuf::from("cohere-transcribe-2.0"),
            acceleration: Acceleration::Gpu,
            gpu_device: None,
        };
        let gpu_exec = ExecutionInfo {
            backend: "vulkan".to_owned(),
            device: "NVIDIA GeForce RTX 3080".to_owned(),
            verified: true,
            note: None,
        };
        let gpu_key = EngineCacheKey::new(llama_speech, None, &gpu_exec, "llama-b13559-vulkan");
        assert!(cache.keep_if_current(
            generation,
            gpu_key,
            Box::new(DropTracker(Arc::clone(&gpu_dropped)))
        ));
        assert!(!cache.reap_if_idle_gpu(Duration::from_secs(60)));
        assert!(!gpu_dropped.load(Ordering::SeqCst));
        assert!(cache.reap_if_idle_gpu(Duration::ZERO));
        assert!(gpu_dropped.load(Ordering::SeqCst));

        // 2. Built-in Metal GPU engine should also be reaped when idle.
        let metal_dropped = Arc::new(AtomicBool::new(false));
        let whisper_speech = SpeechConfig::local_with_acceleration(
            PathBuf::from("ggml-large-v3-turbo.bin"),
            Acceleration::Gpu,
            None,
        );
        let metal_exec = ExecutionInfo {
            backend: "metal".to_owned(),
            device: "Apple M3 Max".to_owned(),
            verified: true,
            note: None,
        };
        let metal_key =
            EngineCacheKey::new(whisper_speech, None, &metal_exec, "whisper-metal-builtin");
        assert!(cache.keep_if_current(
            generation,
            metal_key,
            Box::new(DropTracker(Arc::clone(&metal_dropped)))
        ));
        assert!(cache.reap_if_idle_gpu(Duration::ZERO));
        assert!(metal_dropped.load(Ordering::SeqCst));

        // 3. CPU model stays warm in RAM even after idle timeout.
        let cpu_dropped = Arc::new(AtomicBool::new(false));
        let cpu_speech = SpeechConfig::Local {
            engine: LocalEngine::LlamaServer,
            model_id: "cohere-transcribe-2.0".to_owned(),
            artifact: PathBuf::from("cohere-transcribe-2.0"),
            acceleration: Acceleration::Cpu,
            gpu_device: None,
        };
        let cpu_exec = ExecutionInfo::cpu(true, None);
        let cpu_key = EngineCacheKey::new(cpu_speech, None, &cpu_exec, "llama-b13559-cpu");
        assert!(cache.keep_if_current(
            generation,
            cpu_key,
            Box::new(DropTracker(Arc::clone(&cpu_dropped)))
        ));
        assert!(!cache.reap_if_idle_gpu(Duration::ZERO));
        assert!(!cpu_dropped.load(Ordering::SeqCst));
    }
}

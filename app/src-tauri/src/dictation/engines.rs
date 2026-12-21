//! The loaded on-device model, kept between dictations: loading a model
//! takes seconds and would otherwise happen on every key release. Cloud and
//! self-hosted clients are cheap and are built fresh each time.
//!
//! When local acceleration is enabled (`Auto` or `Gpu`) for a Whisper model
//! and an optional GPU worker binary is installed, `Engines` routes model
//! loading and transcription through `WorkerSpeechProvider`, falling back once
//! to local CPU on device or worker failure when the request is uncancelled.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use yap_app::credential_store::YapCredentials;
use yap_app::gpu_worker::{
    AccelerationStatus, CpuLoader, EngineCacheKey, LocalEngineCache, ProcessGuard, SpawnedProcess,
    WorkerConfig, WorkerHandshake, WorkerManager, WorkerSpeechProvider, find_sherpa_worker_binary,
    find_worker_binary,
};
use yap_app::llama_asr::{self, LlamaAsrProvider};
use yap_app::models;
use yap_app::settings::Settings;
use yap_app::speech::{self, Acceleration, LocalEngine, SpeechConfig, SpeechProvider};

use crate::platform::{self, HelperProcess};
use crate::state::SessionState;

/// Builds a speech engine. The app loads real ones; tests put in fakes.
pub type Loader = Box<
    dyn Fn(&SpeechConfig, Option<&str>, Option<&str>) -> Result<Box<dyn SpeechProvider>, String>
        + Send
        + Sync,
>;

struct HelperProcessGuard {
    process: Option<HelperProcess>,
}

impl ProcessGuard for HelperProcessGuard {
    fn exit_reason(&mut self) -> Option<String> {
        let exit = self.process.as_mut()?.try_wait().ok()??;
        if let Some(runtime) = platform::missing_runtime(&exit) {
            return Some(format!(
                "GPU worker could not start because a required DLL is missing (or install {runtime})"
            ));
        }
        Some(format!("GPU worker exited unexpectedly ({exit})"))
    }

    fn kill(&mut self) {
        self.process = None;
    }
}

fn spawn_helper_worker(
    binary: &Path,
    runtime_dir: &Path,
    log_path: &Path,
) -> Result<SpawnedProcess, String> {
    let mut command = Command::new(binary);
    command
        .current_dir(runtime_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(
            File::create(log_path)
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null()),
        );
    // Keep worker-specific GPU libraries isolated to the worker process by
    // prepending only the worker's runtime folder to its child library search path.
    let mut paths = vec![runtime_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        command.env("PATH", joined);
    }
    #[cfg(target_os = "linux")]
    {
        let mut ld_paths = vec![runtime_dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
            ld_paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(ld_paths) {
            command.env("LD_LIBRARY_PATH", joined);
        }
    }

    let mut process = HelperProcess::spawn(command)
        .map_err(|error| format!("Could not start GPU worker: {error}"))?;
    let stdin = process
        .take_stdin()
        .ok_or_else(|| "GPU worker stdin pipe was unavailable".to_owned())?;
    let stdout = process
        .take_stdout()
        .ok_or_else(|| "GPU worker stdout pipe was unavailable".to_owned())?;
    Ok(SpawnedProcess {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        guard: Box::new(HelperProcessGuard {
            process: Some(process),
        }),
    })
}

pub struct Engines {
    load: Loader,
    cache: LocalEngineCache,
    app_data_dir: Option<PathBuf>,
    worker: Option<Arc<WorkerManager>>,
    sherpa_worker: Option<Arc<WorkerManager>>,
    active_sherpa_worker: AtomicBool,
}

impl Engines {
    #[cfg_attr(not(all(debug_assertions, feature = "input-test")), allow(dead_code))]
    pub fn new(load: Loader) -> Self {
        Self {
            load,
            cache: LocalEngineCache::new(),
            app_data_dir: None,
            worker: None,
            sherpa_worker: None,
            active_sherpa_worker: AtomicBool::new(false),
        }
    }

    pub fn system(app_data_dir: PathBuf) -> Self {
        let log_path = app_data_dir.join("gpu-worker.log");
        let sherpa_log_path = app_data_dir.join("sherpa-gpu-worker.log");
        let data_for_whisper = app_data_dir.clone();
        let data_for_sherpa = app_data_dir.clone();
        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || find_worker_binary(&data_for_whisper)),
            Arc::new(move |binary, runtime_dir| {
                spawn_helper_worker(binary, runtime_dir, &log_path)
            }),
            WorkerConfig::default(),
        ));
        let sherpa_manager = Arc::new(WorkerManager::new(
            Arc::new(move || find_sherpa_worker_binary(&data_for_sherpa)),
            Arc::new(move |binary, runtime_dir| {
                spawn_helper_worker(binary, runtime_dir, &sherpa_log_path)
            }),
            WorkerConfig::default(),
        ));
        Self {
            load: Box::new(|speech, language, env| {
                let lookup = YapCredentials::new(platform::credential_store(), speech, env);
                speech::load_provider(speech, language, &lookup).map_err(|error| error.to_string())
            }),
            cache: LocalEngineCache::new(),
            app_data_dir: Some(app_data_dir),
            worker: Some(manager),
            sherpa_worker: Some(sherpa_manager),
            active_sherpa_worker: AtomicBool::new(false),
        }
    }

    pub fn acceleration_status(&self) -> AccelerationStatus {
        let active = if self.active_sherpa_worker.load(Ordering::Relaxed) {
            self.sherpa_worker.as_ref().or(self.worker.as_ref())
        } else {
            self.worker.as_ref()
        };
        active.map_or_else(
            || AccelerationStatus::cpu(Acceleration::Cpu, false, None),
            |manager| manager.status(),
        )
    }

    fn load_local_entry(
        &self,
        speech: &SpeechConfig,
        language: Option<&str>,
        cancelled: &AtomicBool,
    ) -> Result<(EngineCacheKey, Box<dyn SpeechProvider>), String> {
        if let Some(manager) = &self.worker {
            match speech {
                SpeechConfig::Local {
                    engine: LocalEngine::Whisper,
                    artifact,
                    acceleration,
                    ..
                } if *acceleration != Acceleration::Cpu => {
                    self.active_sherpa_worker.store(false, Ordering::Relaxed);
                    if let Some(sherpa) = &self.sherpa_worker {
                        sherpa.stop();
                    }
                    // Platforms with a built-in system GPU backend (such as
                    // Apple Silicon macOS with `whisper-metal`) run directly
                    // in-process with automatic CPU fallback and native log
                    // verification, needing no separate runtime download.
                    if let Some(in_process_backend) =
                        yap_core::speech::compiled_whisper_gpu_backend()
                    {
                        let loaded = speech::load_local_config(speech, language).or_else(|err| {
                            if cancelled.load(Ordering::Relaxed) {
                                return Err(err);
                            }
                            let cpu_config = SpeechConfig::local_with_acceleration(
                                artifact.clone(),
                                Acceleration::Cpu,
                                None,
                            );
                            let provider = speech::load_local_config(&cpu_config, language)?;
                            manager.set_status(AccelerationStatus::cpu(
                                *acceleration,
                                true,
                                Some(format!(
                                    "{} failed to initialize ({err}); using CPU",
                                    in_process_backend.to_ascii_uppercase()
                                )),
                            ));
                            Ok(provider)
                        });
                        let provider = loaded.map_err(|error| error.to_string())?;
                        let exec = provider.execution_info();
                        let runtime_ver = if exec.backend == "cpu" {
                            "cpu".to_owned()
                        } else {
                            format!("whisper-{}-builtin", exec.backend)
                        };
                        if exec.backend != "cpu" {
                            manager.set_status(AccelerationStatus {
                                requested: *acceleration,
                                active_backend: exec.backend.clone(),
                                active_device: exec.device.clone(),
                                verified: exec.verified,
                                worker_installed: true,
                                adapters: Vec::new(),
                                runtime_version: Some(runtime_ver.clone()),
                                fallback_reason: exec.note.clone(),
                            });
                        } else if exec.note.is_some() {
                            manager.set_status(AccelerationStatus::cpu(
                                *acceleration,
                                true,
                                exec.note.clone(),
                            ));
                        }
                        let key = EngineCacheKey::new(
                            speech.clone(),
                            language.map(str::to_owned),
                            &exec,
                            runtime_ver,
                        );
                        return Ok((key, provider));
                    }

                    let cpu_loader: CpuLoader =
                        Arc::new(|cpu_config, lang| speech::load_local_config(cpu_config, lang));
                    let (provider, key) = WorkerSpeechProvider::load(
                        Arc::clone(manager),
                        speech,
                        language,
                        cpu_loader,
                        cancelled,
                    )
                    .map_err(|error| error.to_string())?;
                    return Ok((key, provider));
                }
                SpeechConfig::Local {
                    engine: LocalEngine::SherpaOffline,
                    artifact,
                    acceleration,
                    ..
                } if *acceleration != Acceleration::Cpu
                    && models::for_path(artifact).is_some_and(models::supports_sherpa_cuda) =>
                {
                    if let Some(sherpa_manager) = &self.sherpa_worker {
                        self.active_sherpa_worker.store(true, Ordering::Relaxed);
                        manager.stop();
                        let cpu_loader: CpuLoader = Arc::new(|cpu_config, lang| {
                            speech::load_local_config(cpu_config, lang)
                        });
                        let (provider, key) = WorkerSpeechProvider::load(
                            Arc::clone(sherpa_manager),
                            speech,
                            language,
                            cpu_loader,
                            cancelled,
                        )
                        .map_err(|error| error.to_string())?;
                        return Ok((key, provider));
                    }
                }
                SpeechConfig::Local {
                    engine: LocalEngine::LlamaServer,
                    model_id,
                    artifact,
                    acceleration,
                    ..
                } => {
                    self.active_sherpa_worker.store(false, Ordering::Relaxed);
                    manager.stop();
                    if let Some(sherpa) = &self.sherpa_worker {
                        sherpa.stop();
                    }
                    let data_dir = self.app_data_dir.as_deref().ok_or_else(|| {
                        "App data directory unavailable for llama-server".to_owned()
                    })?;
                    let spawner: llama_asr::ProcessSpawner = Arc::new(|command| {
                        let process = HelperProcess::spawn(command)
                            .map_err(|error| format!("Could not start llama-server: {error}"))?;
                        Ok(Box::new(HelperProcessGuard {
                            process: Some(process),
                        }))
                    });
                    let provider = LlamaAsrProvider::load(
                        model_id.clone(),
                        artifact,
                        language,
                        *acceleration,
                        data_dir,
                        &spawner,
                        cancelled,
                    )
                    .map_err(|error| error.to_string())?;
                    let exec = provider.execution_info();
                    let runtime_ver = provider.runtime_version().to_owned();
                    let gpu_installed = llama_asr::preferred_gpu_spec()
                        .is_some_and(|spec| llama_asr::runtime_installed(data_dir, spec.kind));
                    if exec.backend != "cpu" {
                        manager.set_status(AccelerationStatus {
                            requested: *acceleration,
                            active_backend: exec.backend.clone(),
                            active_device: exec.device.clone(),
                            verified: exec.verified,
                            worker_installed: gpu_installed,
                            adapters: Vec::new(),
                            runtime_version: Some(runtime_ver.clone()),
                            fallback_reason: exec.note.clone(),
                        });
                    } else {
                        manager.set_status(AccelerationStatus::cpu(
                            *acceleration,
                            gpu_installed,
                            exec.note.clone(),
                        ));
                    }
                    let key = EngineCacheKey::new(
                        speech.clone(),
                        language.map(str::to_owned),
                        &exec,
                        runtime_ver,
                    );
                    return Ok((key, Box::new(provider)));
                }
                SpeechConfig::Local { acceleration, .. } => {
                    self.active_sherpa_worker.store(false, Ordering::Relaxed);
                    manager.stop();
                    if let Some(sherpa) = &self.sherpa_worker {
                        sherpa.stop();
                    }
                    let provider = (self.load)(speech, language, None)?;
                    let exec = provider.execution_info();
                    let note = exec.note.clone();
                    manager.set_status(AccelerationStatus::cpu(
                        *acceleration,
                        manager.worker_installed(),
                        note,
                    ));
                    let key = EngineCacheKey::new(
                        speech.clone(),
                        language.map(str::to_owned),
                        &exec,
                        "cpu",
                    );
                    return Ok((key, provider));
                }
                _ => {}
            }
        }

        let provider = (self.load)(speech, language, None)?;
        let exec = provider.execution_info();
        let key = EngineCacheKey::new(speech.clone(), language.map(str::to_owned), &exec, "cpu");
        Ok((key, provider))
    }

    /// Returns the cached engine if it matches, or loads it. Holding the
    /// cache lock while loading makes a dictation wait for a preload in
    /// progress instead of loading the same model twice.
    pub(super) fn take(
        &self,
        speech: &SpeechConfig,
        language: &Option<String>,
        env: Option<&str>,
        cancelled: &AtomicBool,
    ) -> Result<(EngineCacheKey, Box<dyn SpeechProvider>, u64), String> {
        let generation = self.cache.generation();
        if !matches!(speech, SpeechConfig::Local { .. }) {
            let provider = (self.load)(speech, language.as_deref(), env)?;
            let exec = provider.execution_info();
            let key = EngineCacheKey::new(speech.clone(), language.clone(), &exec, "remote");
            return Ok((key, provider, generation));
        }
        let (key, provider) = self.cache.take_or_load(speech, language, None, || {
            self.load_local_entry(speech, language.as_deref(), cancelled)
        })?;
        Ok((key, provider, generation))
    }

    pub(super) fn keep(
        &self,
        generation: u64,
        mut key: EngineCacheKey,
        engine: Box<dyn SpeechProvider>,
    ) {
        if matches!(key.speech, SpeechConfig::Local { .. }) {
            if let SpeechConfig::Local {
                engine: LocalEngine::LlamaServer,
                acceleration,
                ..
            } = &key.speech
            {
                let exec = engine.execution_info();
                if exec.backend != key.backend {
                    key.backend = exec.backend.clone();
                    key.adapter = exec.device.clone();
                    key.runtime_version =
                        format!("llama-{}-{}", llama_asr::RUNTIME_VERSION, exec.backend);
                    if let Some(manager) = &self.worker {
                        let gpu_installed = self.app_data_dir.as_deref().is_some_and(|dir| {
                            llama_asr::preferred_gpu_spec()
                                .is_some_and(|spec| llama_asr::runtime_installed(dir, spec.kind))
                        });
                        manager.set_status(AccelerationStatus::cpu(
                            *acceleration,
                            gpu_installed,
                            exec.note,
                        ));
                    }
                }
            }
            self.cache.keep_if_current(generation, key, engine);
        }
    }

    /// Frees the cached on-device model and stops any GPU workers.
    pub fn unload(&self) {
        self.cache.unload();
        if let Some(manager) = &self.worker {
            manager.stop();
        }
        if let Some(sherpa) = &self.sherpa_worker {
            sherpa.stop();
        }
    }

    /// Stops any idle GPU worker or cached GPU-resident model (such as
    /// `llama-server` or in-process Metal) to release VRAM while Yap is unused.
    pub fn reap_idle_worker(&self) -> bool {
        let whisper_reaped = self
            .worker
            .as_ref()
            .is_some_and(|manager| manager.reap_if_idle());
        let sherpa_reaped = self
            .sherpa_worker
            .as_ref()
            .is_some_and(|manager| manager.reap_if_idle());
        let cached_gpu_reaped = self
            .cache
            .reap_if_idle_gpu(WorkerConfig::default().idle_timeout);
        whisper_reaped || sherpa_reaped || cached_gpu_reaped
    }

    /// Runs a real isolated startup + `Hello` handshake against a newly activated
    /// runtime directory so a broken install can be rolled back immediately.
    pub fn probe_runtime_dir(
        app_data_dir: &Path,
        runtime_dir: &Path,
        executable: &str,
    ) -> Result<WorkerHandshake, String> {
        let binary = runtime_dir.join(executable);
        if !binary.is_file() {
            return Err(format!("Runtime executable {executable} is missing"));
        }
        let log_path = app_data_dir.join("gpu-worker-probe.log");
        let binary_for_resolver = binary;
        let probe_manager = WorkerManager::new(
            Arc::new(move || Some(binary_for_resolver.clone())),
            Arc::new(move |bin, dir| spawn_helper_worker(bin, dir, &log_path)),
            WorkerConfig::default(),
        );
        let result = probe_manager.probe().map_err(|error| error.message());
        probe_manager.stop();
        result
    }
}

fn emit_status(app: &AppHandle, engines: &Engines) {
    let status = engines.acceleration_status();
    crate::logfile::write(&format!(
        "acceleration: requested={:?} active={} ({}) verified={} worker_installed={}",
        status.requested,
        status.active_backend,
        status.active_device,
        status.verified,
        status.worker_installed
    ));
    let _ = app.emit_to("main", "acceleration-status", status);
}

/// Loads the selected on-device model in the background so the first
/// dictation after starting Yap (or switching models) is fast. Switching to
/// a cloud or self-hosted engine frees the cached model. Stale preloads after
/// settings changes are discarded via generation tracking.
pub fn preload(app: &AppHandle, settings: &Settings) {
    let engines = app.state::<Engines>();
    let generation = engines.cache.invalidate();
    let Ok(speech) = settings.speech_config() else {
        if let Some(manager) = &engines.worker {
            manager.stop();
            manager.set_status(AccelerationStatus::cpu(
                settings.acceleration,
                manager.worker_installed(),
                None,
            ));
        }
        emit_status(app, &engines);
        return;
    };
    let language = settings.language_code();
    let app = app.clone();
    std::thread::spawn(move || {
        let engines = app.state::<Engines>();
        if !matches!(speech, SpeechConfig::Local { .. }) {
            engines.unload();
            emit_status(&app, &engines);
            return;
        }
        let cancelled = AtomicBool::new(false);
        let _ = engines
            .cache
            .preload(generation, &speech, &language, None, || {
                engines.load_local_entry(&speech, language.as_deref(), &cancelled)
            });
        emit_status(&app, &engines);
    });
}

pub fn unload(app: &AppHandle) {
    let engines = app.state::<Engines>();
    engines.unload();
    emit_status(app, &engines);
}

pub fn shutdown(app: &AppHandle) {
    app.state::<Engines>().unload();
}

/// Periodically releases an idle GPU worker so VRAM is freed between sessions.
pub fn start_worker_reaper(handle: AppHandle) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(15));
            let closed = handle
                .state::<SessionState>()
                .lock()
                .is_ok_and(|session| session.coordinator.closed());
            if closed {
                break;
            }
            if handle.state::<Engines>().reap_idle_worker() {
                crate::logfile::write("gpu worker stopped after idle timeout");
            }
        }
    });
}

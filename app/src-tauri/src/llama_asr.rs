//! On-device multimodal GGUF speech recognition via `llama-server` (e.g.
//! Cohere Transcribe 2.0 2B and Qwen3-ASR 1.7B).
//!
//! Runs `llama-server` as an isolated loopback helper process (`127.0.0.1`
//! with a random per-process bearer key) managed by Yap's `HelperProcess`
//! lifecycle, and calls its standard OpenAI-compatible `/v1/audio/transcriptions`
//! endpoint through `yap_core`. Nothing leaves the machine.

use std::fs::{self, File};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use yap_core::download;
use yap_core::speech::{self, Acceleration, ExecutionInfo, SpeechProvider, Transcript};
use yap_core::worker_protocol::is_software_vulkan_device;
use yap_core::{Result, SpeechError};

use crate::gpu_worker::ProcessGuard;

/// Pinned `llama.cpp` release containing `cohere-transcribe-2.0` (`#34034`) and
/// `Qwen3-ASR` (`#32571`) multimodal audio support.
pub const RUNTIME_VERSION: &str = "b13559";

#[cfg(windows)]
pub const SERVER_EXE: &str = "llama-server.exe";
#[cfg(not(windows))]
pub const SERVER_EXE: &str = "llama-server";

const START_TIMEOUT: Duration = Duration::from_secs(90);
const LOG_FILENAME: &str = "llama-asr-server.log";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeKind {
    Cpu,
    Vulkan,
    Metal,
}

impl RuntimeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeSpec {
    pub kind: RuntimeKind,
    pub filename: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
    pub is_zip: bool,
}

impl RuntimeSpec {
    pub fn url(&self) -> String {
        format!(
            "https://github.com/ggml-org/llama.cpp/releases/download/{RUNTIME_VERSION}/{}",
            self.filename
        )
    }
}

/// Returns the pinned `llama.cpp` runtime package for the requested OS, arch,
/// and backend kind.
pub fn runtime_spec_for_target(os: &str, arch: &str, kind: RuntimeKind) -> Option<RuntimeSpec> {
    match (os, arch, kind) {
        ("windows", "x86_64", RuntimeKind::Cpu) => Some(RuntimeSpec {
            kind: RuntimeKind::Cpu,
            filename: "llama-b13559-bin-win-cpu-x64.zip",
            bytes: 27_737_702,
            sha256: "12006875947be52fd210d0b764162e86838ad7624d6e837f9978f5da8a8c8344",
            is_zip: true,
        }),
        ("windows", "x86_64", RuntimeKind::Vulkan) => Some(RuntimeSpec {
            kind: RuntimeKind::Vulkan,
            filename: "llama-b13559-bin-win-vulkan-x64.zip",
            bytes: 31_118_973,
            sha256: "4d21c498e36e6ae685ad5a42deffb3b1824957e4fce7b522069fa341ee137031",
            is_zip: true,
        }),
        ("macos", "aarch64", RuntimeKind::Metal | RuntimeKind::Cpu) => Some(RuntimeSpec {
            kind: RuntimeKind::Metal,
            filename: "llama-b13559-bin-macos-arm64.tar.gz",
            bytes: 17_874_912,
            sha256: "59fdff6b7407771bbeb3cfe7122fcb908193905ff8b2046467a87391c9f19d44",
            is_zip: false,
        }),
        ("linux", "x86_64", RuntimeKind::Cpu) => Some(RuntimeSpec {
            kind: RuntimeKind::Cpu,
            filename: "llama-b13559-bin-ubuntu-x64.tar.gz",
            bytes: 24_812_690,
            sha256: "d631ae492143ce7c059d2625c33a729a91aa22a75b2c14392dee2ccea6b79ecb",
            is_zip: false,
        }),
        ("linux", "x86_64", RuntimeKind::Vulkan) => Some(RuntimeSpec {
            kind: RuntimeKind::Vulkan,
            filename: "llama-b13559-bin-ubuntu-vulkan-x64.tar.gz",
            bytes: 29_481_739,
            sha256: "54c47b58beee834979eab8ea12c7aa6a79c899b93dce2e9dc19c5991dd9c5a6f",
            is_zip: false,
        }),
        _ => None,
    }
}

/// Whether llama.cpp publishes a runtime Yap can use on this OS and arch.
/// It has none for Intel Macs, so GGUF models cannot run there at all.
pub fn supported_on(os: &str, arch: &str) -> bool {
    [RuntimeKind::Cpu, RuntimeKind::Vulkan, RuntimeKind::Metal]
        .into_iter()
        .any(|kind| runtime_spec_for_target(os, arch, kind).is_some())
}

/// Returns the preferred GPU runtime kind for this host, if supported.
pub fn preferred_gpu_spec() -> Option<RuntimeSpec> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    if os == "macos" {
        runtime_spec_for_target(os, arch, RuntimeKind::Metal)
    } else {
        runtime_spec_for_target(os, arch, RuntimeKind::Vulkan)
    }
}

/// Returns the CPU runtime spec for this host, if supported.
pub fn cpu_spec() -> Option<RuntimeSpec> {
    runtime_spec_for_target(
        std::env::consts::OS,
        std::env::consts::ARCH,
        RuntimeKind::Cpu,
    )
}

/// Directory holding an installed `llama-server` ASR runtime under `<app_data_dir>/runtimes/`.
pub fn runtime_dir(app_data_dir: &Path, kind: RuntimeKind) -> PathBuf {
    app_data_dir
        .join("runtimes")
        .join(format!("llama-asr-{RUNTIME_VERSION}-{}", kind.as_str()))
}

pub fn runtime_installed(app_data_dir: &Path, kind: RuntimeKind) -> bool {
    let dir = runtime_dir(app_data_dir, kind);
    download::unpacked(&dir) && dir.join(SERVER_EXE).is_file()
}

fn keep_runtime_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name == SERVER_EXE
        || lower.ends_with(".dll")
        || lower.ends_with(".dylib")
        || lower.ends_with(".metal")
        || lower.contains(".so")
        || name.starts_with("LICENSE")
}

/// Downloads and unpacks the pinned `llama-server` runtime into
/// `<app_data_dir>/runtimes/llama-asr-<version>-<kind>/` if not already present.
pub fn ensure_runtime(
    app_data_dir: &Path,
    spec: RuntimeSpec,
    cancelled: &AtomicBool,
    mut progress: impl FnMut(u64),
) -> std::result::Result<PathBuf, String> {
    let target = runtime_dir(app_data_dir, spec.kind);
    if runtime_installed(app_data_dir, spec.kind) {
        return Ok(target);
    }

    let runtimes_root = app_data_dir.join("runtimes");
    fs::create_dir_all(&runtimes_root).map_err(|error| error.to_string())?;
    let partial = runtimes_root.join(format!("{}.part", spec.filename));

    let result = download::fetch(
        &spec.url(),
        &partial,
        spec.bytes,
        spec.sha256,
        cancelled,
        &mut progress,
    )
    .and_then(|()| {
        if spec.is_zip {
            download::unpack_zip(&partial, &target, keep_runtime_file, SERVER_EXE)
        } else {
            unpack_tar_gz(&partial, &target, cancelled)
        }
    });

    let _ = fs::remove_file(&partial);
    result.map_err(|error| error.to_string())?;
    Ok(target)
}

#[cfg(unix)]
fn unpack_tar_gz(archive: &Path, destination: &Path, cancelled: &AtomicBool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if cancelled.load(Ordering::Relaxed) {
        return Err(SpeechError::Cancelled);
    }
    download::into_folder(destination, |staging| {
        let extract = staging.join("_raw");
        fs::create_dir_all(&extract).map_err(|error| SpeechError::Io(error.to_string()))?;
        let status = Command::new("tar")
            .args(["-xzf"])
            .arg(archive)
            .arg("-C")
            .arg(&extract)
            .status()
            .map_err(|error| SpeechError::Io(format!("Could not run tar: {error}")))?;
        if !status.success() {
            return Err(SpeechError::Io(
                "Could not unpack llama-server archive".to_owned(),
            ));
        }
        fn collect(dir: &Path, dest: &Path) -> Result<()> {
            for entry in fs::read_dir(dir).map_err(|e| SpeechError::Io(e.to_string()))? {
                let entry = entry.map_err(|e| SpeechError::Io(e.to_string()))?;
                let path = entry.path();
                if path.is_dir() {
                    collect(&path, dest)?;
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !keep_runtime_file(name) {
                    continue;
                }
                let out = dest.join(name);
                fs::copy(&path, &out).map_err(|e| SpeechError::Io(e.to_string()))?;
                if name == SERVER_EXE {
                    let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o755));
                }
            }
            Ok(())
        }
        collect(&extract, staging)?;
        let _ = fs::remove_dir_all(&extract);
        if !staging.join(SERVER_EXE).is_file() {
            return Err(SpeechError::Io(format!(
                "llama-server archive is missing {SERVER_EXE}"
            )));
        }
        Ok(())
    })
}

#[cfg(not(unix))]
fn unpack_tar_gz(_archive: &Path, _destination: &Path, _cancelled: &AtomicBool) -> Result<()> {
    Err(SpeechError::Io(
        "tar.gz llama-server archives are only used on macOS and Linux".to_owned(),
    ))
}

/// Finds the model `.gguf` and multimodal projector `mmproj*.gguf` pair inside
/// a downloaded model directory.
pub fn resolve_gguf_pair(folder: &Path) -> Result<(PathBuf, PathBuf)> {
    let entries = fs::read_dir(folder).map_err(|_| {
        SpeechError::ModelNotFound(format!("Model folder not found: {}", folder.display()))
    })?;
    let mut model_file = None;
    let mut mmproj_file = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".gguf") {
            continue;
        }
        if lower.starts_with("mmproj") {
            mmproj_file = Some(path);
        } else {
            model_file = Some(path);
        }
    }
    let model = model_file.ok_or_else(|| {
        SpeechError::ModelNotFound("GGUF model folder is missing the model .gguf file".to_owned())
    })?;
    let mmproj = mmproj_file.ok_or_else(|| {
        SpeechError::ModelNotFound(
            "GGUF model folder is missing the mmproj .gguf audio encoder file".to_owned(),
        )
    })?;
    Ok((model, mmproj))
}

/// Parses `llama-server --list-devices` output and returns `(device_id, device_name)`
/// for the first real hardware GPU matching `kind` (skipping software rasterizers).
pub fn parse_list_devices(output: &str, kind: RuntimeKind) -> Option<(String, String)> {
    let prefix = match kind {
        RuntimeKind::Vulkan => "Vulkan",
        RuntimeKind::Metal => "MTL",
        RuntimeKind::Cpu => return None,
    };
    for raw in output.lines() {
        let line = raw.trim();
        let Some((id, rest)) = line.split_once(':') else {
            continue;
        };
        let id = id.trim();
        if !id.starts_with(prefix) {
            continue;
        }
        let rest = rest.trim();
        let name = rest
            .rfind(" (")
            .map_or(rest, |idx| rest[..idx].trim())
            .trim();
        if !name.is_empty() && !is_software_vulkan_device(name) {
            return Some((id.to_owned(), name.to_owned()));
        }
    }
    None
}

fn probe_llama_gpu_device(exe: &Path, dir: &Path, kind: RuntimeKind) -> Option<(String, String)> {
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir)
        .arg("--list-devices")
        .stdin(Stdio::null());
    #[cfg(target_os = "linux")]
    {
        let mut ld_paths = vec![dir.to_path_buf()];
        if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
            ld_paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(ld_paths) {
            cmd.env("LD_LIBRARY_PATH", joined);
        }
    }
    let output = cmd.output().ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_list_devices(&combined, kind)
}

/// Parses `llama-server` startup logs to confirm whether GPU offloading
/// actually activated and which hardware adapter ran.
pub fn parse_llama_server_backend(
    log_text: &str,
    requested_kind: RuntimeKind,
    gpu_offload: bool,
    probed_device: Option<&str>,
) -> ExecutionInfo {
    if !gpu_offload || requested_kind == RuntimeKind::Cpu {
        return ExecutionInfo::cpu(true, None);
    }

    let mut vulkan_device: Option<String> = None;
    let mut metal_device: Option<String> = None;
    let mut saw_offload = false;

    for raw in log_text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("ggml_vulkan:") {
            // Format: "ggml_vulkan: 0 = NVIDIA GeForce RTX 3080 (NVIDIA) | uma: 0 | ..."
            if let Some((_, rhs)) = rest.split_once('=') {
                let name = rhs.split('|').next().unwrap_or(rhs).trim();
                let clean = name.split(" (").next().unwrap_or(name).trim();
                if !clean.is_empty() && !is_software_vulkan_device(clean) && vulkan_device.is_none()
                {
                    vulkan_device = Some(clean.to_owned());
                }
            }
        }
        if let Some(idx) = line.find("GPU name:") {
            let name = line[idx + "GPU name:".len()..].trim();
            if !name.is_empty() && metal_device.is_none() {
                metal_device = Some(name.to_owned());
            }
        }
        if line.contains("offloaded ")
            || line.contains("Vulkan0")
            || line.contains("MTL0")
            || line.contains("Metal_Mapped")
            || line.contains("Metal ")
        {
            saw_offload = true;
        }
    }

    if requested_kind == RuntimeKind::Vulkan {
        if let Some(device) = vulkan_device.or_else(|| probed_device.map(str::to_owned))
            && saw_offload
        {
            return ExecutionInfo {
                backend: "vulkan".to_owned(),
                device,
                verified: true,
                note: None,
            };
        }
        return ExecutionInfo::cpu(
            true,
            Some("Vulkan GPU offload was not verified in llama-server logs; using CPU".to_owned()),
        );
    }

    if requested_kind == RuntimeKind::Metal {
        if let Some(device) = metal_device.or_else(|| probed_device.map(str::to_owned))
            && saw_offload
        {
            return ExecutionInfo {
                backend: "metal".to_owned(),
                device,
                verified: true,
                note: None,
            };
        }
        return ExecutionInfo::cpu(
            true,
            Some("Metal GPU offload was not verified in llama-server logs; using CPU".to_owned()),
        );
    }

    ExecutionInfo::cpu(true, None)
}

fn random_key() -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_le_bytes(),
    );
    hasher.update(std::process::id().to_le_bytes());
    let local = 0_u8;
    hasher.update((&local as *const u8 as usize).to_le_bytes());
    format!("{:x}", hasher.finalize())
}

fn free_port() -> Result<u16> {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|_| SpeechError::Io("No free local port for llama-server ASR".to_owned()))
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get().saturating_sub(2).clamp(1, 8))
        .unwrap_or(2)
}

pub type ProcessSpawner =
    Arc<dyn Fn(Command) -> std::result::Result<Box<dyn ProcessGuard>, String> + Send + Sync>;

/// Local `SpeechProvider` backed by a dedicated, Yap-supervised `llama-server`
/// process bound to `127.0.0.1`. Dropping it terminates `llama-server` and
/// releases GPU VRAM and RAM immediately.
pub struct LlamaAsrProvider {
    inner: Box<dyn SpeechProvider>,
    execution: ExecutionInfo,
    runtime_version: String,
    guard: Box<dyn ProcessGuard>,
    model_id: String,
    model_path: PathBuf,
    mmproj_path: PathBuf,
    language: Option<String>,
    app_data_dir: PathBuf,
    spawner: ProcessSpawner,
    gpu_offload: bool,
}

impl LlamaAsrProvider {
    /// Starts `llama-server` for `model_folder` with the requested acceleration
    /// preference, falling back once to local CPU if GPU startup fails while
    /// uncancelled.
    pub fn load(
        model_id: String,
        model_folder: &Path,
        language: Option<&str>,
        acceleration: Acceleration,
        app_data_dir: &Path,
        spawner: &ProcessSpawner,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        let (model_path, mmproj_path) = resolve_gguf_pair(model_folder)?;
        let effective_language = language
            .map(str::trim)
            .filter(|lang| !lang.is_empty() && !lang.eq_ignore_ascii_case("auto"));

        let want_gpu = acceleration != Acceleration::Cpu;
        if want_gpu
            && let Some(gpu_spec) = preferred_gpu_spec()
            && runtime_installed(app_data_dir, gpu_spec.kind)
        {
            match Self::spawn_and_connect(
                &model_id,
                &model_path,
                &mmproj_path,
                effective_language,
                app_data_dir,
                gpu_spec.kind,
                true,
                spawner,
                cancelled,
            ) {
                Ok(provider) => return Ok(provider),
                Err(SpeechError::Cancelled) => return Err(SpeechError::Cancelled),
                Err(gpu_err) => {
                    let note = format!("GPU llama-server failed ({gpu_err}); using CPU");
                    return Self::load_cpu_fallback(
                        &model_id,
                        &model_path,
                        &mmproj_path,
                        effective_language,
                        app_data_dir,
                        spawner,
                        cancelled,
                        Some(note),
                    );
                }
            }
        }

        let fallback_note = if want_gpu {
            Some("Using CPU llama-server (GPU runtime not installed)".to_owned())
        } else {
            None
        };
        Self::load_cpu_fallback(
            &model_id,
            &model_path,
            &mmproj_path,
            effective_language,
            app_data_dir,
            spawner,
            cancelled,
            fallback_note,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn load_cpu_fallback(
        model_id: &str,
        model_path: &Path,
        mmproj_path: &Path,
        language: Option<&str>,
        app_data_dir: &Path,
        spawner: &ProcessSpawner,
        cancelled: &AtomicBool,
        note: Option<String>,
    ) -> Result<Self> {
        // Prefer the dedicated CPU binary; if only the Vulkan/Metal binary is
        // installed, reuse it with `-ngl 0 --no-mmproj-offload`.
        let kind = if runtime_installed(app_data_dir, RuntimeKind::Cpu) {
            RuntimeKind::Cpu
        } else if let Some(gpu_spec) = preferred_gpu_spec()
            && runtime_installed(app_data_dir, gpu_spec.kind)
        {
            gpu_spec.kind
        } else {
            return Err(SpeechError::ModelUnavailable(
                "llama-server ASR runtime is not installed yet — re-download the model in Settings"
                    .to_owned(),
            ));
        };

        let mut provider = Self::spawn_and_connect(
            model_id,
            model_path,
            mmproj_path,
            language,
            app_data_dir,
            kind,
            false,
            spawner,
            cancelled,
        )?;
        if let Some(note) = note {
            provider.execution.note = Some(note);
        }
        Ok(provider)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_and_connect(
        model_id: &str,
        model_path: &Path,
        mmproj_path: &Path,
        language: Option<&str>,
        app_data_dir: &Path,
        kind: RuntimeKind,
        gpu_offload: bool,
        spawner: &ProcessSpawner,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }

        let dir = runtime_dir(app_data_dir, kind);
        let exe = dir.join(SERVER_EXE);
        if !exe.is_file() {
            return Err(SpeechError::ModelUnavailable(format!(
                "llama-server executable missing at {}",
                exe.display()
            )));
        }

        let probed_gpu = if gpu_offload && kind != RuntimeKind::Cpu {
            probe_llama_gpu_device(&exe, &dir, kind)
        } else {
            None
        };
        if gpu_offload && kind != RuntimeKind::Cpu && probed_gpu.is_none() {
            return Err(SpeechError::Inference(format!(
                "No compatible hardware {} GPU detected by llama-server",
                kind.as_str().to_ascii_uppercase()
            )));
        }

        let port = free_port()?;
        let key = random_key();
        let log_path = app_data_dir.join(LOG_FILENAME);
        let log_file = File::create(&log_path).ok();

        let mut command = Command::new(&exe);
        command
            .current_dir(&dir)
            .arg("-m")
            .arg(model_path)
            .arg("--mmproj")
            .arg(mmproj_path)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .args(["--api-key", &key])
            .args([
                "-np",
                "1",
                "-t",
                &threads().to_string(),
                "--jinja",
                "-lv",
                "4",
            ]);
        if let Some((device_id, _)) = &probed_gpu {
            command.args(["--device", device_id, "-ngl", "99", "--mmproj-offload"]);
        } else {
            command.args(["-ngl", "0", "--no-mmproj-offload"]);
        }
        #[cfg(target_os = "linux")]
        {
            let mut ld_paths = vec![dir.clone()];
            if let Some(existing) = std::env::var_os("LD_LIBRARY_PATH") {
                ld_paths.extend(std::env::split_paths(&existing));
            }
            if let Ok(joined) = std::env::join_paths(ld_paths) {
                command.env("LD_LIBRARY_PATH", joined);
            }
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log_file.map_or_else(Stdio::null, Stdio::from));

        let mut guard = spawner(command).map_err(|error| {
            SpeechError::Inference(format!("Could not start llama-server: {error}"))
        })?;

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|error| SpeechError::Network(error.to_string()))?;
        let health_url = format!("http://127.0.0.1:{port}/health");
        let started = Instant::now();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                guard.kill();
                return Err(SpeechError::Cancelled);
            }
            if let Some(reason) = guard.exit_reason() {
                guard.kill();
                return Err(SpeechError::Inference(format!(
                    "llama-server exited during startup ({reason}); see {LOG_FILENAME}"
                )));
            }
            if client
                .get(&health_url)
                .bearer_auth(&key)
                .send()
                .is_ok_and(|response| response.status().is_success())
            {
                break;
            }
            if started.elapsed() >= START_TIMEOUT {
                guard.kill();
                return Err(SpeechError::Inference(
                    "llama-server took too long to load the model".to_owned(),
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        let log_text = fs::read_to_string(&log_path).unwrap_or_default();
        let probed_name = probed_gpu.as_ref().map(|(_, name)| name.as_str());
        let execution = parse_llama_server_backend(&log_text, kind, gpu_offload, probed_name);
        let endpoint = format!("http://127.0.0.1:{port}/v1/audio/transcriptions");
        let inner =
            speech::load_local_http_endpoint(model_id.to_owned(), &endpoint, Some(key), language)?;
        let runtime_version = format!("llama-{RUNTIME_VERSION}-{}", execution.backend);
        Ok(Self {
            inner,
            execution,
            runtime_version,
            guard,
            model_id: model_id.to_owned(),
            model_path: model_path.to_path_buf(),
            mmproj_path: mmproj_path.to_path_buf(),
            language: language.map(str::to_owned),
            app_data_dir: app_data_dir.to_path_buf(),
            spawner: Arc::clone(spawner),
            gpu_offload,
        })
    }

    pub fn runtime_version(&self) -> &str {
        &self.runtime_version
    }

    fn recover_on_cpu(&mut self, cancelled: &AtomicBool, reason: Option<String>) -> Result<()> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }
        self.guard.kill();
        let fallback = Self::load_cpu_fallback(
            &self.model_id,
            &self.model_path,
            &self.mmproj_path,
            self.language.as_deref(),
            &self.app_data_dir,
            &self.spawner,
            cancelled,
            reason,
        )?;
        *self = fallback;
        Ok(())
    }
}

impl Drop for LlamaAsrProvider {
    fn drop(&mut self) {
        self.guard.kill();
    }
}

impl SpeechProvider for LlamaAsrProvider {
    fn transcribe(
        &mut self,
        samples_16k_mono: &[f32],
        cancelled: &AtomicBool,
    ) -> Result<Transcript> {
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }
        let failure = if let Some(reason) = self.guard.exit_reason() {
            Some(SpeechError::Inference(format!(
                "llama-server stopped unexpectedly ({reason})"
            )))
        } else {
            match self.inner.transcribe(samples_16k_mono, cancelled) {
                Ok(transcript) => return Ok(transcript),
                Err(SpeechError::Cancelled) => return Err(SpeechError::Cancelled),
                Err(error) => Some(error),
            }
        };
        let error = failure.unwrap();
        if cancelled.load(Ordering::Relaxed) {
            return Err(SpeechError::Cancelled);
        }
        if self.gpu_offload {
            let reason =
                format!("GPU llama-server failed during transcription ({error}); using CPU");
            self.recover_on_cpu(cancelled, Some(reason))?;
            if cancelled.load(Ordering::Relaxed) {
                return Err(SpeechError::Cancelled);
            }
            return self.inner.transcribe(samples_16k_mono, cancelled);
        }
        if self.guard.exit_reason().is_some() {
            self.recover_on_cpu(cancelled, self.execution.note.clone())?;
            if cancelled.load(Ordering::Relaxed) {
                return Err(SpeechError::Cancelled);
            }
            return self.inner.transcribe(samples_16k_mono, cancelled);
        }
        Err(error)
    }

    fn execution_info(&self) -> ExecutionInfo {
        self.execution.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Child;

    struct ChildGuard(Option<Child>);

    impl ProcessGuard for ChildGuard {
        fn exit_reason(&mut self) -> Option<String> {
            let status = self.0.as_mut()?.try_wait().ok()??;
            Some(format!("exited with {status}"))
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

    #[test]
    fn runtime_specs_cover_windows_macos_and_linux() {
        assert!(runtime_spec_for_target("windows", "x86_64", RuntimeKind::Cpu).is_some());
        assert!(runtime_spec_for_target("windows", "x86_64", RuntimeKind::Vulkan).is_some());
        assert!(runtime_spec_for_target("macos", "aarch64", RuntimeKind::Metal).is_some());
        assert!(runtime_spec_for_target("linux", "x86_64", RuntimeKind::Cpu).is_some());
        assert!(runtime_spec_for_target("linux", "x86_64", RuntimeKind::Vulkan).is_some());
    }

    #[test]
    fn llama_server_models_are_unsupported_only_on_intel_macs() {
        assert!(supported_on("windows", "x86_64"));
        assert!(supported_on("linux", "x86_64"));
        assert!(supported_on("macos", "aarch64"));
        assert!(!supported_on("macos", "x86_64"));
    }

    #[test]
    fn resolves_gguf_model_and_mmproj_pair() {
        let dir = std::env::temp_dir().join(format!("yap-gguf-pair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(resolve_gguf_pair(&dir).is_err());

        fs::write(dir.join("cohere-transcribe-2.0-Q8_0.gguf"), b"m").unwrap();
        assert!(resolve_gguf_pair(&dir).is_err());

        fs::write(dir.join("mmproj-cohere-transcribe-2.0-Q8_0.gguf"), b"p").unwrap();
        let (model, mmproj) = resolve_gguf_pair(&dir).unwrap();
        assert_eq!(
            model.file_name().unwrap().to_str().unwrap(),
            "cohere-transcribe-2.0-Q8_0.gguf"
        );
        assert_eq!(
            mmproj.file_name().unwrap().to_str().unwrap(),
            "mmproj-cohere-transcribe-2.0-Q8_0.gguf"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_vulkan_and_metal_backend_logs_and_rejects_software_rasterizer() {
        let vk_log = "\
ggml_vulkan: Found 1 Vulkan devices:
ggml_vulkan: 0 = NVIDIA GeForce RTX 3080 (NVIDIA) | uma: 0 | fp16: 1 | bf16: 0
llm_load_tensors: offloaded 9/9 layers to GPU
";
        let info = parse_llama_server_backend(vk_log, RuntimeKind::Vulkan, true, None);
        assert_eq!(info.backend, "vulkan");
        assert_eq!(info.device, "NVIDIA GeForce RTX 3080");
        assert!(info.verified);

        let sw_log = "\
ggml_vulkan: 0 = llvmpipe (LLVM 17.0.6, 256 bits) | uma: 1
llm_load_tensors: offloaded 9/9 layers to GPU
";
        let sw_info = parse_llama_server_backend(sw_log, RuntimeKind::Vulkan, true, None);
        assert_eq!(sw_info.backend, "cpu");

        let metal_log = "\
ggml_metal_device_init: GPU name: Apple M3 Max
llm_load_tensors: offloaded 9/9 layers to GPU
";
        let metal_info = parse_llama_server_backend(metal_log, RuntimeKind::Metal, true, None);
        assert_eq!(metal_info.backend, "metal");
        assert_eq!(metal_info.device, "Apple M3 Max");
        assert!(metal_info.verified);

        let list =
            "Available devices:\n  Vulkan0: NVIDIA GeForce RTX 3080 (12307 MiB, 11519 MiB free)\n";
        assert_eq!(
            parse_list_devices(list, RuntimeKind::Vulkan),
            Some(("Vulkan0".to_owned(), "NVIDIA GeForce RTX 3080".to_owned()))
        );
        let sw_list = "Available devices:\n  Vulkan0: Microsoft Basic Render Driver (0 MiB)\n";
        assert!(parse_list_devices(sw_list, RuntimeKind::Vulkan).is_none());
    }

    #[test]
    fn gpu_failure_falls_back_once_to_cpu_and_cancel_never_retries() {
        use std::io::{Read, Write};
        use std::sync::atomic::AtomicUsize;

        struct FailingProvider;
        impl SpeechProvider for FailingProvider {
            fn transcribe(
                &mut self,
                _samples: &[f32],
                _cancelled: &AtomicBool,
            ) -> Result<Transcript> {
                Err(SpeechError::Inference(
                    "Vulkan out of device memory".to_owned(),
                ))
            }
        }

        struct FlagGuard {
            killed: Arc<AtomicBool>,
        }
        impl ProcessGuard for FlagGuard {
            fn exit_reason(&mut self) -> Option<String> {
                None
            }
            fn kill(&mut self) {
                self.killed.store(true, Ordering::SeqCst);
            }
        }

        let dir = std::env::temp_dir().join(format!("yap-llama-fallback-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cpu_dir = runtime_dir(&dir, RuntimeKind::Cpu);
        fs::create_dir_all(&cpu_dir).unwrap();
        fs::write(cpu_dir.join(SERVER_EXE), b"fake").unwrap();
        download::mark_complete(&cpu_dir).unwrap();

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let spawn_count_clone = Arc::clone(&spawn_count);
        let spawner: ProcessSpawner = Arc::new(move |command| {
            spawn_count_clone.fetch_add(1, Ordering::SeqCst);
            let args: Vec<String> = command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let port_idx = args
                .iter()
                .position(|a| a == "--port")
                .expect("missing --port");
            let port: u16 = args[port_idx + 1].parse().expect("valid port");
            assert!(args.windows(2).any(|w| w == ["-ngl", "0"]));
            let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind fake llama-server");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = vec![0_u8; 65536];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let body = if req.starts_with("GET /health") {
                                r#"{"status":"ok"}"#
                            } else {
                                r#"{"text":"cpu fallback ok"}"#
                            };
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Ok(Box::new(FlagGuard { killed: stop }))
        });

        let gpu_killed = Arc::new(AtomicBool::new(false));
        let mut provider = LlamaAsrProvider {
            inner: Box::new(FailingProvider),
            execution: ExecutionInfo {
                backend: "vulkan".to_owned(),
                device: "NVIDIA GeForce RTX 3080".to_owned(),
                verified: true,
                note: None,
            },
            runtime_version: format!("llama-{RUNTIME_VERSION}-vulkan"),
            guard: Box::new(FlagGuard {
                killed: Arc::clone(&gpu_killed),
            }),
            model_id: "cohere-transcribe-2.0".to_owned(),
            model_path: dir.join("model.gguf"),
            mmproj_path: dir.join("mmproj.gguf"),
            language: Some("en".to_owned()),
            app_data_dir: dir.clone(),
            spawner: Arc::clone(&spawner),
            gpu_offload: true,
        };

        // 1. Pre-cancelled call must NEVER spawn a CPU fallback.
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            provider.transcribe(&[0.0; 1600], &cancelled),
            Err(SpeechError::Cancelled)
        ));
        assert_eq!(spawn_count.load(Ordering::SeqCst), 0);

        // 2. Uncancelled GPU OOM must kill the GPU server, fall back once to CPU,
        //    and return the CPU transcript.
        let active = AtomicBool::new(false);
        let out = provider.transcribe(&[0.0; 1600], &active).unwrap();
        assert_eq!(out.text, "cpu fallback ok");
        assert!(gpu_killed.load(Ordering::SeqCst));
        assert_eq!(spawn_count.load(Ordering::SeqCst), 1);
        assert_eq!(provider.execution_info().backend, "cpu");
        assert!(
            provider
                .execution_info()
                .note
                .as_deref()
                .unwrap_or("")
                .contains("using CPU")
        );

        drop(provider);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "downloads a GGUF catalog model + llama-server and benchmarks CPU vs Vulkan GPU"]
    fn live_benchmark_llama_asr_gguf() {
        let model_id = std::env::var("YAP_LLAMA_MODEL_ID")
            .unwrap_or_else(|_| "cohere-transcribe-2.0".to_owned());
        let language = std::env::var("YAP_LLAMA_LANG").ok();
        let root = PathBuf::from(std::env::var("YAP_LLAMA_EVAL_DIR").unwrap());
        let pcm_bytes = fs::read(std::env::var("YAP_TEST_PCM").unwrap()).unwrap();
        let samples: Vec<f32> = pcm_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        let models_dir = root.join("models");
        let cancelled = AtomicBool::new(false);

        let model = yap_core::models::model(&model_id).expect("unknown model id");
        let t_dl = Instant::now();
        let mut last_pct = 0_u64;
        let model_path = yap_core::models::download(model, &models_dir, &cancelled, |done| {
            let pct = done.saturating_mul(100) / model.bytes.max(1);
            if pct >= last_pct + 25 {
                last_pct = pct;
                eprintln!("[{model_id}] model download {pct}%");
            }
        })
        .expect("GGUF model download failed");
        eprintln!(
            "[{model_id}] model ready in {:.1}s",
            t_dl.elapsed().as_secs_f64()
        );

        let gpu_spec = preferred_gpu_spec().expect("GPU spec required on this host");
        ensure_runtime(&root, gpu_spec, &cancelled, |_| {}).expect("llama-server GPU download");
        let cpu_spec = cpu_spec().expect("CPU spec required on this host");
        ensure_runtime(&root, cpu_spec, &cancelled, |_| {}).expect("llama-server CPU download");

        let spawner: ProcessSpawner = Arc::new(|mut cmd| {
            let child = cmd.spawn().map_err(|e| e.to_string())?;
            Ok(Box::new(ChildGuard(Some(child))))
        });

        for (label, accel) in [
            ("CPU", Acceleration::Cpu),
            ("VULKAN_GPU", Acceleration::Gpu),
        ] {
            let t_load = Instant::now();
            let mut provider = LlamaAsrProvider::load(
                model.id.to_owned(),
                &model_path,
                language.as_deref(),
                accel,
                &root,
                &spawner,
                &cancelled,
            )
            .unwrap_or_else(|e| panic!("{label} load failed: {e}"));
            let load_ms = t_load.elapsed().as_millis();
            let exec = provider.execution_info();

            let t_first = Instant::now();
            let first = provider
                .transcribe(&samples, &cancelled)
                .unwrap_or_else(|e| panic!("{label} first transcribe failed: {e}"));
            let first_ms = t_first.elapsed().as_millis();

            let mut warm = Vec::new();
            for _ in 0..5 {
                let t = Instant::now();
                let out = provider
                    .transcribe(&samples, &cancelled)
                    .unwrap_or_else(|e| panic!("{label} warm transcribe failed: {e}"));
                warm.push(t.elapsed().as_secs_f64() * 1000.0);
                assert!(
                    out.text.to_ascii_lowercase().contains("player health"),
                    "{label} unexpected text: {:?}",
                    out.text
                );
            }
            warm.sort_by(f64::total_cmp);
            let median = warm[warm.len() / 2];
            eprintln!(
                "[{model_id} {label}] backend={} device={:?} verified={} load={load_ms}ms first={first_ms}ms warm_median={median:.1}ms text={:?}",
                exec.backend, exec.device, exec.verified, first.text
            );
            drop(provider);
        }
    }
}

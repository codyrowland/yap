//! Versioned manifest, integrity verification, staged atomic installation,
//! rollback, and removal for optional out-of-process GPU runtimes.
//!
//! GPU runtimes live under `<app_data_dir>/runtimes/<id>/`, completely
//! isolated from Yap's base installer, CPU ONNX Runtime libraries, and
//! `<app_data_dir>/models/` CPU weights.

use std::cmp::Ordering;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use yap_core::download;
use yap_core::worker_protocol::{PROTOCOL_VERSION, is_software_vulkan_device};

use crate::gpu_worker::{WORKER_EXE, WORKER_PATH_ENV, WORKER_RUNTIME_SUBDIR};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const WHISPER_CUDA_ID: &str = WORKER_RUNTIME_SUBDIR;
pub const WHISPER_VULKAN_ID: &str = "whisper-vulkan";
pub const SHERPA_CUDA_ID: &str = "sherpa-cuda";
pub const SHERPA_WORKER_PATH_ENV: &str = "YAP_SHERPA_GPU_WORKER_PATH";
pub const ALL_RUNTIME_IDS: &[&str] = &[WHISPER_CUDA_ID, WHISPER_VULKAN_ID];
pub const RUNTIME_MANIFEST_ENV: &str = "YAP_GPU_RUNTIME_MANIFEST";
pub const INSTALLED_MANIFEST_FILE: &str = "manifest.json";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Extra safety headroom required on disk alongside the archive and unpacked files.
const DISK_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeFileEntry {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
    pub signer: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigningInfo {
    pub worker_signer: String,
    pub third_party_signer: Option<String>,
    pub license_file: Option<String>,
    pub redistribution_note: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeManifest {
    pub schema_version: u32,
    pub id: String,
    pub label: String,
    pub version: String,
    pub backend: String,
    pub platform: String,
    pub arch: String,
    pub protocol_version: u32,
    pub supported_devices: Vec<String>,
    pub min_driver_version: String,
    pub min_app_version: String,
    pub max_app_version: Option<String>,
    pub download_url: String,
    pub download_bytes: u64,
    pub installed_bytes: u64,
    pub sha256: String,
    pub executable: String,
    pub required_files: Vec<RuntimeFileEntry>,
    pub signing: SigningInfo,
}

/// Built-in metadata for optional out-of-process Whisper GPU runtimes for a
/// specific target OS and architecture.
///
/// Download URL, byte sizes, and SHA-256 hashes are populated when signed GPU
/// runtime release assets are published, or supplied locally via
/// `YAP_GPU_RUNTIME_MANIFEST` during staging/testing.
pub fn builtin_manifest_for_target(id: &str, os: &str, arch: &str) -> Option<RuntimeManifest> {
    let exe = if os == "windows" {
        "yap-gpu-worker.exe"
    } else {
        "yap-gpu-worker"
    };
    match (id, os, arch) {
        (WHISPER_CUDA_ID, "windows", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: WHISPER_CUDA_ID.to_owned(),
            label: "Whisper NVIDIA CUDA runtime".to_owned(),
            version: format!("{APP_VERSION}-cuda13"),
            backend: "cuda".to_owned(),
            platform: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "NVIDIA GeForce / RTX GPUs (CUDA compute capability 7.5+)".to_owned(),
            ],
            min_driver_version: "580.00".to_owned(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap (Azure Artifact Signing)".to_owned(),
                third_party_signer: Some("NVIDIA Corporation".to_owned()),
                license_file: Some("NVIDIA-CUDA-LICENSE.txt".to_owned()),
                redistribution_note:
                    "Unmodified NVIDIA CUDA cuBLAS redistributables bundled per CUDA Toolkit EULA Attachment A."
                        .to_owned(),
            },
        }),
        (WHISPER_CUDA_ID, "linux", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: WHISPER_CUDA_ID.to_owned(),
            label: "Whisper NVIDIA CUDA runtime".to_owned(),
            version: format!("{APP_VERSION}-cuda13"),
            backend: "cuda".to_owned(),
            platform: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "NVIDIA GeForce / RTX GPUs (CUDA compute capability 7.5+)".to_owned(),
            ],
            min_driver_version: "580.00".to_owned(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap release build (SHA-256 verified)".to_owned(),
                third_party_signer: Some("NVIDIA Corporation".to_owned()),
                license_file: Some("NVIDIA-CUDA-LICENSE.txt".to_owned()),
                redistribution_note:
                    "Unmodified NVIDIA CUDA cuBLAS redistributables bundled per CUDA Toolkit EULA Attachment A."
                        .to_owned(),
            },
        }),
        (WHISPER_VULKAN_ID, "windows", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: WHISPER_VULKAN_ID.to_owned(),
            label: "Whisper Vulkan GPU runtime".to_owned(),
            version: format!("{APP_VERSION}-vulkan"),
            backend: "vulkan".to_owned(),
            platform: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "AMD, Intel, and NVIDIA GPUs with Vulkan 1.2+ drivers".to_owned(),
            ],
            min_driver_version: String::new(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap (Azure Artifact Signing)".to_owned(),
                third_party_signer: None,
                license_file: None,
                redistribution_note:
                    "Uses the system Vulkan loader (vulkan-1.dll) provided by your GPU driver."
                        .to_owned(),
            },
        }),
        (WHISPER_VULKAN_ID, "linux", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: WHISPER_VULKAN_ID.to_owned(),
            label: "Whisper Vulkan GPU runtime".to_owned(),
            version: format!("{APP_VERSION}-vulkan"),
            backend: "vulkan".to_owned(),
            platform: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "AMD, Intel, and NVIDIA GPUs with Vulkan 1.2+ drivers".to_owned(),
            ],
            min_driver_version: String::new(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap release build (SHA-256 verified)".to_owned(),
                third_party_signer: None,
                license_file: None,
                redistribution_note:
                    "Uses the system Vulkan loader (libvulkan.so.1) provided by your GPU driver."
                        .to_owned(),
            },
        }),
        (SHERPA_CUDA_ID, "windows", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: SHERPA_CUDA_ID.to_owned(),
            label: "ONNX NVIDIA CUDA runtime (Fluid Speech / Cohere / Qwen3-ASR)".to_owned(),
            version: format!("{APP_VERSION}-sherpa-cuda13"),
            backend: "cuda".to_owned(),
            platform: "windows".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "NVIDIA GeForce / RTX GPUs (CUDA 13 + cuDNN 9)".to_owned(),
            ],
            min_driver_version: "580.00".to_owned(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap (Azure Artifact Signing)".to_owned(),
                third_party_signer: Some("NVIDIA Corporation".to_owned()),
                license_file: Some("NVIDIA-CUDA-LICENSE.txt".to_owned()),
                redistribution_note:
                    "Isolated ONNX Runtime CUDA + NVIDIA cuBLAS & cuDNN 9 libraries for the Sherpa GPU worker."
                        .to_owned(),
            },
        }),
        (SHERPA_CUDA_ID, "linux", "x86_64") => Some(RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: SHERPA_CUDA_ID.to_owned(),
            label: "ONNX NVIDIA CUDA runtime (Fluid Speech / Cohere / Qwen3-ASR)".to_owned(),
            version: format!("{APP_VERSION}-sherpa-cuda13"),
            backend: "cuda".to_owned(),
            platform: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec![
                "NVIDIA GeForce / RTX GPUs (CUDA 13 + cuDNN 9)".to_owned(),
            ],
            min_driver_version: "580.00".to_owned(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            sha256: String::new(),
            executable: exe.to_owned(),
            required_files: Vec::new(),
            signing: SigningInfo {
                worker_signer: "Yap release build (SHA-256 verified)".to_owned(),
                third_party_signer: Some("NVIDIA Corporation".to_owned()),
                license_file: Some("NVIDIA-CUDA-LICENSE.txt".to_owned()),
                redistribution_note:
                    "Isolated ONNX Runtime CUDA + NVIDIA cuBLAS & cuDNN 9 libraries for the Sherpa GPU worker."
                        .to_owned(),
            },
        }),
        _ => None,
    }
}

/// Built-in metadata for optional GPU runtimes on the current host OS/arch.
pub fn builtin_manifest(id: &str) -> Option<RuntimeManifest> {
    builtin_manifest_for_target(id, std::env::consts::OS, std::env::consts::ARCH)
}

/// Returns the manifest ID specified by `YAP_GPU_RUNTIME_MANIFEST`, if set and valid.
fn manifest_override_id() -> Option<String> {
    let path = std::env::var_os(RUNTIME_MANIFEST_ENV)?;
    let text = fs::read_to_string(&path).ok()?;
    let manifest: RuntimeManifest =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    is_safe_id(&manifest.id).then_some(manifest.id)
}

/// Loads the manifest for `id`, checking `YAP_GPU_RUNTIME_MANIFEST` first for
/// local/staging testing before falling back to the built-in catalog entry.
/// Returns `(manifest, allow_local_urls)`.
pub fn load_manifest(id: &str) -> Result<Option<(RuntimeManifest, bool)>, String> {
    if let Some(path) = std::env::var_os(RUNTIME_MANIFEST_ENV) {
        let text = fs::read_to_string(&path)
            .map_err(|error| format!("Could not read GPU runtime manifest: {error}"))?;
        let manifest: RuntimeManifest =
            serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(|error| format!("Invalid GPU runtime manifest JSON: {error}"))?;
        if manifest.id == id {
            return Ok(Some((manifest, true)));
        }
    }
    Ok(builtin_manifest(id).map(|manifest| (manifest, false)))
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn is_safe_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains(':') {
        return false;
    }
    Path::new(name)
        .file_name()
        .and_then(|file| file.to_str())
        .is_some_and(|file| file == name)
}

fn is_hex_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_forbidden_cpu_runtime_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("onnxruntime") || lower.starts_with("sherpa-onnx")
}

/// Compares dotted numeric versions (`"0.2.7"` vs `"0.2.10"`, `"595.71"` vs `"580.00"`).
/// Any `-suffix` pre-release tag is ignored after parsing numeric components.
pub fn compare_dotted_versions(a: &str, b: &str) -> Ordering {
    let parse = |raw: &str| -> Vec<u64> {
        let core = raw
            .trim()
            .trim_start_matches('v')
            .split('-')
            .next()
            .unwrap_or("");
        core.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let lhs = parse(a);
    let rhs = parse(b);
    let max_len = lhs.len().max(rhs.len());
    for idx in 0..max_len {
        let l = lhs.get(idx).copied().unwrap_or(0);
        let r = rhs.get(idx).copied().unwrap_or(0);
        match l.cmp(&r) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

impl RuntimeManifest {
    /// True when this manifest carries a concrete, downloadable artifact.
    pub fn is_downloadable(&self, allow_local_urls: bool) -> bool {
        self.validate(allow_local_urls).is_ok()
    }

    pub fn validate(&self, allow_local_urls: bool) -> Result<(), String> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "Unsupported runtime manifest schema v{} (expected v{MANIFEST_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(format!(
                "Runtime protocol v{} does not match this version of Yap (v{PROTOCOL_VERSION})",
                self.protocol_version
            ));
        }
        if !is_safe_id(&self.id) {
            return Err("Runtime manifest has an invalid id".to_owned());
        }
        if self.version.trim().is_empty() {
            return Err("Runtime manifest is missing a version".to_owned());
        }
        if !is_safe_filename(&self.executable) {
            return Err("Runtime manifest has an invalid executable filename".to_owned());
        }
        if self.download_bytes == 0 || self.installed_bytes == 0 {
            return Err("Runtime manifest is missing package sizes".to_owned());
        }
        if !is_hex_sha256(&self.sha256) {
            return Err("Runtime manifest is missing a valid SHA-256 hash".to_owned());
        }
        let valid_url = self.download_url.starts_with("https://")
            || (allow_local_urls
                && (self.download_url.starts_with("http://127.0.0.1:")
                    || self.download_url.starts_with("http://localhost:")
                    || self.download_url.starts_with("file://")));
        if !valid_url {
            return Err("Runtime download URL must use HTTPS".to_owned());
        }
        if self.required_files.is_empty() {
            return Err("Runtime manifest lists no required files".to_owned());
        }
        let mut seen = Vec::with_capacity(self.required_files.len());
        let mut has_executable = false;
        for entry in &self.required_files {
            if !is_safe_filename(&entry.name) {
                return Err(format!("Invalid runtime file name: {}", entry.name));
            }
            if self.id != SHERPA_CUDA_ID && is_forbidden_cpu_runtime_file(&entry.name) {
                return Err(format!(
                    "Runtime package must not bundle CPU ONNX/Sherpa library {}",
                    entry.name
                ));
            }
            if !is_hex_sha256(&entry.sha256) {
                return Err(format!(
                    "Runtime manifest has an invalid SHA-256 hash for {}",
                    entry.name
                ));
            }
            if seen
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&entry.name))
            {
                return Err(format!("Duplicate runtime file entry: {}", entry.name));
            }
            if entry.name.eq_ignore_ascii_case(&self.executable) {
                has_executable = true;
            }
            seen.push(entry.name.clone());
        }
        if !has_executable {
            return Err(format!(
                "Runtime manifest requiredFiles must include {}",
                self.executable
            ));
        }
        if let Some(license) = &self.signing.license_file
            && !is_safe_filename(license)
        {
            return Err("Runtime manifest has an invalid license filename".to_owned());
        }
        Ok(())
    }

    pub fn check_compatibility(
        &self,
        current_os: &str,
        current_arch: &str,
        app_version: &str,
        detected_driver: Option<&str>,
    ) -> Result<(), String> {
        if self.platform != current_os || self.arch != current_arch {
            return Err(format!(
                "This GPU runtime is for {}/{}, not {current_os}/{current_arch}",
                self.platform, self.arch
            ));
        }
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(format!(
                "GPU runtime protocol v{} is incompatible with Yap protocol v{PROTOCOL_VERSION}",
                self.protocol_version
            ));
        }
        if compare_dotted_versions(app_version, &self.min_app_version) == Ordering::Less {
            return Err(format!(
                "GPU runtime {} requires Yap {} or newer",
                self.version, self.min_app_version
            ));
        }
        if let Some(max) = &self.max_app_version
            && compare_dotted_versions(app_version, max) == Ordering::Greater
        {
            return Err(format!(
                "GPU runtime {} supports Yap up to {max}; update the runtime",
                self.version
            ));
        }
        if let Some(driver) = detected_driver
            && !self.min_driver_version.is_empty()
            && compare_dotted_versions(driver, &self.min_driver_version) == Ordering::Less
        {
            return Err(format!(
                "NVIDIA driver {driver} is older than the required minimum {}",
                self.min_driver_version
            ));
        }
        Ok(())
    }

    fn allows_archive_entry(&self, name: &str) -> bool {
        if self
            .required_files
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case(name))
        {
            return true;
        }
        self.signing
            .license_file
            .as_deref()
            .is_some_and(|license| license.eq_ignore_ascii_case(name))
    }
}

pub fn runtimes_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("runtimes")
}

pub fn runtime_dir(app_data_dir: &Path, id: &str) -> PathBuf {
    runtimes_dir(app_data_dir).join(id)
}

fn staging_dir(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(".staging");
    destination.with_file_name(name)
}

fn previous_dir(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(".previous");
    destination.with_file_name(name)
}

fn partial_archive_path(app_data_dir: &Path, id: &str) -> PathBuf {
    runtimes_dir(app_data_dir).join(format!("{id}.zip.part"))
}

fn directory_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0_u64;
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(directory_bytes(&entry_path));
            }
        }
    }
    total
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstalledRuntimeState {
    NotInstalled,
    External {
        path: PathBuf,
    },
    Installed {
        path: PathBuf,
        manifest: RuntimeManifest,
        disk_bytes: u64,
    },
    Damaged {
        reason: String,
        disk_bytes: u64,
    },
}

/// Inspects `<app_data_dir>/runtimes/<id>` (and `YAP_GPU_WORKER_PATH` when `id`
/// is the Whisper CUDA runtime). Validates `.yap-complete`, `manifest.json`,
/// compatibility, and every required file's existence and exact byte length.
pub fn inspect_installed(app_data_dir: &Path, id: &str) -> InstalledRuntimeState {
    if id == WHISPER_CUDA_ID
        && let Some(override_path) = std::env::var_os(WORKER_PATH_ENV)
    {
        let candidate = PathBuf::from(override_path);
        if candidate.is_file() {
            return InstalledRuntimeState::External { path: candidate };
        }
    }
    if id == SHERPA_CUDA_ID
        && let Some(override_path) = std::env::var_os(SHERPA_WORKER_PATH_ENV)
    {
        let candidate = PathBuf::from(override_path);
        if candidate.is_file() {
            return InstalledRuntimeState::External { path: candidate };
        }
    }

    if !is_safe_id(id) {
        return InstalledRuntimeState::NotInstalled;
    }

    let dir = runtime_dir(app_data_dir, id);
    if !dir.exists() {
        return InstalledRuntimeState::NotInstalled;
    }

    let disk_bytes = directory_bytes(&dir);
    if !download::unpacked(&dir) {
        return InstalledRuntimeState::Damaged {
            reason: "Runtime installation did not finish cleanly".to_owned(),
            disk_bytes,
        };
    }

    let manifest_path = dir.join(INSTALLED_MANIFEST_FILE);
    let manifest_text = match fs::read_to_string(&manifest_path) {
        Ok(text) => text,
        Err(_) => {
            return InstalledRuntimeState::Damaged {
                reason: "Installed runtime is missing manifest.json".to_owned(),
                disk_bytes,
            };
        }
    };
    let manifest: RuntimeManifest = match serde_json::from_str(&manifest_text) {
        Ok(manifest) => manifest,
        Err(_) => {
            return InstalledRuntimeState::Damaged {
                reason: "Installed runtime manifest is corrupted".to_owned(),
                disk_bytes,
            };
        }
    };
    if manifest.id != id {
        return InstalledRuntimeState::Damaged {
            reason: "Installed runtime manifest id does not match folder".to_owned(),
            disk_bytes,
        };
    }
    if let Err(reason) = manifest.check_compatibility(
        std::env::consts::OS,
        std::env::consts::ARCH,
        APP_VERSION,
        None,
    ) {
        return InstalledRuntimeState::Damaged { reason, disk_bytes };
    }
    for entry in &manifest.required_files {
        if !is_safe_filename(&entry.name)
            || (id != SHERPA_CUDA_ID && is_forbidden_cpu_runtime_file(&entry.name))
        {
            return InstalledRuntimeState::Damaged {
                reason: format!("Invalid file listed in runtime manifest: {}", entry.name),
                disk_bytes,
            };
        }
        let file_path = dir.join(&entry.name);
        match fs::metadata(&file_path) {
            Ok(meta) if meta.is_file() && meta.len() == entry.bytes => {}
            Ok(_) => {
                return InstalledRuntimeState::Damaged {
                    reason: format!("Runtime file {} has an unexpected size", entry.name),
                    disk_bytes,
                };
            }
            Err(_) => {
                return InstalledRuntimeState::Damaged {
                    reason: format!("Runtime file {} is missing", entry.name),
                    disk_bytes,
                };
            }
        }
    }
    let exe_path = dir.join(&manifest.executable);
    if !exe_path.is_file() {
        return InstalledRuntimeState::Damaged {
            reason: format!("Runtime executable {} is missing", manifest.executable),
            disk_bytes,
        };
    }

    InstalledRuntimeState::Installed {
        path: exe_path,
        manifest,
        disk_bytes,
    }
}

/// Resolves a verified, launchable worker binary path for `id`, or `None` if
/// the runtime is absent or damaged.
pub fn resolve_verified_worker_binary(app_data_dir: &Path, id: &str) -> Option<PathBuf> {
    match inspect_installed(app_data_dir, id) {
        InstalledRuntimeState::External { path }
        | InstalledRuntimeState::Installed { path, .. } => Some(path),
        InstalledRuntimeState::NotInstalled | InstalledRuntimeState::Damaged { .. } => None,
    }
}

/// Resolves the verified optional Sherpa CUDA worker binary
/// (`YAP_SHERPA_GPU_WORKER_PATH` override or `<app_data_dir>/runtimes/sherpa-cuda/`).
pub fn resolve_verified_sherpa_worker_binary(app_data_dir: &Path) -> Option<PathBuf> {
    resolve_verified_worker_binary(app_data_dir, SHERPA_CUDA_ID)
}

/// Resolves the highest-priority installed and verified optional Whisper GPU worker
/// binary (`YAP_GPU_WORKER_PATH` override, then `whisper-cuda`, then
/// `whisper-vulkan`). Never fails if runtimes are absent or damaged.
pub fn resolve_any_verified_worker_binary(app_data_dir: &Path) -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(WORKER_PATH_ENV) {
        let candidate = PathBuf::from(override_path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for id in ALL_RUNTIME_IDS {
        if let Some(path) = resolve_verified_worker_binary(app_data_dir, id) {
            return Some(path);
        }
    }
    None
}

/// Deep SHA-256 verification of every required file in `dir` against `manifest`.
pub fn verify_directory_hashes(dir: &Path, manifest: &RuntimeManifest) -> Result<(), String> {
    for entry in &manifest.required_files {
        let path = dir.join(&entry.name);
        let (bytes, hash) = download::sha256_file(&path)
            .map_err(|_| format!("Runtime file {} could not be read", entry.name))?;
        if bytes != entry.bytes {
            return Err(format!(
                "Runtime file {} has unexpected size ({bytes} != {})",
                entry.name, entry.bytes
            ));
        }
        if hash != entry.sha256 {
            return Err(format!(
                "Runtime file {} failed SHA-256 verification",
                entry.name
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallPhase {
    Downloading { downloaded: u64, total: u64 },
    Verifying,
    Activating,
}

#[cfg(windows)]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    let mut probe = dir;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let wide: Vec<u16> = probe
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_available = 0_u64;
    let mut total = 0_u64;
    let mut total_free = 0_u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total,
            &mut total_free,
        )
    };
    (ok != 0).then_some(free_available)
}

#[cfg(target_os = "linux")]
fn available_disk_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut probe = dir;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    (rc == 0).then_some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn available_disk_bytes(_dir: &Path) -> Option<u64> {
    None
}

fn check_disk_space(dir: &Path, required_bytes: u64) -> Result<(), String> {
    if let Some(available) = available_disk_bytes(dir)
        && available < required_bytes
    {
        return Err(format!(
            "Not enough free disk space to install GPU runtime (need about {} MB, {} MB available)",
            required_bytes.div_ceil(1_000_000),
            available / 1_000_000
        ));
    }
    Ok(())
}

fn parse_file_url(url: &str) -> Result<PathBuf, String> {
    let raw = url
        .strip_prefix("file://")
        .ok_or_else(|| "Not a file:// URL".to_owned())?;
    let trimmed = raw.strip_prefix("localhost").unwrap_or(raw);
    #[cfg(windows)]
    let normalized = {
        let s = trimmed.strip_prefix('/').unwrap_or(trimmed);
        s.replace('/', "\\")
    };
    #[cfg(not(windows))]
    let normalized = trimmed.to_owned();
    let decoded = normalized.replace("%20", " ");
    Ok(PathBuf::from(decoded))
}

fn fetch_file_url(
    url: &str,
    partial: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    cancelled: &AtomicBool,
    progress: &mut dyn FnMut(u64),
) -> Result<(), String> {
    let source_path = parse_file_url(url)?;
    let meta = fs::metadata(&source_path)
        .map_err(|error| format!("Could not open runtime archive: {error}"))?;
    if meta.len() != expected_bytes {
        return Err("Runtime archive had unexpected size".to_owned());
    }
    let mut reader = File::open(&source_path)
        .map_err(|error| format!("Could not open runtime archive: {error}"))?;
    let mut writer = File::create(partial)
        .map_err(|error| format!("Could not write runtime archive: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    let mut copied = 0_u64;
    loop {
        if cancelled.load(AtomicOrdering::Relaxed) {
            return Err("Cancelled".to_owned());
        }
        let count = reader
            .read(&mut buf)
            .map_err(|error| format!("Could not read runtime archive: {error}"))?;
        if count == 0 {
            break;
        }
        copied += count as u64;
        if copied > expected_bytes {
            return Err("Runtime archive exceeded expected size".to_owned());
        }
        writer
            .write_all(&buf[..count])
            .map_err(|error| format!("Could not write runtime archive: {error}"))?;
        hasher.update(&buf[..count]);
        progress(copied);
    }
    if copied != expected_bytes {
        return Err("Incomplete runtime archive".to_owned());
    }
    writer
        .sync_all()
        .map_err(|error| format!("Could not flush runtime archive: {error}"))?;
    let digest = format!("{:x}", hasher.finalize());
    if digest != expected_sha256 {
        return Err("Downloaded runtime failed SHA-256 verification".to_owned());
    }
    Ok(())
}

/// Downloads, verifies, extracts into a staging folder, atomically activates,
/// and probes an optional GPU runtime.
///
/// - `before_swap` runs right before the atomic directory swap so the caller
///   can stop an active worker and release OS file handles.
/// - `verify_activated` runs right after activation with the newly activated
///   runtime directory (e.g., running a real `Hello` worker handshake). If it
///   returns `Err`, any previous installation is restored automatically.
/// - CPU models under `<app_data_dir>/models/` are never touched.
pub fn install_runtime(
    app_data_dir: &Path,
    manifest: &RuntimeManifest,
    allow_local_urls: bool,
    cancelled: &AtomicBool,
    mut on_phase: impl FnMut(InstallPhase),
    before_swap: impl FnOnce(),
    verify_activated: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<RuntimeManifest, String> {
    manifest.validate(allow_local_urls)?;
    manifest.check_compatibility(
        std::env::consts::OS,
        std::env::consts::ARCH,
        APP_VERSION,
        None,
    )?;

    let root = runtimes_dir(app_data_dir);
    let required_space = manifest
        .download_bytes
        .saturating_add(manifest.installed_bytes)
        .saturating_add(DISK_HEADROOM_BYTES);
    check_disk_space(&root, required_space)?;

    fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let destination = runtime_dir(app_data_dir, &manifest.id);
    let staging = staging_dir(&destination);
    let previous = previous_dir(&destination);
    let partial = partial_archive_path(app_data_dir, &manifest.id);

    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_file(&partial);

    let stage_result = (|| -> Result<(), String> {
        if cancelled.load(AtomicOrdering::Relaxed) {
            return Err("Cancelled".to_owned());
        }

        let total = manifest.download_bytes;
        if manifest.download_url.starts_with("file://") {
            fetch_file_url(
                &manifest.download_url,
                &partial,
                total,
                &manifest.sha256,
                cancelled,
                &mut |downloaded| on_phase(InstallPhase::Downloading { downloaded, total }),
            )?;
        } else {
            download::fetch(
                &manifest.download_url,
                &partial,
                total,
                &manifest.sha256,
                cancelled,
                &mut |downloaded| on_phase(InstallPhase::Downloading { downloaded, total }),
            )
            .map_err(|error| error.to_string())?;
        }

        on_phase(InstallPhase::Verifying);
        fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
        download::extract_zip_into(
            &partial,
            &staging,
            |name| manifest.allows_archive_entry(name),
            cancelled,
        )
        .map_err(|error| error.to_string())?;

        verify_directory_hashes(&staging, manifest)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exe_path = staging.join(&manifest.executable);
            let mut perms = fs::metadata(&exe_path)
                .map_err(|error| error.to_string())?
                .permissions();
            perms.set_mode(perms.mode() | 0o755);
            fs::set_permissions(&exe_path, perms).map_err(|error| error.to_string())?;
        }

        let manifest_json = serde_json::to_string_pretty(manifest)
            .map_err(|error| format!("Could not serialize runtime manifest: {error}"))?;
        fs::write(staging.join(INSTALLED_MANIFEST_FILE), manifest_json)
            .map_err(|error| error.to_string())?;
        download::mark_complete(&staging).map_err(|error| error.to_string())?;

        if cancelled.load(AtomicOrdering::Relaxed) {
            return Err("Cancelled".to_owned());
        }
        Ok(())
    })();

    // The archive is no longer needed once staged (or on failure).
    let _ = fs::remove_file(&partial);

    if let Err(error) = stage_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    on_phase(InstallPhase::Activating);
    before_swap();

    let had_previous = destination.exists();
    if had_previous {
        let _ = fs::remove_dir_all(&previous);
        if let Err(error) = fs::rename(&destination, &previous) {
            let _ = fs::remove_dir_all(&staging);
            return Err(format!(
                "Could not prepare existing GPU runtime for upgrade: {error}"
            ));
        }
    }

    if let Err(error) = fs::rename(&staging, &destination) {
        if had_previous {
            let _ = fs::rename(&previous, &destination);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(format!("Could not activate GPU runtime: {error}"));
    }

    if let Err(probe_error) = verify_activated(&destination) {
        let _ = fs::remove_dir_all(&destination);
        if had_previous {
            let _ = fs::rename(&previous, &destination);
            return Err(format!(
                "New GPU runtime failed startup verification and was rolled back: {probe_error}"
            ));
        }
        return Err(format!(
            "Installed GPU runtime failed startup verification and was removed: {probe_error}"
        ));
    }

    if had_previous {
        let _ = fs::remove_dir_all(&previous);
    }

    Ok(manifest.clone())
}

/// Removes an installed or damaged GPU runtime and any leftover temporary files.
/// Never touches CPU models or settings.
pub fn remove_runtime(app_data_dir: &Path, id: &str) -> Result<(), String> {
    if !is_safe_id(id) {
        return Err("Unknown GPU runtime".to_owned());
    }
    let destination = runtime_dir(app_data_dir, id);
    for folder in [
        destination.clone(),
        staging_dir(&destination),
        previous_dir(&destination),
    ] {
        match fs::remove_dir_all(&folder) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("Could not remove GPU runtime: {error}"));
            }
        }
    }
    let partial = partial_archive_path(app_data_dir, id);
    match fs::remove_file(&partial) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("Could not remove partial runtime archive: {error}")),
    }
    Ok(())
}

/// Lightweight pre-install probe for an NVIDIA GPU and driver version using
/// `nvidia-smi` (installed with standard NVIDIA display drivers, without
/// requiring CUDA Toolkit). Returns `(gpu_name, driver_version)` for the first
/// detected adapter, or `None` when no NVIDIA GPU/driver is present.
pub fn probe_nvidia_gpu() -> Option<(String, Option<String>)> {
    if std::env::consts::OS != "windows" && std::env::consts::OS != "linux" {
        return None;
    }
    let mut command = std::process::Command::new("nvidia-smi");
    command.args([
        "--query-gpu=name,driver_version",
        "--format=csv,noheader,nounits",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_nvidia_smi_summary(&String::from_utf8_lossy(&output.stdout))
}

fn parse_nvidia_smi_summary(stdout: &str) -> Option<(String, Option<String>)> {
    for line in stdout.lines() {
        let mut parts = line.split(',').map(str::trim);
        let name = parts.next().unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let driver = parts
            .next()
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        return Some((name.to_owned(), driver));
    }
    None
}

/// Checks whether the OS Vulkan ICD loader library is present without loading
/// it into Yap Desktop's main process.
pub fn vulkan_loader_present() -> bool {
    #[cfg(windows)]
    {
        let system_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        system_root.join("System32").join("vulkan-1.dll").is_file()
    }
    #[cfg(target_os = "linux")]
    {
        [
            "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
            "/usr/lib64/libvulkan.so.1",
            "/usr/lib/libvulkan.so.1",
            "/lib/x86_64-linux-gnu/libvulkan.so.1",
        ]
        .iter()
        .any(|path| Path::new(path).exists())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

/// Lightweight pre-install probe for a hardware Vulkan GPU on Windows or Linux.
/// Prefers discrete GPUs over integrated GPUs and ignores CPU software
/// rasterizers (llvmpipe, SwiftShader, Microsoft Basic Render Driver).
pub fn probe_vulkan_gpu() -> Option<(String, Option<String>)> {
    if std::env::consts::OS != "windows" && std::env::consts::OS != "linux" {
        return None;
    }
    if !vulkan_loader_present() {
        return None;
    }

    let mut command = std::process::Command::new("vulkaninfo");
    command.arg("--summary");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(output) = command.output()
        && output.status.success()
    {
        return parse_vulkaninfo_summary(&String::from_utf8_lossy(&output.stdout));
    }

    // Some minimal driver installs ship the Vulkan loader library without the
    // optional `vulkaninfo` CLI; let the post-install worker handshake verify
    // the actual hardware Vulkan devices via `ggml-vulkan`.
    Some(("Vulkan GPU".to_owned(), None))
}

fn parse_vulkaninfo_summary(stdout: &str) -> Option<(String, Option<String>)> {
    struct Entry {
        name: String,
        driver: Option<String>,
        discrete: bool,
        cpu: bool,
    }

    let mut entries: Vec<Entry> = Vec::new();
    let mut current: Option<Entry> = None;

    let flush = |slot: &mut Option<Entry>, out: &mut Vec<Entry>| {
        if let Some(entry) = slot.take()
            && !entry.name.is_empty()
            && !entry.cpu
            && !is_software_vulkan_device(&entry.name)
        {
            out.push(entry);
        }
    };

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.starts_with("GPU") && line.ends_with(':') {
            flush(&mut current, &mut entries);
            current = Some(Entry {
                name: String::new(),
                driver: None,
                discrete: false,
                cpu: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "deviceName" => entry.name = value.to_owned(),
            "deviceType" => {
                if value.contains("DISCRETE_GPU") {
                    entry.discrete = true;
                } else if value.contains("TYPE_CPU") {
                    entry.cpu = true;
                }
            }
            "driverInfo" if !value.is_empty() => entry.driver = Some(value.to_owned()),
            "driverVersion" if entry.driver.is_none() && !value.is_empty() => {
                entry.driver = Some(value.to_owned());
            }
            _ => {}
        }
    }
    flush(&mut current, &mut entries);

    entries
        .iter()
        .find(|entry| entry.discrete)
        .or_else(|| entries.first())
        .map(|entry| (entry.name.clone(), entry.driver.clone()))
}

/// Built-in status reported on Apple Silicon macOS builds compiled with
/// Whisper Metal in-process (no separate runtime download needed).
pub fn built_in_metal_status() -> GpuRuntimeStatus {
    GpuRuntimeStatus {
        id: "whisper-metal".to_owned(),
        label: "Apple Metal (built-in)".to_owned(),
        backend: "metal".to_owned(),
        platform_supported: true,
        state: "built_in".to_owned(),
        available_version: Some(format!("{APP_VERSION}-metal")),
        installed_version: Some(format!("{APP_VERSION}-metal")),
        download_bytes: 0,
        installed_bytes: 0,
        disk_bytes: 0,
        downloadable: false,
        can_remove: false,
        compatible_gpu_detected: Some(true),
        detected_gpu: Some("Apple Silicon GPU".to_owned()),
        min_driver_version: None,
        supported_devices: vec!["Apple Silicon Macs (Metal)".to_owned()],
        detail: Some("Built into Yap for macOS — no extra download required.".to_owned()),
        signing_summary: Some("Included in signed Yap app bundle".to_owned()),
    }
}

/// Selects the best GPU runtime status for the current host and acceleration
/// state. Skips all GPU hardware probing when `probe_hardware` is false
/// (CPU-only mode).
pub fn select_runtime_for_host(
    app_data_dir: &Path,
    probe_hardware: bool,
    cached_adapter: Option<(&str, &str, Option<&str>)>,
) -> Result<GpuRuntimeStatus, String> {
    if yap_core::speech::compiled_whisper_gpu_backend() == Some("metal") {
        return Ok(built_in_metal_status());
    }

    // If a local staging manifest override is active, show that runtime.
    if let Some(override_id) = manifest_override_id() {
        let probed = if !probe_hardware {
            None
        } else if let Some((backend, name, driver)) = cached_adapter
            && ((override_id == WHISPER_CUDA_ID && backend == "cuda")
                || (override_id == WHISPER_VULKAN_ID && backend == "vulkan"))
        {
            Some(Some((name.to_owned(), driver.map(str::to_owned))))
        } else if override_id == WHISPER_VULKAN_ID {
            Some(probe_vulkan_gpu())
        } else {
            Some(probe_nvidia_gpu())
        };
        let probed_ref = probed
            .as_ref()
            .map(|opt| opt.as_ref().map(|(n, d)| (n.as_str(), d.as_deref())));
        return status_for(app_data_dir, &override_id, probed_ref);
    }

    // Prefer an already-installed, external, or damaged runtime so the user can
    // see its storage/status or repair/remove it even in CPU-only mode.
    for id in ALL_RUNTIME_IDS {
        if !matches!(
            inspect_installed(app_data_dir, id),
            InstalledRuntimeState::NotInstalled
        ) {
            let probed = if !probe_hardware {
                None
            } else if let Some((backend, name, driver)) = cached_adapter
                && ((*id == WHISPER_CUDA_ID && backend == "cuda")
                    || (*id == WHISPER_VULKAN_ID && backend == "vulkan"))
            {
                Some(Some((name.to_owned(), driver.map(str::to_owned))))
            } else if *id == WHISPER_VULKAN_ID {
                Some(probe_vulkan_gpu())
            } else {
                Some(probe_nvidia_gpu())
            };
            let probed_ref = probed
                .as_ref()
                .map(|opt| opt.as_ref().map(|(n, d)| (n.as_str(), d.as_deref())));
            return status_for(app_data_dir, id, probed_ref);
        }
    }

    if !probe_hardware {
        return status_for(app_data_dir, WHISPER_CUDA_ID, None);
    }

    // No runtime installed yet: probe NVIDIA first (CUDA), then Vulkan
    // (AMD / Intel / NVIDIA fallback).
    let nvidia = match cached_adapter {
        Some(("cuda", name, driver)) => Some((name.to_owned(), driver.map(str::to_owned))),
        _ => probe_nvidia_gpu(),
    };
    if let Some((name, driver)) = nvidia {
        let cuda_status = status_for(
            app_data_dir,
            WHISPER_CUDA_ID,
            Some(Some((name.as_str(), driver.as_deref()))),
        )?;
        // If CUDA is supported/compatible (or downloadable), offer CUDA first.
        if cuda_status.compatible_gpu_detected != Some(false) {
            return Ok(cuda_status);
        }
        // NVIDIA GPU has an older driver than CUDA 13 requires; fall back to
        // Vulkan if a Vulkan runtime is downloadable, otherwise report the
        // CUDA driver-version detail clearly.
        if let Some((vk_name, vk_driver)) = probe_vulkan_gpu() {
            let vk_status = status_for(
                app_data_dir,
                WHISPER_VULKAN_ID,
                Some(Some((vk_name.as_str(), vk_driver.as_deref()))),
            )?;
            if vk_status.downloadable {
                return Ok(vk_status);
            }
        }
        return Ok(cuda_status);
    }

    let vulkan = match cached_adapter {
        Some(("vulkan", name, driver)) => Some((name.to_owned(), driver.map(str::to_owned))),
        _ => probe_vulkan_gpu(),
    };
    let vulkan_ref = vulkan.as_ref().map(|(n, d)| (n.as_str(), d.as_deref()));
    status_for(app_data_dir, WHISPER_VULKAN_ID, Some(vulkan_ref))
}

/// User-facing summary returned to Settings UI for managing optional GPU runtimes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuRuntimeStatus {
    pub id: String,
    pub label: String,
    pub backend: String,
    pub platform_supported: bool,
    /// `"not_installed"`, `"installed"`, `"update_available"`, `"damaged"`, `"external"`, or `"unavailable"`.
    pub state: String,
    pub available_version: Option<String>,
    pub installed_version: Option<String>,
    pub download_bytes: u64,
    pub installed_bytes: u64,
    pub disk_bytes: u64,
    pub downloadable: bool,
    pub can_remove: bool,
    pub compatible_gpu_detected: Option<bool>,
    pub detected_gpu: Option<String>,
    pub min_driver_version: Option<String>,
    pub supported_devices: Vec<String>,
    pub detail: Option<String>,
    pub signing_summary: Option<String>,
}

pub fn status_for(
    app_data_dir: &Path,
    id: &str,
    probed_gpu: Option<Option<(&str, Option<&str>)>>,
) -> Result<GpuRuntimeStatus, String> {
    let loaded = load_manifest(id)?;
    let installed = inspect_installed(app_data_dir, id);

    let Some((manifest, allow_local_urls)) = loaded else {
        return Ok(GpuRuntimeStatus {
            id: id.to_owned(),
            label: "GPU runtime".to_owned(),
            backend: "none".to_owned(),
            platform_supported: false,
            state: "unavailable".to_owned(),
            available_version: None,
            installed_version: None,
            download_bytes: 0,
            installed_bytes: 0,
            disk_bytes: 0,
            downloadable: false,
            can_remove: false,
            compatible_gpu_detected: None,
            detected_gpu: None,
            min_driver_version: None,
            supported_devices: Vec::new(),
            detail: Some("No optional GPU runtime is defined for this platform yet.".to_owned()),
            signing_summary: None,
        });
    };

    let platform_supported =
        manifest.platform == std::env::consts::OS && manifest.arch == std::env::consts::ARCH;
    let detected_gpu = probed_gpu
        .and_then(|gpu| gpu)
        .map(|(name, _)| name.to_owned());
    let detected_driver = probed_gpu.and_then(|gpu| gpu).and_then(|(_, drv)| drv);
    let no_gpu_found = matches!(probed_gpu, Some(None));
    let compat_err = if no_gpu_found {
        let msg = match manifest.backend.as_str() {
            "cuda" => "No compatible NVIDIA GPU detected.",
            "vulkan" => "No compatible Vulkan GPU detected.",
            _ => "No compatible GPU detected.",
        };
        Some(msg.to_owned())
    } else {
        manifest
            .check_compatibility(
                std::env::consts::OS,
                std::env::consts::ARCH,
                APP_VERSION,
                detected_driver,
            )
            .err()
    };
    let compatible_gpu_detected = probed_gpu.map(|gpu| gpu.is_some() && compat_err.is_none());
    let downloadable =
        platform_supported && compat_err.is_none() && manifest.is_downloadable(allow_local_urls);
    let signing_summary = Some(match &manifest.signing.third_party_signer {
        Some(third_party) => format!(
            "Worker signed by {}; CUDA libraries signed by {}",
            manifest.signing.worker_signer, third_party
        ),
        None => format!("Signed by {}", manifest.signing.worker_signer),
    });

    match installed {
        InstalledRuntimeState::External { path } => Ok(GpuRuntimeStatus {
            id: manifest.id,
            label: manifest.label,
            backend: manifest.backend,
            platform_supported,
            state: "external".to_owned(),
            available_version: downloadable.then_some(manifest.version),
            installed_version: Some("dev".to_owned()),
            download_bytes: manifest.download_bytes,
            installed_bytes: manifest.installed_bytes,
            disk_bytes: 0,
            downloadable: false,
            can_remove: false,
            compatible_gpu_detected,
            detected_gpu,
            min_driver_version: (!manifest.min_driver_version.is_empty())
                .then_some(manifest.min_driver_version),
            supported_devices: manifest.supported_devices,
            detail: Some(format!(
                "Using local worker from {WORKER_PATH_ENV} ({})",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(WORKER_EXE)
            )),
            signing_summary,
        }),
        InstalledRuntimeState::Installed {
            manifest: installed_manifest,
            disk_bytes,
            ..
        } => {
            let update_available = downloadable && installed_manifest.version != manifest.version;
            let state = if update_available {
                "update_available"
            } else {
                "installed"
            };
            let detail = if let Some(err) = compat_err {
                Some(err)
            } else if update_available {
                Some(format!(
                    "Version {} is available (installed {}).",
                    manifest.version, installed_manifest.version
                ))
            } else {
                None
            };
            Ok(GpuRuntimeStatus {
                id: manifest.id,
                label: manifest.label,
                backend: manifest.backend,
                platform_supported,
                state: state.to_owned(),
                available_version: Some(manifest.version),
                installed_version: Some(installed_manifest.version),
                download_bytes: manifest.download_bytes,
                installed_bytes: if manifest.installed_bytes > 0 {
                    manifest.installed_bytes
                } else {
                    installed_manifest.installed_bytes
                },
                disk_bytes,
                downloadable,
                can_remove: true,
                compatible_gpu_detected,
                detected_gpu,
                min_driver_version: (!installed_manifest.min_driver_version.is_empty())
                    .then_some(installed_manifest.min_driver_version),
                supported_devices: installed_manifest.supported_devices,
                detail,
                signing_summary,
            })
        }
        InstalledRuntimeState::Damaged { reason, disk_bytes } => Ok(GpuRuntimeStatus {
            id: manifest.id,
            label: manifest.label,
            backend: manifest.backend,
            platform_supported,
            state: "damaged".to_owned(),
            available_version: downloadable.then_some(manifest.version),
            installed_version: None,
            download_bytes: manifest.download_bytes,
            installed_bytes: manifest.installed_bytes,
            disk_bytes,
            downloadable,
            can_remove: true,
            compatible_gpu_detected,
            detected_gpu,
            min_driver_version: (!manifest.min_driver_version.is_empty())
                .then_some(manifest.min_driver_version),
            supported_devices: manifest.supported_devices,
            detail: Some(format!("{reason}. Reinstall or remove to use CPU only.")),
            signing_summary,
        }),
        InstalledRuntimeState::NotInstalled => {
            let detail = if !platform_supported {
                Some(format!(
                    "Optional {} runtime is for {}/{} only.",
                    manifest.backend.to_ascii_uppercase(),
                    manifest.platform,
                    manifest.arch
                ))
            } else if let Some(err) = compat_err {
                Some(err)
            } else if !downloadable {
                Some(
                    "Optional GPU runtime download is not published for this build yet.".to_owned(),
                )
            } else {
                None
            };
            Ok(GpuRuntimeStatus {
                id: manifest.id,
                label: manifest.label,
                backend: manifest.backend,
                platform_supported,
                state: if platform_supported {
                    "not_installed".to_owned()
                } else {
                    "unavailable".to_owned()
                },
                available_version: downloadable.then_some(manifest.version),
                installed_version: None,
                download_bytes: manifest.download_bytes,
                installed_bytes: manifest.installed_bytes,
                disk_bytes: 0,
                downloadable,
                can_remove: false,
                compatible_gpu_detected,
                detected_gpu,
                min_driver_version: (!manifest.min_driver_version.is_empty())
                    .then_some(manifest.min_driver_version),
                supported_devices: manifest.supported_devices,
                detail,
                signing_summary,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    static TEST_COUNTER: AtomicUsize = AtomicUsize::new(1);

    fn temp_root(name: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("yap-gpu-rt-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha256_bytes(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    fn build_test_package(
        dir: &Path,
        version: &str,
        files: &[(&str, &[u8])],
        url_override: Option<String>,
    ) -> (PathBuf, RuntimeManifest) {
        let zip_path = dir.join(format!("pkg-{version}.zip"));
        {
            let mut zip = zip::ZipWriter::new(File::create(&zip_path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            for (name, data) in files {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        let (download_bytes, zip_hash) = download::sha256_file(&zip_path).unwrap();
        let mut required_files = Vec::new();
        let mut installed_bytes = 0_u64;
        for (name, data) in files {
            let base = Path::new(name).file_name().unwrap().to_str().unwrap();
            if base == "NVIDIA-CUDA-LICENSE.txt" {
                continue;
            }
            installed_bytes += data.len() as u64;
            required_files.push(RuntimeFileEntry {
                name: base.to_owned(),
                bytes: data.len() as u64,
                sha256: sha256_bytes(data),
                signer: Some("Test".to_owned()),
            });
        }
        let file_url = url_override.unwrap_or_else(|| {
            let normalized = zip_path.to_string_lossy().replace('\\', "/");
            format!("file:///{}", normalized.trim_start_matches('/'))
        });
        let manifest = RuntimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            id: WHISPER_CUDA_ID.to_owned(),
            label: "Whisper NVIDIA CUDA runtime".to_owned(),
            version: version.to_owned(),
            backend: "cuda".to_owned(),
            platform: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            protocol_version: PROTOCOL_VERSION,
            supported_devices: vec!["NVIDIA RTX".to_owned()],
            min_driver_version: "580.00".to_owned(),
            min_app_version: APP_VERSION.to_owned(),
            max_app_version: None,
            download_url: file_url,
            download_bytes,
            installed_bytes,
            sha256: zip_hash,
            executable: WORKER_EXE.to_owned(),
            required_files,
            signing: SigningInfo {
                worker_signer: "Yap".to_owned(),
                third_party_signer: Some("NVIDIA Corporation".to_owned()),
                license_file: Some("NVIDIA-CUDA-LICENSE.txt".to_owned()),
                redistribution_note: "Test".to_owned(),
            },
        };
        (zip_path, manifest)
    }

    #[test]
    fn manifest_validation_rejects_bad_urls_and_cpu_onnx_libraries() {
        let dir = temp_root("validate");
        let (_, mut manifest) = build_test_package(
            &dir,
            "1.0.0",
            &[(WORKER_EXE, b"worker-bin"), ("cublas64_13.dll", b"cublas")],
            Some("http://example.com/runtime.zip".to_owned()),
        );
        assert!(manifest.validate(false).is_err());
        assert!(manifest.validate(true).is_err());

        manifest.download_url =
            "https://github.com/codyrowland/yap/releases/download/v0.2.7/rt.zip".to_owned();
        assert!(manifest.validate(false).is_ok());

        manifest.required_files.push(RuntimeFileEntry {
            name: "onnxruntime.dll".to_owned(),
            bytes: 3,
            sha256: sha256_bytes(b"bad"),
            signer: None,
        });
        let err = manifest.validate(false).unwrap_err();
        assert!(err.contains("ONNX/Sherpa"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compatibility_checks_app_and_driver_versions() {
        let dir = temp_root("compat");
        let (_, mut manifest) = build_test_package(
            &dir,
            "1.0.0",
            &[(WORKER_EXE, b"worker")],
            Some("https://example.com/rt.zip".to_owned()),
        );
        manifest.min_app_version = "0.2.7".to_owned();
        manifest.max_app_version = Some("0.3.0".to_owned());
        manifest.min_driver_version = "580.00".to_owned();

        assert!(
            manifest
                .check_compatibility(
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    "0.2.7",
                    Some("595.71")
                )
                .is_ok()
        );
        assert!(
            manifest
                .check_compatibility(
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    "0.2.6",
                    Some("595.71")
                )
                .is_err()
        );
        assert!(
            manifest
                .check_compatibility(
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                    "0.3.1",
                    Some("595.71")
                )
                .is_err()
        );
        let err = manifest
            .check_compatibility(
                std::env::consts::OS,
                std::env::consts::ARCH,
                "0.2.7",
                Some("566.36"),
            )
            .unwrap_err();
        assert!(err.contains("580.00"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_install_upgrade_rollback_and_removal_preserve_cpu_models() {
        let root = temp_root("lifecycle");
        let app_data = root.join("app-data");
        let models_dir = app_data.join("models");
        fs::create_dir_all(&models_dir).unwrap();
        let cpu_model = models_dir.join("ggml-base.bin");
        fs::write(&cpu_model, b"cpu-weights-untouched").unwrap();

        // 1. Fresh install v1 over local HTTP server.
        let (v1_zip, mut v1_manifest) = build_test_package(
            &root,
            "0.2.7-cuda13.1",
            &[
                (WORKER_EXE, b"worker-v1"),
                ("cublas64_13.dll", b"cublas-v1"),
                ("NVIDIA-CUDA-LICENSE.txt", b"license"),
            ],
            None,
        );
        let zip_bytes = fs::read(&v1_zip).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0_u8; 1024];
            let _ = stream.read(&mut req_buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                zip_bytes.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&zip_bytes).unwrap();
        });
        v1_manifest.download_url = format!("http://{addr}/runtime.zip");

        let mut phases = Vec::new();
        let mut swapped = false;
        let installed = install_runtime(
            &app_data,
            &v1_manifest,
            true,
            &AtomicBool::new(false),
            |phase| phases.push(phase),
            || swapped = true,
            |activated| {
                assert!(activated.join(WORKER_EXE).is_file());
                assert!(activated.join("NVIDIA-CUDA-LICENSE.txt").is_file());
                Ok(())
            },
        )
        .unwrap();
        server.join().unwrap();
        assert!(swapped);
        assert_eq!(installed.version, "0.2.7-cuda13.1");
        assert!(phases.contains(&InstallPhase::Verifying));
        assert!(phases.contains(&InstallPhase::Activating));

        // Verify offline restart detection & deep hash verification.
        match inspect_installed(&app_data, WHISPER_CUDA_ID) {
            InstalledRuntimeState::Installed { path, manifest, .. } => {
                assert_eq!(manifest.version, "0.2.7-cuda13.1");
                assert!(path.is_file());
                verify_directory_hashes(path.parent().unwrap(), &manifest).unwrap();
            }
            other => panic!("expected Installed, got {other:?}"),
        }

        // 2. Upgrade to v2 where post-activation probe fails -> automatic rollback to v1!
        let (_, v2_manifest) = build_test_package(
            &root,
            "0.2.7-cuda13.2",
            &[
                (WORKER_EXE, b"worker-v2-broken"),
                ("cublas64_13.dll", b"cublas-v2"),
            ],
            None,
        );
        let err = install_runtime(
            &app_data,
            &v2_manifest,
            true,
            &AtomicBool::new(false),
            |_| {},
            || {},
            |_| Err("simulated missing DLL during handshake".to_owned()),
        )
        .unwrap_err();
        assert!(err.contains("rolled back"), "{err}");

        // Confirm v1 is still intact and verified!
        let rt_dir = runtime_dir(&app_data, WHISPER_CUDA_ID);
        assert_eq!(fs::read(rt_dir.join(WORKER_EXE)).unwrap(), b"worker-v1");
        assert!(!previous_dir(&rt_dir).exists());
        assert!(!staging_dir(&rt_dir).exists());

        // 3. Successful upgrade to v2.
        install_runtime(
            &app_data,
            &v2_manifest,
            true,
            &AtomicBool::new(false),
            |_| {},
            || {},
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            fs::read(rt_dir.join(WORKER_EXE)).unwrap(),
            b"worker-v2-broken"
        );

        // 4a. Same-size content corruption is caught by deep SHA-256 verification.
        fs::write(rt_dir.join("cublas64_13.dll"), b"corrupted").unwrap();
        assert!(verify_directory_hashes(&rt_dir, &v2_manifest).is_err());

        // 4b. Truncated/size-mismatched DLL -> inspect_installed reports Damaged and resolver returns None.
        fs::write(rt_dir.join("cublas64_13.dll"), b"cut").unwrap();
        assert!(matches!(
            inspect_installed(&app_data, WHISPER_CUDA_ID),
            InstalledRuntimeState::Damaged { .. }
        ));
        assert!(resolve_verified_worker_binary(&app_data, WHISPER_CUDA_ID).is_none());

        // 5. Removal cleans up runtime and never touches CPU models.
        remove_runtime(&app_data, WHISPER_CUDA_ID).unwrap();
        assert_eq!(
            inspect_installed(&app_data, WHISPER_CUDA_ID),
            InstalledRuntimeState::NotInstalled
        );
        assert_eq!(fs::read(&cpu_model).unwrap(), b"cpu-weights-untouched");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancelled_and_tampered_installs_leave_no_partial_artifacts() {
        let root = temp_root("cancel-tamper");
        let app_data = root.join("app-data");
        let (_, manifest) = build_test_package(
            &root,
            "0.2.7-cuda13.1",
            &[(WORKER_EXE, b"worker-bytes")],
            None,
        );

        // Cancelled before download starts.
        let err = install_runtime(
            &app_data,
            &manifest,
            true,
            &AtomicBool::new(true),
            |_| {},
            || {},
            |_| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err, "Cancelled");
        assert!(!runtime_dir(&app_data, WHISPER_CUDA_ID).exists());
        assert!(!partial_archive_path(&app_data, WHISPER_CUDA_ID).exists());

        // Tampered file hash inside manifest fails verification before activation.
        let mut bad_manifest = manifest;
        bad_manifest.required_files[0].sha256 = "0".repeat(64);
        let err = install_runtime(
            &app_data,
            &bad_manifest,
            true,
            &AtomicBool::new(false),
            |_| {},
            || panic!("before_swap must not run on tampered files"),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(!runtime_dir(&app_data, WHISPER_CUDA_ID).exists());
        assert!(!staging_dir(&runtime_dir(&app_data, WHISPER_CUDA_ID)).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_space_check_rejects_impossible_requirement() {
        let root = temp_root("disk");
        if available_disk_bytes(&root).is_some() {
            let err = check_disk_space(&root, u64::MAX).unwrap_err();
            assert!(err.contains("Not enough free disk space"), "{err}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_nvidia_smi_summary_and_blocks_install_without_compatible_gpu() {
        assert_eq!(
            parse_nvidia_smi_summary("NVIDIA GeForce RTX 3080, 595.71\n"),
            Some((
                "NVIDIA GeForce RTX 3080".to_owned(),
                Some("595.71".to_owned())
            ))
        );
        assert_eq!(parse_nvidia_smi_summary(""), None);

        let root = temp_root("gpu-probe");
        let status_no_gpu = status_for(&root, WHISPER_CUDA_ID, Some(None)).unwrap();
        assert_eq!(status_no_gpu.compatible_gpu_detected, Some(false));
        assert!(!status_no_gpu.downloadable);
        assert!(
            status_no_gpu
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("No compatible NVIDIA GPU"))
        );

        let status_old_driver = status_for(
            &root,
            WHISPER_CUDA_ID,
            Some(Some(("NVIDIA GeForce RTX 3080", Some("566.36")))),
        )
        .unwrap();
        assert_eq!(status_old_driver.compatible_gpu_detected, Some(false));
        assert!(!status_old_driver.downloadable);
        assert!(
            status_old_driver
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("580.00"))
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "requires packaged GPU runtime manifest (YAP_GPU_RUNTIME_MANIFEST), Whisper model, and synthetic PCM"]
    fn real_packaged_runtime_installs_runs_isolated_without_cuda_path_and_removes_cleanly() {
        use std::process::{Command, Stdio};
        use std::sync::Arc;
        use yap_core::{Acceleration, SpeechConfig};

        use crate::gpu_worker::{
            CpuLoader, ProcessGuard, SpawnedProcess, WorkerConfig, WorkerManager,
            WorkerSpeechProvider,
        };

        struct ChildGuard(Option<std::process::Child>);
        impl ProcessGuard for ChildGuard {
            fn exit_reason(&mut self) -> Option<String> {
                let status = self.0.as_mut()?.try_wait().ok()??;
                Some(format!("worker exited ({status})"))
            }
            fn kill(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        let (manifest, allow_local) = load_manifest(WHISPER_CUDA_ID)
            .expect("load_manifest")
            .expect("manifest must exist");
        let model_path = PathBuf::from(
            std::env::var("YAP_TEST_WHISPER_MODEL").expect("set YAP_TEST_WHISPER_MODEL"),
        );
        let pcm_path = PathBuf::from(
            std::env::var("YAP_TEST_SYNTHETIC_PCM").expect("set YAP_TEST_SYNTHETIC_PCM"),
        );
        let pcm_bytes = fs::read(&pcm_path).expect("read PCM");
        let samples: Vec<f32> = pcm_bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();

        let root = temp_root("real-pkg-e2e");
        let app_data = root.join("app-data");
        let models_dir = app_data.join("models");
        fs::create_dir_all(&models_dir).unwrap();
        let sentinel_cpu_model = models_dir.join("cpu-sentinel.bin");
        fs::write(&sentinel_cpu_model, b"keep-cpu-models-intact").unwrap();

        // Build a stripped PATH containing NO CUDA Toolkit folders so the worker
        // must load cublas64_*.dll / cublasLt64_*.dll exclusively from its own
        // isolated runtime folder.
        let stripped_path: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|raw| {
                std::env::split_paths(&raw)
                    .filter(|entry| {
                        let lower = entry.to_string_lossy().to_ascii_lowercase();
                        !lower.contains("nvidia gpu computing toolkit")
                            && !lower.contains("\\cuda\\")
                    })
                    .collect()
            })
            .unwrap_or_default();

        let make_spawner = {
            let stripped = stripped_path.clone();
            move || -> crate::gpu_worker::Spawner {
                let stripped = stripped.clone();
                Arc::new(move |bin, dir| {
                    let mut paths = vec![dir.to_path_buf()];
                    paths.extend(stripped.iter().cloned());
                    let joined = std::env::join_paths(paths).map_err(|e| e.to_string())?;
                    let mut cmd = Command::new(bin);
                    cmd.current_dir(dir)
                        .env("PATH", joined)
                        .env_remove("CUDA_PATH")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
                    let stdin = child.stdin.take().ok_or("no stdin")?;
                    let stdout = child.stdout.take().ok_or("no stdout")?;
                    Ok(SpawnedProcess {
                        stdin: Box::new(stdin),
                        stdout: Box::new(stdout),
                        guard: Box::new(ChildGuard(Some(child))),
                    })
                })
            }
        };

        // 1. Install packaged runtime with real isolated probe.
        let exe_name = manifest.executable.clone();
        let probe_spawner = make_spawner();
        install_runtime(
            &app_data,
            &manifest,
            allow_local,
            &AtomicBool::new(false),
            |_| {},
            || {},
            |activated_dir| {
                let bin = activated_dir.join(&exe_name);
                let probe = WorkerManager::new(
                    Arc::new(move || Some(bin.clone())),
                    Arc::clone(&probe_spawner),
                    WorkerConfig::default(),
                );
                let handshake = probe.probe().map_err(|e| e.message())?;
                probe.stop();
                assert_eq!(handshake.backend, "cuda");
                assert!(!handshake.adapters.is_empty());
                Ok(())
            },
        )
        .expect("packaged runtime install and isolated probe must succeed");

        // 2. Verify offline restart discovery + real CUDA transcription without CUDA_PATH.
        let app_data_for_resolver = app_data.clone();
        let manager = Arc::new(WorkerManager::new(
            Arc::new(move || {
                resolve_verified_worker_binary(&app_data_for_resolver, WHISPER_CUDA_ID)
            }),
            make_spawner(),
            WorkerConfig::default(),
        ));
        let cpu_loader: CpuLoader = Arc::new(|cfg, lang| yap_core::load_local_config(cfg, lang));
        let config = SpeechConfig::local_with_acceleration(model_path, Acceleration::Auto, None);
        let (mut provider, key) = WorkerSpeechProvider::load(
            Arc::clone(&manager),
            &config,
            Some("en"),
            cpu_loader,
            &AtomicBool::new(false),
        )
        .expect("load whisper on installed CUDA runtime");
        assert_eq!(key.backend, "cuda");
        let transcript = provider
            .transcribe(&samples, &AtomicBool::new(false))
            .expect("transcribe on isolated CUDA runtime");
        assert!(
            transcript.text.to_lowercase().contains("player health"),
            "unexpected transcript: {}",
            transcript.text
        );
        let status = manager.status();
        assert_eq!(status.active_backend, "cuda");
        assert!(status.verified);
        drop(provider);
        manager.stop();

        // 3. Remove runtime -> CPU models untouched, worker_installed becomes false.
        remove_runtime(&app_data, WHISPER_CUDA_ID).expect("remove runtime");
        assert!(!manager.worker_installed());
        assert_eq!(
            fs::read(&sentinel_cpu_model).unwrap(),
            b"keep-cpu-models-intact"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn builtin_manifests_cover_windows_and_linux_cuda_and_vulkan() {
        let win_cuda = builtin_manifest_for_target(WHISPER_CUDA_ID, "windows", "x86_64").unwrap();
        assert_eq!(win_cuda.backend, "cuda");
        assert_eq!(win_cuda.executable, "yap-gpu-worker.exe");

        let lin_cuda = builtin_manifest_for_target(WHISPER_CUDA_ID, "linux", "x86_64").unwrap();
        assert_eq!(lin_cuda.backend, "cuda");
        assert_eq!(lin_cuda.executable, "yap-gpu-worker");

        let win_vk = builtin_manifest_for_target(WHISPER_VULKAN_ID, "windows", "x86_64").unwrap();
        assert_eq!(win_vk.backend, "vulkan");
        assert!(win_vk.signing.third_party_signer.is_none());

        let lin_vk = builtin_manifest_for_target(WHISPER_VULKAN_ID, "linux", "x86_64").unwrap();
        assert_eq!(lin_vk.backend, "vulkan");
        assert_eq!(lin_vk.executable, "yap-gpu-worker");

        let win_sherpa = builtin_manifest_for_target(SHERPA_CUDA_ID, "windows", "x86_64").unwrap();
        assert_eq!(win_sherpa.backend, "cuda");
        assert_eq!(win_sherpa.executable, "yap-gpu-worker.exe");

        let lin_sherpa = builtin_manifest_for_target(SHERPA_CUDA_ID, "linux", "x86_64").unwrap();
        assert_eq!(lin_sherpa.backend, "cuda");
        assert_eq!(lin_sherpa.executable, "yap-gpu-worker");

        assert!(builtin_manifest_for_target(WHISPER_CUDA_ID, "macos", "aarch64").is_none());
        assert!(builtin_manifest_for_target(SHERPA_CUDA_ID, "macos", "aarch64").is_none());
    }

    #[test]
    fn parses_vulkaninfo_summary_prefers_discrete_and_rejects_software_cpu() {
        let sample = "\
Devices:
========
GPU0:
\tdeviceType         = PHYSICAL_DEVICE_TYPE_CPU
\tdeviceName         = llvmpipe (LLVM 17.0.6, 256 bits)
\tdriverInfo         = Mesa 24.0.0
GPU1:
\tdeviceType         = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
\tdeviceName         = Intel(R) UHD Graphics 770
\tdriverVersion      = 31.0.101.5186
GPU2:
\tdeviceType         = PHYSICAL_DEVICE_TYPE_DISCRETE_GPU
\tdeviceName         = AMD Radeon RX 7900 XTX
\tdriverInfo         = Mesa 24.1.0 (RADV NAVI31)
";
        let (name, driver) = parse_vulkaninfo_summary(sample).unwrap();
        assert_eq!(name, "AMD Radeon RX 7900 XTX");
        assert_eq!(driver.as_deref(), Some("Mesa 24.1.0 (RADV NAVI31)"));

        let cpu_only = "\
Devices:
========
GPU0:
\tdeviceType         = PHYSICAL_DEVICE_TYPE_CPU
\tdeviceName         = SwiftShader Device (Subzero)
";
        assert!(parse_vulkaninfo_summary(cpu_only).is_none());

        let igpu_only = "\
Devices:
========
GPU0:
\tdeviceType         = PHYSICAL_DEVICE_TYPE_INTEGRATED_GPU
\tdeviceName         = Intel(R) Iris(R) Xe Graphics
\tdriverVersion      = 31.0.101.5186
";
        let (igpu_name, igpu_drv) = parse_vulkaninfo_summary(igpu_only).unwrap();
        assert_eq!(igpu_name, "Intel(R) Iris(R) Xe Graphics");
        assert_eq!(igpu_drv.as_deref(), Some("31.0.101.5186"));
    }

    #[test]
    fn resolve_any_verified_worker_finds_vulkan_when_cuda_is_absent() {
        let root = temp_root("resolve-any");
        let app_data = root.join("appdata");
        let (_, mut manifest) = build_test_package(
            &root,
            "0.2.7-vulkan",
            &[(WORKER_EXE, b"fake-vulkan-worker-binary")],
            None,
        );
        manifest.id = WHISPER_VULKAN_ID.to_owned();
        manifest.backend = "vulkan".to_owned();
        manifest.min_driver_version = String::new();
        manifest.signing.third_party_signer = None;
        manifest.signing.license_file = None;

        install_runtime(
            &app_data,
            &manifest,
            true,
            &AtomicBool::new(false),
            |_| {},
            || {},
            |_| Ok(()),
        )
        .unwrap();

        let found = resolve_any_verified_worker_binary(&app_data).unwrap();
        assert!(found.to_string_lossy().contains(WHISPER_VULKAN_ID));
        let status = select_runtime_for_host(&app_data, false, None).unwrap();
        assert_eq!(status.id, WHISPER_VULKAN_ID);
        assert_eq!(status.backend, "vulkan");
        assert_eq!(status.state, "installed");
        let _ = fs::remove_dir_all(&root);
    }
}

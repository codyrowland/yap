use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tauri::{AppHandle, Emitter, Manager, State};
use yap_app::gpu_runtime::{self, GpuRuntimeStatus, InstallPhase, SHERPA_CUDA_ID};
use yap_app::models;
use yap_app::settings::Settings;
use yap_app::speech::Acceleration;

use super::models::ModelProgress;
use crate::dictation::Engines;
use crate::state::{ModelDownloadState, SessionState, SharedSettings, lock};

fn app_data_dir(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path().app_data_dir().map_err(|error| error.to_string())
}

#[tauri::command]
pub fn gpu_runtime_status(
    app: AppHandle,
    engines: State<'_, Engines>,
    settings: State<'_, SharedSettings>,
) -> Result<GpuRuntimeStatus, String> {
    let data_dir = app_data_dir(&app)?;
    let current = settings.get();
    let acceleration = current.acceleration;
    let selected_model = current
        .local_model_path
        .as_deref()
        .and_then(|path| models::for_path(Path::new(path)));

    if selected_model.is_some_and(models::uses_llama_server) {
        let backend = yap_app::llama_asr::preferred_gpu_spec()
            .map(|spec| spec.kind.as_str().to_owned())
            .unwrap_or_else(|| "cpu".to_owned());
        let installed = yap_app::llama_asr::preferred_gpu_spec()
            .is_some_and(|spec| yap_app::llama_asr::runtime_installed(&data_dir, spec.kind));
        return Ok(GpuRuntimeStatus {
            id: format!("llama-{backend}"),
            label: format!("llama.cpp {} runtime", backend.to_ascii_uppercase()),
            backend: backend.clone(),
            platform_supported: yap_app::llama_asr::preferred_gpu_spec().is_some(),
            state: if installed {
                "built_in".to_owned()
            } else {
                "unavailable".to_owned()
            },
            available_version: Some(yap_app::llama_asr::RUNTIME_VERSION.to_owned()),
            installed_version: installed.then(|| yap_app::llama_asr::RUNTIME_VERSION.to_owned()),
            download_bytes: 0,
            installed_bytes: 0,
            disk_bytes: 0,
            downloadable: false,
            can_remove: false,
            compatible_gpu_detected: installed.then_some(true),
            detected_gpu: None,
            min_driver_version: None,
            supported_devices: vec![
                "AMD, Intel, NVIDIA (Vulkan) or Apple Silicon (Metal)".to_owned(),
            ],
            detail: Some(if installed {
                format!(
                    "Uses the lightweight llama-server {} runtime installed with this model.",
                    backend.to_ascii_uppercase()
                )
            } else {
                "Download the model in Settings to install its llama-server runtime.".to_owned()
            }),
            signing_summary: None,
        });
    }

    let uses_sherpa_cuda = selected_model.is_some_and(models::supports_sherpa_cuda);

    if uses_sherpa_cuda {
        if acceleration == Acceleration::Cpu {
            return gpu_runtime::status_for(&data_dir, SHERPA_CUDA_ID, None);
        }
        let accel = engines.acceleration_status();
        if let Some(adapter) = accel.adapters.first()
            && adapter.backend == "cuda"
        {
            return gpu_runtime::status_for(
                &data_dir,
                SHERPA_CUDA_ID,
                Some(Some((
                    adapter.name.as_str(),
                    adapter.driver_version.as_deref(),
                ))),
            );
        }
        let probed = gpu_runtime::probe_nvidia_gpu();
        let probed_ref = probed
            .as_ref()
            .map(|(name, driver)| (name.as_str(), driver.as_deref()));
        return gpu_runtime::status_for(&data_dir, SHERPA_CUDA_ID, Some(probed_ref));
    }

    if acceleration == Acceleration::Cpu {
        // CPU-only mode skips GPU hardware probing completely.
        return gpu_runtime::select_runtime_for_host(&data_dir, false, None);
    }

    let accel = engines.acceleration_status();
    let cached = accel.adapters.first().map(|adapter| {
        (
            adapter.backend.as_str(),
            adapter.name.as_str(),
            adapter.driver_version.as_deref(),
        )
    });
    gpu_runtime::select_runtime_for_host(&data_dir, true, cached)
}

/// Downloads, verifies, extracts into a staging folder, atomically activates,
/// and probes an optional GPU runtime. Progress is emitted on
/// `"model-download-progress"` using the event id `runtime:<id>`.
#[tauri::command]
pub fn install_gpu_runtime(
    id: String,
    app: AppHandle,
    session: State<'_, SessionState>,
    downloads: State<'_, ModelDownloadState>,
) -> Result<(), String> {
    if !lock(&session)?.idle() {
        return Err("Cannot install a GPU runtime while dictating".to_owned());
    }
    let Some((manifest, allow_local_urls)) = gpu_runtime::load_manifest(&id)? else {
        return Err("Unknown GPU runtime".to_owned());
    };
    if !manifest.is_downloadable(allow_local_urls) {
        return Err("Optional GPU runtime download is not published for this build yet".to_owned());
    }
    if manifest.backend == "cuda" {
        let Some((_, driver)) = gpu_runtime::probe_nvidia_gpu() else {
            return Err("No compatible NVIDIA GPU was detected on this computer".to_owned());
        };
        manifest.check_compatibility(
            std::env::consts::OS,
            std::env::consts::ARCH,
            gpu_runtime::APP_VERSION,
            driver.as_deref(),
        )?;
    } else if manifest.backend == "vulkan" {
        let Some((_, driver)) = gpu_runtime::probe_vulkan_gpu() else {
            return Err("No compatible Vulkan GPU was detected on this computer".to_owned());
        };
        manifest.check_compatibility(
            std::env::consts::OS,
            std::env::consts::ARCH,
            gpu_runtime::APP_VERSION,
            driver.as_deref(),
        )?;
    }

    let data_dir = app_data_dir(&app)?;
    let event_id = format!("runtime:{id}");
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut active = lock(&downloads)?;
        if active.is_some() {
            return Err("Another download is already in progress".to_owned());
        }
        *active = Some((event_id.clone(), Arc::clone(&cancelled)));
    }

    let total = manifest.download_bytes.max(1);
    let downloads = Arc::clone(downloads.inner());
    std::thread::spawn(move || {
        let mut last_percent = 0;
        let app_for_swap = app.clone();
        let data_for_probe = data_dir.clone();
        let exe_for_probe = manifest.executable.clone();
        let min_driver = manifest.min_driver_version.clone();

        let result = gpu_runtime::install_runtime(
            &data_dir,
            &manifest,
            allow_local_urls,
            &cancelled,
            |phase| match phase {
                InstallPhase::Downloading { downloaded, total } => {
                    let percent = downloaded.saturating_mul(100) / total.max(1);
                    if percent > last_percent {
                        last_percent = percent;
                        let _ = app.emit(
                            "model-download-progress",
                            ModelProgress {
                                id: event_id.clone(),
                                downloaded,
                                total,
                                state: "downloading",
                                error: None,
                            },
                        );
                    }
                }
                InstallPhase::Verifying => {
                    let _ = app.emit(
                        "model-download-progress",
                        ModelProgress {
                            id: event_id.clone(),
                            downloaded: total,
                            total,
                            state: "verifying",
                            error: None,
                        },
                    );
                }
                InstallPhase::Activating => {
                    let _ = app.emit(
                        "model-download-progress",
                        ModelProgress {
                            id: event_id.clone(),
                            downloaded: total,
                            total,
                            state: "activating",
                            error: None,
                        },
                    );
                }
            },
            || {
                // Stop any running worker before swapping files on Windows.
                crate::dictation::unload(&app_for_swap);
            },
            |activated_dir| {
                let handshake =
                    Engines::probe_runtime_dir(&data_for_probe, activated_dir, &exe_for_probe)?;
                if handshake.backend != "cpu" && handshake.adapters.is_empty() {
                    return Err(format!(
                        "No compatible {} GPU adapter was detected by the worker",
                        handshake.backend.to_ascii_uppercase()
                    ));
                }
                if !min_driver.is_empty()
                    && let Some(driver) = handshake
                        .adapters
                        .first()
                        .and_then(|adapter| adapter.driver_version.as_deref())
                    && gpu_runtime::compare_dotted_versions(driver, &min_driver)
                        == std::cmp::Ordering::Less
                {
                    return Err(format!(
                        "Detected NVIDIA driver {driver} is older than required {min_driver}"
                    ));
                }
                Ok(())
            },
        );

        let (state, error) = match result {
            Ok(_) => ("ready", None),
            Err(error) if error == "Cancelled" => ("cancelled", None),
            Err(error) => ("error", Some(error)),
        };
        super::models::log_download(&event_id, state, error.as_deref());
        if let Ok(mut active) = downloads.lock() {
            *active = None;
        }
        if state == "ready" {
            let settings = Settings::clone(&app.state::<SharedSettings>().get());
            crate::dictation::preload(&app, &settings);
        }
        let _ = app.emit(
            "model-download-progress",
            ModelProgress {
                id: event_id,
                downloaded: 0,
                total,
                state,
                error,
            },
        );
    });
    Ok(())
}

/// Removes an installed or damaged optional GPU runtime without touching CPU
/// models or settings, then returns active dictation to CPU if needed.
#[tauri::command]
pub fn remove_gpu_runtime(
    id: String,
    app: AppHandle,
    session: State<'_, SessionState>,
    downloads: State<'_, ModelDownloadState>,
) -> Result<(), String> {
    if !lock(&session)?.idle() {
        return Err("Cannot remove a GPU runtime while dictating".to_owned());
    }
    if let Some((active_id, _)) = lock(&downloads)?.as_ref()
        && active_id == &format!("runtime:{id}")
    {
        return Err("Cancel the runtime download before removing it".to_owned());
    }

    let data_dir = app_data_dir(&app)?;
    crate::dictation::unload(&app);
    gpu_runtime::remove_runtime(&data_dir, &id)?;
    crate::logfile::write(&format!("gpu runtime removed: {id}"));

    let settings = Settings::clone(&app.state::<SharedSettings>().get());
    crate::dictation::preload(&app, &settings);
    Ok(())
}

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use yap_app::models::{self, Family};
use yap_app::settings::{Engine, Settings};

use crate::config;
use crate::state::{ModelDownloadState, SessionState, SharedSettings, lock};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LocalModel {
    id: &'static str,
    family: Family,
    label: &'static str,
    note: &'static str,
    bytes: u64,
    /// Set once downloaded; this is what `localModelPath` stores.
    path: Option<String>,
    /// False when the model cannot run in this build or on this computer.
    available: bool,
    /// Why the model is unavailable, shown in place of its note.
    unavailable_reason: Option<&'static str>,
}

/// Why `model` cannot run on a computer with this OS and arch, if it can't.
fn unavailable_reason(model: &models::Model, os: &str, arch: &str) -> Option<&'static str> {
    if !model.family.available() {
        Some("Not included in this build")
    } else if models::uses_llama_server(model) && !yap_app::llama_asr::supported_on(os, arch) {
        Some(if os == "macos" {
            "Needs a Mac with Apple Silicon (M1 or later)"
        } else {
            "Not available on this computer"
        })
    } else {
        None
    }
}

fn unavailable_here(model: &models::Model) -> Option<&'static str> {
    unavailable_reason(model, std::env::consts::OS, std::env::consts::ARCH)
}

pub(super) fn local_models(app: &AppHandle) -> Result<Vec<LocalModel>, String> {
    let directory = config::models_path(app)?;
    Ok(models::MODELS
        .iter()
        .map(|model| LocalModel {
            id: model.id,
            family: model.family,
            label: model.label,
            note: model.note,
            bytes: model.bytes,
            path: models::installed(model, &directory).then(|| {
                models::path(model, &directory)
                    .to_string_lossy()
                    .into_owned()
            }),
            available: unavailable_here(model).is_none(),
            unavailable_reason: unavailable_here(model),
        })
        .collect())
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ModelProgress {
    pub id: String,
    pub downloaded: u64,
    pub total: u64,
    pub state: &'static str,
    pub error: Option<String>,
}

/// Logs how a download ended. Errors from the HTTP client can end with the
/// download URL, which may carry a signed token, so that part is dropped.
pub(super) fn log_download(id: &str, state: &str, error: Option<&str>) {
    match error {
        Some(error) => {
            let error = error.split(" for url ").next().unwrap_or_default();
            crate::logfile::write(&format!("download {id}: {state}: {error}"));
        }
        None => crate::logfile::write(&format!("download {id}: {state}")),
    }
}

#[tauri::command]
pub fn download_model(
    id: String,
    app: AppHandle,
    downloads: State<'_, ModelDownloadState>,
) -> Result<(), String> {
    let model = models::model(&id).ok_or("Unknown model")?;
    if let Some(reason) = unavailable_here(model) {
        return Err(format!("{}: {reason}", models::display_name(model)));
    }

    let directory = config::models_path(&app)?;
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?;
    let cancelled = Arc::new(AtomicBool::new(false));
    {
        let mut active = lock(&downloads)?;
        if active.is_some() {
            return Err("A model download is already in progress".to_owned());
        }
        *active = Some((id.clone(), Arc::clone(&cancelled)));
    }

    let downloads = Arc::clone(downloads.inner());
    std::thread::spawn(move || {
        // GGUF multimodal models (e.g. Cohere Transcribe 2.0) also need the
        // lightweight pinned llama-server runtime (~28-31 MB) unpacked alongside them.
        let mut extra_specs = Vec::new();
        if models::uses_llama_server(model) {
            if let Some(gpu_spec) = yap_app::llama_asr::preferred_gpu_spec()
                && !yap_app::llama_asr::runtime_installed(&app_data_dir, gpu_spec.kind)
            {
                extra_specs.push(gpu_spec);
            }
            if let Some(cpu_spec) = yap_app::llama_asr::cpu_spec()
                && !extra_specs.iter().any(|s| s.kind == cpu_spec.kind)
                && !yap_app::llama_asr::runtime_installed(&app_data_dir, cpu_spec.kind)
            {
                extra_specs.push(cpu_spec);
            }
        }
        let extra_bytes: u64 = extra_specs.iter().map(|spec| spec.bytes).sum();
        let total_bytes = model.bytes.saturating_add(extra_bytes);

        let mut last_percent = 0;
        let mut completed_prefix = 0_u64;
        let mut emit_progress = |downloaded: u64| {
            let percent = downloaded.saturating_mul(100) / total_bytes.max(1);
            if percent > last_percent {
                last_percent = percent;
                let _ = app.emit(
                    "model-download-progress",
                    ModelProgress {
                        id: id.clone(),
                        downloaded,
                        total: total_bytes,
                        state: "downloading",
                        error: None,
                    },
                );
            }
        };

        let mut runtime_err: Option<String> = None;
        for spec in extra_specs {
            let prefix = completed_prefix;
            match yap_app::llama_asr::ensure_runtime(&app_data_dir, spec, &cancelled, |bytes| {
                emit_progress(prefix.saturating_add(bytes));
            }) {
                Ok(_) => completed_prefix = completed_prefix.saturating_add(spec.bytes),
                Err(error) => {
                    runtime_err = Some(error);
                    break;
                }
            }
        }

        let (state, error) = if let Some(error) = runtime_err {
            if cancelled.load(Ordering::Relaxed) || error == "Cancelled" {
                ("cancelled", None)
            } else {
                ("error", Some(error))
            }
        } else {
            let prefix = completed_prefix;
            match models::download(model, &directory, &cancelled, |downloaded| {
                emit_progress(prefix.saturating_add(downloaded));
            }) {
                Ok(_) => ("ready", None),
                Err(error) if error.is_cancelled() => ("cancelled", None),
                Err(error) => ("error", Some(error.to_string())),
            }
        };
        log_download(&id, state, error.as_deref());
        if let Ok(mut active) = downloads.lock() {
            *active = None;
        }
        let _ = app.emit(
            "model-download-progress",
            ModelProgress {
                id,
                downloaded: 0,
                total: total_bytes,
                state,
                error,
            },
        );
    });
    Ok(())
}

#[tauri::command]
pub fn cancel_model_download(
    id: String,
    downloads: State<'_, ModelDownloadState>,
) -> Result<(), String> {
    if let Some((current, cancelled)) = lock(&downloads)?.as_ref()
        && current == &id
    {
        cancelled.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Deletes a downloaded model. If it was the selected model, the selection
/// is cleared (and dictation will ask for a model).
#[tauri::command]
pub fn delete_model(
    id: String,
    app: AppHandle,
    session: State<'_, SessionState>,
) -> Result<(), String> {
    let model = models::model(&id).ok_or("Unknown model")?;
    let directory = config::models_path(&app)?;
    let path = models::path(model, &directory)
        .to_string_lossy()
        .into_owned();
    if !lock(&session)?.idle() {
        return Err("Cannot delete a model while dictating".to_owned());
    }

    let settings = Settings::clone(&app.state::<SharedSettings>().get());
    if settings.local_model_path.as_deref() == Some(path.as_str()) {
        if settings.engine == Engine::Local {
            return Err("Choose another model before deleting the one in use".to_owned());
        }
        config::apply(
            &app,
            session.inner(),
            Settings {
                local_model_path: None,
                ..settings
            },
        )?;
    }
    // Release the model if it is still loaded, so its files can be deleted.
    crate::dictation::unload(&app);
    models::remove(model, &directory).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn open_models_folder(app: AppHandle) -> Result<(), String> {
    let directory = config::models_path(&app)?;
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    std::process::Command::new(crate::platform::FILE_MANAGER)
        .arg(directory)
        .spawn()
        .map(drop)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_macs_are_refused_only_the_llama_server_models() {
        let refused = |os, arch| -> Vec<&str> {
            models::MODELS
                .iter()
                .filter(|model| {
                    model.family.available() && unavailable_reason(model, os, arch).is_some()
                })
                .map(|model| model.id)
                .collect()
        };
        assert_eq!(
            refused("macos", "x86_64"),
            ["cohere-transcribe-2.0", "qwen3-asr-1.7b"]
        );
        assert!(refused("macos", "aarch64").is_empty());
        assert!(refused("windows", "x86_64").is_empty());
        assert!(refused("linux", "x86_64").is_empty());
    }
}

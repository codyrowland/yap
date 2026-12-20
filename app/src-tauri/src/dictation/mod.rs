//! The dictation pipeline: talk key → record → transcribe → insert.

mod engines;
mod history;
mod insert;
mod keys;
mod live;
mod transcribe;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tauri::{AppHandle, Emitter, Manager, State};
use yap_app::coordinator::Settings as JobSettings;

use crate::overlay::{self, Overlay};
use crate::platform::FieldWatch;
use crate::state::{Session, SessionState, SharedSettings, Target, lock};
use crate::{audio, talk_key_state};

pub use engines::{Engines, preload, shutdown, start_worker_reaper, unload};
pub use insert::insert_transcript;
pub use keys::run_talk_key_events;
pub use live::LiveState;

/// Tells the settings window (and onboarding) what happened.
pub fn notify(app: &AppHandle, message: impl Into<String>) {
    let message = message.into();
    crate::logfile::write(&format!("notice: {message}"));
    let _ = app.emit_to("main", "dictation-preview", message);
}

pub fn begin_recording(
    session: &SessionState,
    app: &AppHandle,
    destination: Option<Target>,
    verifier: Option<&Arc<Mutex<FieldWatch>>>,
) -> Result<u64, String> {
    let mut session = lock(session)?;
    if !session.idle() {
        return Err("Dictation is already active or exiting".to_owned());
    }

    // Read under the session lock: settings only change while it is held.
    let settings = app.state::<SharedSettings>().get();
    let job = JobSettings {
        microphone_index: settings.microphone_index,
        speech: settings.speech_config()?,
        remote_api_key_env: settings.remote_api_key_env.clone(),
        language: settings.language_code(),
    };
    let index = job.microphone_index;
    let streaming = job
        .speech
        .streams()
        .then(|| (job.speech.clone(), job.language.clone()));
    let id = session
        .coordinator
        .start(job, destination.clone(), Instant::now())
        .ok_or("Dictation is already active")?;
    // Only another app's field needs watching; Yap's own window checks its
    // field itself when the text arrives.
    if let Some(verifier) = verifier {
        match &destination {
            Some(Target::Yap) => lock(verifier)?.cancel(),
            Some(Target::App(field)) => lock(verifier)?.capture(id, Some(field.clone())),
            None => lock(verifier)?.capture(id, None),
        }
    }

    let capture = match app.state::<audio::MicrophoneState>().start(index) {
        Ok(capture) => capture,
        Err(error) => {
            session.coordinator.fail(id);
            if let Some(verifier) = verifier {
                lock(verifier)?.cancel();
            }
            return Err(error);
        }
    };
    let microphone = &capture.microphone;
    let mismatch = match settings.microphone_name.as_deref() {
        Some(expected) if expected != microphone.name => {
            format!("; settings expect \"{expected}\"")
        }
        _ => String::new(),
    };
    crate::logfile::write(&format!(
        "recording {id} started: \"{}\" ({}){mismatch}",
        microphone.name, microphone.details
    ));
    let tap = capture.tap();
    session.capture = Some(capture);
    if settings.mute_while_recording {
        session.muted = crate::speakers::mute(app);
    }

    drop(session);
    overlay::track_recording(app, id);
    if let Some((speech, language)) = streaming {
        live::start(app, id, speech, language, tap);
    }
    Ok(id)
}

/// Runs the transcript through the clean-up model. Any failure keeps the
/// original words: clean-up must never lose a dictation.
async fn polish(app: &AppHandle, text: String, cancelled: &Arc<AtomicBool>) -> String {
    overlay::show(app, Overlay::Polishing);
    let original = text.clone();
    let style = app.state::<SharedSettings>().get().cleanup_style();
    let cleaned =
        tauri::async_runtime::spawn_blocking(move || crate::assistant::clean(&text, style))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
    match cleaned {
        Ok(cleaned) if !cancelled.load(Ordering::Relaxed) => cleaned,
        Ok(_) => original,
        Err(error) => {
            notify(app, format!("Inserted without clean-up: {error}"));
            original
        }
    }
}

// Only the coordinator holds a successful transcript. Completion notices
// must never carry dictated text into the error or diagnostic channel.
#[derive(Debug, PartialEq, Eq)]
enum Stopped {
    Ready,
    Silent,
    Discarded,
}

async fn stop_recording(
    session: State<'_, SessionState>,
    app: AppHandle,
    expected: u64,
) -> Result<Stopped, String> {
    let session = Arc::clone(session.inner());
    let (id, capture, muted, cancelled, cleanup, replacements) = {
        let mut session = lock(&session)?;
        let id = session
            .coordinator
            .active_id()
            .ok_or("No recording is active")?;
        if expected != id {
            return Ok(Stopped::Discarded);
        }
        let cancelled = session
            .coordinator
            .cancel_flag(id)
            .ok_or("No recording is active")?;
        let capture = session.capture.take().ok_or("No recording is active")?;
        let settings = app.state::<SharedSettings>().get();
        (
            id,
            capture,
            session.muted.take(),
            cancelled,
            settings.cleanup_enabled,
            settings.replacements.clone(),
        )
    };
    drop(muted);
    let released_at = Instant::now();
    let recording = capture.stop();
    // A recording that hit the length limit is still transcribed: the limit
    // ends it, like releasing the key.
    let normalized = recording
        .as_ref()
        .ok()
        .map(audio::Recording::normalized_16k);
    let (request, audio) = {
        let mut session = lock(&session)?;
        if !session.coordinator.is_active(id) || cancelled.load(Ordering::Relaxed) {
            return Ok(Stopped::Discarded);
        }

        let recording = match recording {
            Ok(recording) => recording,
            Err(error) => {
                session.coordinator.fail(id);
                return Err(error);
            }
        };
        let normalized = normalized.unwrap_or_default();
        let seconds = recording.samples.len() as f32 / recording.sample_rate.max(1) as f32;
        crate::logfile::write(&format!(
            "recording {id} stopped ({seconds:.1}s, {})",
            audio::describe_level(&normalized)
        ));
        if !audio::meaningful_audio(&normalized) {
            crate::logfile::write(&format!("recording {id}: no meaningful audio"));
            session.coordinator.release(id, None, released_at);
            return Ok(Stopped::Silent);
        }

        let Some(request) = session.coordinator.release(id, Some(seconds), released_at) else {
            return Err("Recording timed out".to_owned());
        };
        let raw = request
            .settings
            .speech
            .streams()
            .then_some((recording.samples, recording.sample_rate));
        (request, transcribe::Audio { normalized, raw })
    };
    let (engine, model) = yap_app::settings::describe_speech(&request.settings.speech);
    overlay::show(&app, Overlay::Transcribing { engine, model });

    let transcribe_started = Instant::now();
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_app = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        transcribe::run(&worker_app, &request, audio, &worker_cancelled)
    })
    .await;
    let transcribe_ms = transcribe_started.elapsed().as_millis();
    let result = match result {
        Ok(result) => result,
        Err(error) => Err(error.to_string()),
    };
    match &result {
        Ok(text) => crate::logfile::write(&format!(
            "transcribed {id} ({} words)",
            text.split_whitespace().count()
        )),
        Err(error) => crate::logfile::write(&format!("transcription {id} failed: {error}")),
    }
    let mut cleanup_ms = 0_u128;
    let result = match result {
        Ok(text) if cleanup && yap_app::cleanup::worth_cleaning(&text) => {
            let cleanup_started = Instant::now();
            let polished = polish(&app, text, &cancelled).await;
            cleanup_ms = cleanup_started.elapsed().as_millis();
            Ok(polished)
        }
        other => other,
    };
    if result.is_ok() {
        crate::logfile::write(&format!(
            "timing {id}: transcribe={transcribe_ms}ms cleanup={cleanup_ms}ms release_to_transcript={}ms",
            released_at.elapsed().as_millis()
        ));
    }
    let result = result.map(|text| yap_app::replacements::apply(&text, &replacements));
    let mut session = lock(&session)?;
    finish_transcription(&mut session, id, result)
}

fn finish_transcription(
    session: &mut Session,
    id: u64,
    result: Result<String, String>,
) -> Result<Stopped, String> {
    if !session.coordinator.is_active(id) {
        return Ok(Stopped::Discarded);
    }

    match result {
        Ok(text) => session
            .coordinator
            .transcript(id, text, Instant::now())
            .then_some(Stopped::Ready)
            .ok_or_else(|| "Transcription was empty or timed out".to_owned()),
        Err(error) => {
            session.coordinator.fail(id);
            Err(error)
        }
    }
}

pub fn cancel_recording(app: &AppHandle, expected: Option<u64>) -> Result<(), String> {
    let state = app.state::<SessionState>();
    let mut session = lock(&state)?;
    let id = expected
        .or_else(|| session.coordinator.active_id())
        .ok_or("No active recording")?;
    if !session.coordinator.cancel(id) {
        return Err("Recording is no longer active".to_owned());
    }
    let capture = session.capture.take();
    let muted = session.muted.take();
    talk_key_state::finish();
    app.state::<LiveState>().clear();
    if let Ok(verifier) = app.state::<Arc<Mutex<FieldWatch>>>().lock() {
        verifier.cancel();
    }
    drop(session);
    drop(capture);
    drop(muted);
    overlay::hide(app);
    notify(app, "Cancelled");
    Ok(())
}

fn fail(app: &AppHandle, message: String) {
    if let Ok(verifier) = app.state::<Arc<Mutex<FieldWatch>>>().lock() {
        verifier.cancel();
    }
    talk_key_state::finish();
    if message == "Cancelled" {
        return;
    }
    if message == "No meaningful audio" {
        overlay::hide(app);
    } else {
        overlay::flash(
            app,
            Overlay::Error {
                message: message.clone(),
            },
        );
    }
    notify(app, message);
}

#[cfg(test)]
mod tests {
    use super::*;
    use yap_app::coordinator::Decision;
    use yap_app::speech::SpeechConfig;

    #[test]
    fn cancellation_on_either_side_of_completion_never_returns_transcript_text() {
        let mut session = Session::new();
        let settings = JobSettings {
            microphone_index: 0,
            speech: SpeechConfig::local("test.bin".into()),
            remote_api_key_env: None,
            language: None,
        };
        let now = Instant::now();
        let first = session
            .coordinator
            .start(settings.clone(), Some(Target::Yap), now)
            .unwrap();
        session.coordinator.release(first, Some(1.0), now).unwrap();
        let notice = finish_transcription(&mut session, first, Ok("private words".into()));
        assert!(session.coordinator.cancel(first));
        assert_eq!(notice, Ok(Stopped::Ready));
        assert_eq!(
            session.coordinator.begin_insert(first, true),
            Decision::None
        );

        let next = session
            .coordinator
            .start(settings, Some(Target::Yap), now)
            .unwrap();
        assert_eq!(
            finish_transcription(&mut session, first, Ok("late private words".into())),
            Ok(Stopped::Discarded)
        );
        assert!(session.coordinator.is_active(next));
    }
}

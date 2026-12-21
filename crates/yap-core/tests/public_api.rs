use yap_core::{Acceleration, LocalEngine, SpeechConfig, SpeechError, models};

#[test]
fn local_paths_select_the_correct_provider_without_loading_weights() {
    for model in &models::MODELS {
        let path = models::path(model, std::path::Path::new("models"));
        let config = SpeechConfig::local(path.clone());
        assert_eq!(config.streams(), model.family.streaming());
        let SpeechConfig::Local {
            engine,
            model_id,
            artifact,
            acceleration,
            gpu_device,
        } = config
        else {
            panic!("local path produced a remote configuration");
        };
        assert_eq!(model_id, model.id);
        assert_eq!(artifact, path);
        assert_eq!(acceleration, Acceleration::Cpu);
        assert_eq!(gpu_device, None);
        let expected = if models::uses_llama_server(model) {
            LocalEngine::LlamaServer
        } else {
            match model.family {
                models::Family::Whisper => LocalEngine::Whisper,
                models::Family::Qwen3Asr => LocalEngine::LlamaServer,
                models::Family::Nemotron => LocalEngine::SherpaStreaming,
                models::Family::Parakeet
                | models::Family::FluidVoice
                | models::Family::Cohere
                | models::Family::Moonshine => LocalEngine::SherpaOffline,
            }
        };
        assert_eq!(engine, expected);
    }
}

#[test]
fn local_with_acceleration_preserves_preference_and_device() {
    let config = SpeechConfig::local_with_acceleration(
        "models/ggml-small.bin".into(),
        Acceleration::Gpu,
        Some(1),
    );
    let SpeechConfig::Local {
        engine,
        model_id,
        acceleration,
        gpu_device,
        ..
    } = config
    else {
        panic!("expected local config");
    };
    assert_eq!(engine, LocalEngine::Whisper);
    assert_eq!(model_id, "small");
    assert_eq!(acceleration, Acceleration::Gpu);
    assert_eq!(gpu_device, Some(1));

    // Previously installed retired models keep resolving to their engine.
    assert!(matches!(
        SpeechConfig::local("models/parakeet-tdt-0.6b-v3".into()),
        SpeechConfig::Local {
            engine: LocalEngine::SherpaOffline,
            ..
        }
    ));
    assert!(matches!(
        SpeechConfig::local("models/ggml-base.bin".into()),
        SpeechConfig::Local {
            engine: LocalEngine::Whisper,
            ..
        }
    ));
}

#[test]
fn missing_model_returns_typed_error_without_any_credentials() {
    let error = yap_core::load_local("missing/model.bin", None)
        .err()
        .expect("missing model should error");
    #[cfg(feature = "local-whisper")]
    assert!(matches!(error, SpeechError::ModelNotFound(_)), "{error:?}");
    #[cfg(not(feature = "local-whisper"))]
    assert!(
        matches!(error, SpeechError::ModelUnavailable(_)),
        "{error:?}"
    );
}

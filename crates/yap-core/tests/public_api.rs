use yap_core::{LocalEngine, SpeechConfig, SpeechError, models};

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
        } = config
        else {
            panic!("local path produced a remote configuration");
        };
        assert_eq!(model_id, model.id);
        assert_eq!(artifact, path);
        let expected = match model.family {
            models::Family::Whisper => LocalEngine::Whisper,
            models::Family::Nemotron => LocalEngine::SherpaStreaming,
            models::Family::Parakeet | models::Family::Moonshine => LocalEngine::SherpaOffline,
        };
        assert_eq!(engine, expected);
    }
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

use yap_core::{SpeechConfig, models, speech};

#[test]
fn local_paths_select_the_correct_provider_without_loading_weights() {
    for model in &models::MODELS {
        let path = models::path(model, std::path::Path::new("models"));
        let config = SpeechConfig::local(path.clone());
        assert_eq!(config.streams(), model.family.streaming());
        let SpeechConfig::Local {
            adapter,
            model_id,
            artifact,
        } = config
        else {
            panic!("local path produced a remote configuration");
        };
        assert_eq!(model_id, model.id);
        assert_eq!(artifact, path);
        let expected = match model.family {
            models::Family::Whisper => speech::WHISPER_CPP,
            models::Family::Nemotron => speech::SHERPA_STREAMING,
            models::Family::Parakeet | models::Family::Moonshine => speech::SHERPA_OFFLINE,
        };
        assert_eq!(adapter, expected);
    }
}

#[test]
fn missing_model_returns_an_error_without_any_credentials() {
    assert!(yap_core::load_local("missing/model.bin", None).is_err());
}

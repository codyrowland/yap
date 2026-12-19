//! Yap Desktop credential store interface and Yap-scoped key naming.
//!
//! Existing Yap Desktop installations store API keys under `Yap/cloud/<provider>`,
//! `Yap/cloud/custom/<url>`, and `Yap/transcription/<url>` in the OS credential
//! store. Keeping those target names here preserves access to existing Yap keys
//! while keeping `yap-core` free of application-specific prefixes.

use yap_core::{CredentialKey, CredentialLookup, SpeechConfig, SpeechError, credentials};

/// Where Yap Desktop keeps API keys. Each OS implements this with its own
/// secret store; tests use an in-memory one.
pub trait CredentialStore: Send + Sync {
    fn read(&self, target: &str) -> Result<Option<String>, String>;
    fn write(&self, target: &str, secret: &str) -> Result<(), String>;
    fn delete(&self, target: &str) -> Result<(), String>;
}

/// Adapts Yap's [`CredentialStore`] to `yap_core`'s read-only [`CredentialLookup`].
pub struct YapCredentials<'a> {
    store: &'a dyn CredentialStore,
    legacy: Option<(CredentialKey, &'a str)>,
}

impl<'a> YapCredentials<'a> {
    pub fn new(
        store: &'a dyn CredentialStore,
        config: &SpeechConfig,
        env: Option<&'a str>,
    ) -> Self {
        let legacy = match (config, env) {
            (SpeechConfig::OpenAiCompatible { endpoint, .. }, Some(name)) => {
                credentials::remote_key(endpoint)
                    .ok()
                    .map(|key| (key, name))
            }
            _ => None,
        };
        Self { store, legacy }
    }
}

impl CredentialLookup for YapCredentials<'_> {
    fn lookup(&self, key: &CredentialKey) -> yap_core::Result<Option<String>> {
        let target = target_for_key(key);
        let saved = self
            .store
            .read(&target)
            .map_err(SpeechError::InvalidCredentials)?;
        if saved.is_none()
            && let Some((bound, name)) = &self.legacy
            && key == bound
        {
            return std::env::var(name)
                .ok()
                .filter(|token| !token.trim().is_empty())
                .map(Some)
                .ok_or_else(|| {
                    SpeechError::InvalidCredentials(format!(
                        "Save an API key or set the {name} environment variable"
                    ))
                });
        }
        Ok(saved)
    }
}

pub fn target_for_key(key: &CredentialKey) -> String {
    match key {
        CredentialKey::CloudProvider { provider } => format!("Yap/cloud/{provider}"),
        CredentialKey::CustomCloud { base_url } => format!("Yap/cloud/custom/{base_url}"),
        CredentialKey::RemoteEndpoint { endpoint } => format!("Yap/transcription/{endpoint}"),
    }
}

pub fn remote_target(endpoint: &str) -> Result<String, String> {
    let key = credentials::remote_key(endpoint).map_err(|error| error.to_string())?;
    Ok(target_for_key(&key))
}

/// One credential per cloud provider. The custom API's key is tied to its
/// base URL so switching URLs never sends an old key to a new host.
pub fn cloud_target(provider: &str, custom_base_url: &str) -> Result<String, String> {
    let key =
        credentials::cloud_key(provider, custom_base_url).map_err(|error| error.to_string())?;
    Ok(target_for_key(&key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_fallback_only_applies_to_its_endpoint() {
        struct Empty;
        impl CredentialStore for Empty {
            fn read(&self, _: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
            fn write(&self, _: &str, _: &str) -> Result<(), String> {
                unreachable!()
            }
            fn delete(&self, _: &str) -> Result<(), String> {
                unreachable!()
            }
        }
        let config = SpeechConfig::OpenAiCompatible {
            endpoint: "https://a.example".into(),
            model_id: "test".into(),
        };
        let lookup = YapCredentials::new(&Empty, &config, Some("CARGO_PKG_NAME"));
        assert_eq!(
            lookup
                .lookup(&credentials::remote_key("https://b.example").unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            lookup
                .lookup(&credentials::cloud_key("openai", "").unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            lookup
                .lookup(&credentials::remote_key("https://a.example/").unwrap())
                .unwrap()
                .as_deref(),
            Some(env!("CARGO_PKG_NAME"))
        );
    }

    #[test]
    fn preserves_existing_yap_credential_targets() {
        assert!(remote_target("file:///tmp/audio").is_err());
        assert_eq!(cloud_target("openai", "").unwrap(), "Yap/cloud/openai");
        assert_eq!(cloud_target("groq", "").unwrap(), "Yap/cloud/groq");
        assert_eq!(
            cloud_target("custom", "https://a.example/v1").unwrap(),
            "Yap/cloud/custom/https://a.example/v1"
        );
        assert_eq!(
            remote_target("https://a.example/v1/audio/transcriptions").unwrap(),
            "Yap/transcription/https://a.example/v1/audio/transcriptions"
        );
        assert!(cloud_target("unknown", "").is_err());
        assert!(cloud_target("custom", "").is_err());
    }
}

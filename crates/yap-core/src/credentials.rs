use crate::{Result, SpeechError};

/// Logical credential identifier for remote speech transcription.
///
/// Consuming applications map this key to their own credential namespace and
/// secret store rather than inheriting application-specific key names.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum CredentialKey {
    /// Hosted cloud transcription provider (e.g. `"openai"`, `"groq"`, `"fireworks"`).
    CloudProvider { provider: String },
    /// Custom OpenAI-compatible cloud API scoped to its normalized HTTP(S) base URL.
    CustomCloud { base_url: String },
    /// Self-hosted OpenAI-compatible transcription endpoint scoped to its normalized URL.
    RemoteEndpoint { endpoint: String },
}

/// Read-only credential lookup interface used during remote inference.
/// Consuming applications own credential storage, mutation, and key naming.
pub trait CredentialLookup: Send + Sync {
    fn lookup(&self, key: &CredentialKey) -> Result<Option<String>>;
}

/// Validates and normalizes an HTTP(S) URL without embedded credentials.
pub fn normalize_http_url(raw: &str) -> Result<String> {
    let url = reqwest::Url::parse(raw)
        .map_err(|_| SpeechError::InvalidConfig("Invalid transcription URL".to_owned()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(SpeechError::InvalidConfig(
            "Invalid transcription URL".to_owned(),
        ));
    }
    Ok(url.to_string())
}

/// Builds the logical credential key for a self-hosted transcription endpoint.
pub fn remote_key(endpoint: &str) -> Result<CredentialKey> {
    Ok(CredentialKey::RemoteEndpoint {
        endpoint: normalize_http_url(endpoint)?,
    })
}

/// Builds the logical credential key for a cloud transcription provider.
/// Custom API keys are scoped to their normalized base URL so switching URLs
/// never sends an old key to a new host.
pub fn cloud_key(provider: &str, custom_base_url: &str) -> Result<CredentialKey> {
    match crate::speech::cloud::provider(provider) {
        Some(provider) if provider.id == "custom" => {
            let base_url = normalize_http_url(custom_base_url.trim()).map_err(|_| {
                SpeechError::InvalidConfig("Enter a valid base URL for the custom API".to_owned())
            })?;
            Ok(CredentialKey::CustomCloud { base_url })
        }
        Some(provider) => Ok(CredentialKey::CloudProvider {
            provider: provider.id.to_owned(),
        }),
        None => Err(SpeechError::ModelUnavailable(
            "Unsupported cloud provider".to_owned(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_per_provider_and_per_url_without_app_prefix() {
        assert!(matches!(
            remote_key("file:///tmp/audio"),
            Err(SpeechError::InvalidConfig(_))
        ));
        assert_eq!(
            cloud_key("openai", "").unwrap(),
            CredentialKey::CloudProvider {
                provider: "openai".to_owned(),
            }
        );
        assert_eq!(
            cloud_key("groq", "").unwrap(),
            CredentialKey::CloudProvider {
                provider: "groq".to_owned(),
            }
        );
        assert!(matches!(
            cloud_key("unknown", ""),
            Err(SpeechError::ModelUnavailable(_))
        ));
        assert!(matches!(
            cloud_key("custom", ""),
            Err(SpeechError::InvalidConfig(_))
        ));
        assert_ne!(
            cloud_key("custom", "https://a.example/v1").unwrap(),
            cloud_key("custom", "https://b.example/v1").unwrap()
        );
        assert_ne!(
            remote_key("https://a.example/v1/audio/transcriptions").unwrap(),
            remote_key("https://b.example/v1/audio/transcriptions").unwrap()
        );
    }
}

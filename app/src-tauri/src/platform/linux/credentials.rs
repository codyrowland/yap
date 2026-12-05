use yap_app::credential_store::CredentialStore;

use super::NOT_YET;

pub struct Unavailable;

pub fn store() -> &'static dyn CredentialStore {
    &Unavailable
}

impl CredentialStore for Unavailable {
    fn read(&self, _target: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn write(&self, _target: &str, _secret: &str) -> Result<(), String> {
        Err(format!("Saving API keys {NOT_YET}"))
    }

    fn delete(&self, _target: &str) -> Result<(), String> {
        Ok(())
    }
}

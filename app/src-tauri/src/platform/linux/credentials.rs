use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbus::Path;
use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::{Connection, Proxy};
use dbus::message::MatchRule;
use yap_app::credential_store::CredentialStore;

const SERVICE: &str = "Yap";
const SECRETS: &str = "org.freedesktop.secrets";
const SERVICE_PATH: &str = "/org/freedesktop/secrets";
const DEFAULT_COLLECTION: &str = "/org/freedesktop/secrets/aliases/default";
const SERVICE_INTERFACE: &str = "org.freedesktop.Secret.Service";
const COLLECTION_INTERFACE: &str = "org.freedesktop.Secret.Collection";
const ITEM_INTERFACE: &str = "org.freedesktop.Secret.Item";
const PROMPT_INTERFACE: &str = "org.freedesktop.Secret.Prompt";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

type SecretValue = (Path<'static>, Vec<u8>, Vec<u8>, String);

pub struct SecretService;

pub fn store() -> &'static dyn CredentialStore {
    &SecretService
}

fn check_target(target: &str) -> Result<(), String> {
    if target.is_empty() || target.contains('\0') {
        return Err("Invalid credential target".to_owned());
    }

    Ok(())
}

struct Session {
    bus: Connection,
    path: Path<'static>,
}

impl Session {
    fn open() -> Result<Session, String> {
        let bus = Connection::new_session().map_err(|error| error.to_string())?;
        let (_, path): (Variant<Box<dyn RefArg>>, Path<'static>) = bus
            .with_proxy(SECRETS, SERVICE_PATH, CALL_TIMEOUT)
            .method_call(SERVICE_INTERFACE, "OpenSession", ("plain", Variant("")))
            .map_err(|error| error.to_string())?;
        Ok(Session { bus, path })
    }

    fn proxy<'a>(&'a self, path: &'a str) -> Proxy<'a, &'a Connection> {
        self.bus.with_proxy(SECRETS, path, CALL_TIMEOUT)
    }

    fn prompt(&self, prompt: Path<'static>) -> Result<(), String> {
        if &*prompt == "/" {
            return Ok(());
        }

        let outcome = Arc::new(Mutex::new(None));
        let completed = Arc::clone(&outcome);
        self.bus
            .add_match(
                MatchRule::new_signal(PROMPT_INTERFACE, "Completed").with_path(prompt.clone()),
                move |(), _, message| {
                    if let (Ok(dismissed), Ok(mut outcome)) =
                        (message.read1::<bool>(), completed.lock())
                    {
                        *outcome = Some(dismissed);
                    }
                    true
                },
            )
            .map_err(|error| error.to_string())?;
        self.proxy(&prompt)
            .method_call::<(), _, _, _>(PROMPT_INTERFACE, "Prompt", ("",))
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now() + PROMPT_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(dismissed) = outcome.lock().map_err(|error| error.to_string())?.take() {
                return if dismissed {
                    Err("The keyring prompt was dismissed".to_owned())
                } else {
                    Ok(())
                };
            }
            self.bus
                .process(Duration::from_millis(250))
                .map_err(|error| error.to_string())?;
        }
        Err("The keyring prompt timed out".to_owned())
    }

    fn unlock(&self, objects: Vec<Path<'static>>) -> Result<(), String> {
        let (_, prompt): (Vec<Path<'static>>, Path<'static>) = self
            .proxy(SERVICE_PATH)
            .method_call(SERVICE_INTERFACE, "Unlock", (objects,))
            .map_err(|error| error.to_string())?;
        self.prompt(prompt)
    }

    fn find(&self, target: &str) -> Result<Vec<Path<'static>>, String> {
        let (unlocked, locked): (Vec<Path<'static>>, Vec<Path<'static>>) = self
            .proxy(SERVICE_PATH)
            .method_call(SERVICE_INTERFACE, "SearchItems", (attributes(target),))
            .map_err(|error| error.to_string())?;
        if !locked.is_empty() {
            self.unlock(locked.clone())?;
        }

        Ok(unlocked.into_iter().chain(locked).collect())
    }
}

fn attributes(target: &str) -> HashMap<String, String> {
    HashMap::from([
        ("service".to_owned(), SERVICE.to_owned()),
        ("account".to_owned(), target.to_owned()),
    ])
}

impl CredentialStore for SecretService {
    fn write(&self, target: &str, secret: &str) -> Result<(), String> {
        check_target(target)?;
        if secret.is_empty() {
            return Err("Invalid credential length".to_owned());
        }

        let failed = |why: String| format!("Could not save credential in the keyring: {why}");
        let session = Session::open().map_err(failed)?;
        session
            .unlock(vec![Path::from(DEFAULT_COLLECTION)])
            .map_err(failed)?;
        let mut properties = PropMap::new();
        properties.insert(
            "org.freedesktop.Secret.Item.Label".to_owned(),
            Variant(Box::new(format!("{SERVICE}: {target}"))),
        );
        properties.insert(
            "org.freedesktop.Secret.Item.Attributes".to_owned(),
            Variant(Box::new(attributes(target))),
        );
        let value: SecretValue = (
            session.path.clone(),
            Vec::new(),
            secret.as_bytes().to_vec(),
            "text/plain".to_owned(),
        );
        let (_, prompt): (Path<'static>, Path<'static>) = session
            .proxy(DEFAULT_COLLECTION)
            .method_call(
                COLLECTION_INTERFACE,
                "CreateItem",
                (properties, value, true),
            )
            .map_err(|error| failed(error.to_string()))?;
        session.prompt(prompt).map_err(failed)
    }

    fn read(&self, target: &str) -> Result<Option<String>, String> {
        check_target(target)?;
        let failed = |why: String| format!("Could not read credential from the keyring: {why}");
        let session = Session::open().map_err(failed)?;
        let Some(item) = session.find(target).map_err(failed)?.into_iter().next() else {
            return Ok(None);
        };
        let ((_, _, value, _),): (SecretValue,) = session
            .proxy(&item)
            .method_call(ITEM_INTERFACE, "GetSecret", (session.path.clone(),))
            .map_err(|error| failed(error.to_string()))?;
        String::from_utf8(value)
            .map(Some)
            .map_err(|_| "Invalid credential in the keyring".to_owned())
    }

    fn delete(&self, target: &str) -> Result<(), String> {
        check_target(target)?;
        let failed = |why: String| format!("Could not remove credential from the keyring: {why}");
        let session = Session::open().map_err(failed)?;
        for item in session.find(target).map_err(failed)? {
            let (prompt,): (Path<'static>,) = session
                .proxy(&item)
                .method_call(ITEM_INTERFACE, "Delete", ())
                .map_err(|error| failed(error.to_string()))?;
            session.prompt(prompt).map_err(failed)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_credentials() {
        assert!(SecretService.write("bad\0target", "secret").is_err());
        assert!(SecretService.write("Yap/test", "").is_err());
    }

    #[test]
    #[ignore = "writes to the Secret Service keyring"]
    fn stores_reads_and_removes_credential() {
        let target = format!("Yap/test/{}", std::process::id());
        SecretService.write(&target, "test-secret").unwrap();
        assert_eq!(
            SecretService.read(&target).unwrap().as_deref(),
            Some("test-secret")
        );
        SecretService.write(&target, "replaced").unwrap();
        assert_eq!(
            SecretService.read(&target).unwrap().as_deref(),
            Some("replaced")
        );
        SecretService.delete(&target).unwrap();
        assert_eq!(SecretService.read(&target).unwrap(), None);
    }
}

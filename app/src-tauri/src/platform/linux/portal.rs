use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbus::Path;
use dbus::arg::{AppendAll, PropMap, RefArg, Variant};
use dbus::blocking::{Connection, Proxy};
use dbus::message::{MatchRule, Message};

pub const APP_ID: &str = "com.yap.desktop";
const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

static TOKENS: AtomicU64 = AtomicU64::new(0);

type Response = Arc<Mutex<Option<(u32, PropMap)>>>;

pub struct Portal {
    pub bus: Connection,
    sender: String,
}

fn token() -> String {
    format!("yap{}", TOKENS.fetch_add(1, Ordering::Relaxed))
}

pub fn text(results: &PropMap, key: &str) -> Option<String> {
    results.get(key)?.0.as_str().map(str::to_owned)
}

pub fn flag(results: &PropMap, key: &str) -> bool {
    results
        .get(key)
        .and_then(|value| value.0.as_u64())
        .is_some_and(|value| value != 0)
}

pub fn option(value: impl RefArg + 'static) -> Variant<Box<dyn RefArg>> {
    Variant(Box::new(value))
}

impl Portal {
    pub fn connect() -> Result<Portal, String> {
        let bus = Connection::new_session().map_err(|error| error.to_string())?;
        let sender = bus
            .unique_name()
            .to_string()
            .trim_start_matches(':')
            .replace('.', "_");
        let registered = bus
            .with_proxy(DESKTOP, DESKTOP_PATH, CALL_TIMEOUT)
            .method_call::<(), _, _, _>(
                "org.freedesktop.host.portal.Registry",
                "Register",
                (APP_ID, PropMap::new()),
            );
        if let Err(error) = registered {
            crate::logfile::write(&format!("portal: couldn't register {APP_ID}: {error}"));
        }

        Ok(Portal { bus, sender })
    }

    pub fn request<A: AppendAll>(
        &self,
        interface: &str,
        method: &str,
        args: A,
        mut options: PropMap,
        timeout: Duration,
    ) -> Result<(u32, PropMap), String> {
        let token = token();
        let path = format!("{DESKTOP_PATH}/request/{}/{token}", self.sender);
        options.insert("handle_token".to_owned(), option(token));
        let response: Response = Arc::new(Mutex::new(None));
        let answered = Arc::clone(&response);
        let rule = MatchRule::new_signal("org.freedesktop.portal.Request", "Response")
            .with_path(Path::from(path));
        let matched = self
            .bus
            .add_match(rule, move |(code, results): (u32, PropMap), _, _| {
                if let Ok(mut response) = answered.lock() {
                    *response = Some((code, results));
                }
                true
            })
            .map_err(|error| error.to_string())?;
        let mut message = Message::new_method_call(DESKTOP, DESKTOP_PATH, interface, method)?;
        message.append_all(args);
        let message = message.append1(options);
        let sent = self
            .bus
            .channel()
            .send_with_reply_and_block(message, CALL_TIMEOUT)
            .map_err(|error| format!("{method}: {error}"));
        let deadline = Instant::now() + timeout;
        let outcome = sent.and_then(|_| {
            loop {
                if let Some(answer) = response.lock().ok().and_then(|mut answer| answer.take()) {
                    break Ok(answer);
                }
                if Instant::now() > deadline {
                    break Err(format!("{method}: no answer from the desktop"));
                }
                if let Err(error) = self.bus.process(Duration::from_millis(50)) {
                    break Err(error.to_string());
                }
            }
        });
        let _ = self.bus.remove_match(matched);
        outcome
    }

    pub fn proxy(&self) -> Proxy<'_, &Connection> {
        self.bus.with_proxy(DESKTOP, DESKTOP_PATH, CALL_TIMEOUT)
    }

    pub fn create_session(&self, interface: &str) -> Result<Path<'static>, String> {
        let mut options = PropMap::new();
        options.insert("session_handle_token".to_owned(), option(token()));
        let (code, results) =
            self.request(interface, "CreateSession", (), options, CALL_TIMEOUT)?;
        text(&results, "session_handle")
            .filter(|_| code == 0)
            .and_then(|handle| Path::new(handle).ok())
            .ok_or_else(|| format!("the desktop refused a session (code {code})"))
    }

    pub fn close(&self, session: &Path<'static>) {
        let _ = self
            .bus
            .with_proxy(DESKTOP, session.clone(), CALL_TIMEOUT)
            .method_call::<(), _, _, _>("org.freedesktop.portal.Session", "Close", ());
    }
}

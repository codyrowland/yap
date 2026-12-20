use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use dbus::blocking::Connection;
use dbus::channel::Channel;
use dbus::message::MatchRule;

use super::input::{Destination, focused_destination};
use super::wayland_state::{FieldId, Focus, FocusState, ROLE_PASSWORD_TEXT, ROLE_TERMINAL};

const CALL_TIMEOUT: Duration = Duration::from_millis(500);
const STATE_ACTIVE: u32 = 1;
const STATE_EDITABLE: u32 = 7;
const STATE_FOCUSED: u32 = 12;
const WINDOW_ROLES: [u32; 5] = [2, 16, 19, 23, 69];

type Shared = Arc<Mutex<FocusState>>;
static LATEST: OnceLock<Shared> = OnceLock::new();

pub(super) fn current_field() -> Option<FieldId> {
    LATEST.get()?.lock().ok()?.field()
}

// The event cache can lag behind a portal prompt or a disappearing app.
// Ask both objects directly before sending keyboard input.
pub(super) fn verify(target: &Destination) -> bool {
    let (Some(field), Ok(bus)) = (current_field(), accessibility_bus()) else {
        return false;
    };
    let states = |(sender, path): &(String, String)| {
        bus.with_proxy(sender.as_str(), path.as_str(), CALL_TIMEOUT)
            .method_call::<(Vec<u32>,), _, _, _>("org.a11y.atspi.Accessible", "GetState", ())
            .ok()
            .and_then(|(states,)| states.first().copied())
            .unwrap_or_default()
    };
    let role = bus
        .with_proxy(
            field.element.0.as_str(),
            field.element.1.as_str(),
            CALL_TIMEOUT,
        )
        .method_call::<(u32,), _, _, _>("org.a11y.atspi.Accessible", "GetRole", ())
        .map_or(0, |(role,)| role);
    let active = states(&field.frame);
    let focused = states(&field.element);
    active & (1 << STATE_ACTIVE) != 0
        && focused & (1 << STATE_FOCUSED) != 0
        && !matches!(role, 0 | ROLE_PASSWORD_TEXT)
        && (role == ROLE_TERMINAL) == field.terminal
        && (field.terminal || focused & (1 << STATE_EDITABLE) != 0)
        && current_field().as_ref() == Some(&field)
        && target.safe_to_insert(focused_destination().as_ref())
}

pub struct FieldWatch {
    focus: Shared,
    watched: Mutex<Option<(u64, Option<Destination>, Option<Focus>)>>,
}

fn accessibility_bus() -> Result<Connection, String> {
    let session = Connection::new_session().map_err(|error| error.to_string())?;
    let (address,): (String,) = session
        .with_proxy("org.a11y.Bus", "/org/a11y/bus", CALL_TIMEOUT)
        .method_call("org.a11y.Bus", "GetAddress", ())
        .map_err(|error| error.to_string())?;
    let mut channel = Channel::open_private(&address).map_err(|error| error.to_string())?;
    channel.register().map_err(|error| error.to_string())?;
    Ok(Connection::from(channel))
}

fn describe(bus: &Connection, sender: &str, path: &str) -> Focus {
    let pid = bus
        .with_proxy(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            CALL_TIMEOUT,
        )
        .method_call::<(u32,), _, _, _>(
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            (sender,),
        )
        .ok()
        .map(|(pid,)| pid);
    let element = bus.with_proxy(sender, path, CALL_TIMEOUT);
    let role = element
        .method_call::<(u32,), _, _, _>("org.a11y.atspi.Accessible", "GetRole", ())
        .map_or(0, |(role,)| role);
    let editable = element
        .method_call::<(Vec<u32>,), _, _, _>("org.a11y.atspi.Accessible", "GetState", ())
        .is_ok_and(|(states,)| {
            states
                .first()
                .is_some_and(|bits| bits & (1 << STATE_EDITABLE) != 0)
        });
    Focus {
        pid,
        element: (sender.to_owned(), path.to_owned()),
        role,
        editable,
    }
}

fn listen(focus: Shared) -> Result<(), String> {
    let bus = accessibility_bus()?;
    bus.with_proxy(
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/registry",
        CALL_TIMEOUT,
    )
    .method_call::<(), _, _, _>(
        "org.a11y.atspi.Registry",
        "RegisterEvent",
        ("object:state-changed:focused",),
    )
    .map_err(|error| error.to_string())?;
    bus.with_proxy(
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/registry",
        CALL_TIMEOUT,
    )
    .method_call::<(), _, _, _>(
        "org.a11y.atspi.Registry",
        "RegisterEvent",
        ("object:state-changed:active",),
    )
    .map_err(|error| error.to_string())?;
    bus.add_match(
        MatchRule::new_signal("org.a11y.atspi.Event.Object", "StateChanged"),
        move |(), bus, message| {
            let (Ok((kind, gained)), Some(sender), Some(path)) = (
                message.read2::<String, i32>(),
                message.sender(),
                message.path(),
            ) else {
                return true;
            };
            if kind == "focused" || kind == "active" {
                if gained == 0 {
                    if let Ok(mut state) = focus.lock() {
                        state.lost(&kind, &sender, &path);
                    }
                } else if gained == 1 {
                    let current = describe(bus, &sender, &path);
                    if let Ok(mut state) = focus.lock() {
                        if kind == "focused" {
                            state.focus = Some(current);
                        } else if WINDOW_ROLES.contains(&current.role) {
                            state.active = Some(current);
                        }
                    }
                }
            }
            true
        },
    )
    .map_err(|error| error.to_string())?;
    crate::logfile::write("field checks: listening for AT-SPI focus events");
    loop {
        bus.process(Duration::from_secs(1))
            .map_err(|error| error.to_string())?;
    }
}

fn check_field(
    target: &Destination,
    captured: Option<&Focus>,
    now: Option<&Focus>,
) -> Result<(), String> {
    if let Some(original) =
        captured.filter(|field| field.pid.is_some() && field.pid == target.pid())
        && !now.is_some_and(|current| {
            current.pid == original.pid && current.element == original.element
        })
    {
        return Err("focus moved to another field".to_owned());
    }
    let Some(now) = now.filter(|now| now.pid.is_some() && now.pid == target.pid()) else {
        return Ok(());
    };
    if now.role == ROLE_PASSWORD_TEXT {
        return Err("focused field is a password field".to_owned());
    }
    if !now.editable && now.role != ROLE_TERMINAL {
        return Err(format!(
            "no text field found: focused element has role {}",
            now.role
        ));
    }

    Ok(())
}

impl FieldWatch {
    pub fn start() -> Self {
        let focus: Shared = Arc::new(Mutex::new(FocusState::default()));
        let _ = LATEST.set(Arc::clone(&focus));
        let listener = Arc::clone(&focus);
        std::thread::spawn(move || {
            if let Err(why) = listen(Arc::clone(&listener)) {
                if let Ok(mut state) = listener.lock() {
                    *state = FocusState::default();
                }
                crate::logfile::write(&format!("field checks: AT-SPI unavailable: {why}"));
            }
        });
        Self {
            focus,
            watched: Mutex::new(None),
        }
    }

    fn current(&self) -> Option<Focus> {
        self.focus.lock().ok()?.focus.clone()
    }

    pub fn capture(&self, id: u64, target: Option<Destination>) {
        let focus = self.current();
        if let Ok(mut watched) = self.watched.lock() {
            *watched = Some((id, target, focus));
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut watched) = self.watched.lock() {
            *watched = None;
        }
    }

    pub fn check(&self, id: u64) -> Result<(), String> {
        let mut watched = self.watched.lock().map_err(|error| error.to_string())?;
        match watched.as_mut() {
            Some((watched, Some(target), captured)) if *watched == id => {
                if focused_destination().as_ref() != Some(target) {
                    return Err("focus moved to another window".to_owned());
                }
                let current = self.current();
                check_field(target, captured.as_ref(), current.as_ref())?;
                // Accessibility information can arrive after the key press.
                // Pin the first verified field across clipboard preparation.
                if current
                    .as_ref()
                    .is_some_and(|field| field.pid.is_some() && field.pid == target.pid())
                {
                    *captured = current;
                }
                Ok(())
            }
            Some((watched, None, _)) if *watched == id => Err("no focused window".to_owned()),
            _ => Err("a different recording was being watched".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn focus(pid: u32, path: &str, role: u32, editable: bool) -> Focus {
        Focus {
            pid: Some(pid),
            element: (":1.5".to_owned(), path.to_owned()),
            role,
            editable,
        }
    }

    #[test]
    fn field_checks_follow_the_target_app() {
        let target = Destination::for_test(7);
        let entry = focus(7, "/a", 79, true);
        assert!(check_field(&target, None, None).is_ok());
        assert!(check_field(&target, None, Some(&focus(9, "/a", 23, false))).is_ok());
        assert!(check_field(&target, Some(&entry), Some(&entry)).is_ok());
        assert!(check_field(&target, Some(&entry), None).is_err());
        assert!(check_field(&target, Some(&entry), Some(&focus(9, "/a", 79, true))).is_err());
        assert!(check_field(&target, None, Some(&focus(7, "/a", ROLE_TERMINAL, false))).is_ok());
        assert!(
            check_field(
                &target,
                None,
                Some(&focus(7, "/a", ROLE_PASSWORD_TEXT, true))
            )
            .is_err()
        );
        assert!(check_field(&target, Some(&entry), Some(&focus(7, "/b", 79, true))).is_err());
        assert!(check_field(&target, None, Some(&focus(7, "/a", 43, false))).is_err());
    }
}

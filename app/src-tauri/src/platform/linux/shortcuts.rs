use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dbus::Path;
use dbus::arg::PropMap;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::message::MatchRule;
use yap_app::talk_keys::{Key, Modifier, Shortcut};

use super::portal::{Portal, option};
use crate::talk_key_state;

const INTERFACE: &str = "org.freedesktop.portal.GlobalShortcuts";
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const POLL: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(30);

struct Bound {
    id: String,
    shortcut: Shortcut,
    down: bool,
}

type Shared = Arc<Mutex<Vec<Bound>>>;

fn keysym_name(key: Key) -> Option<String> {
    let name = match key {
        Key::Escape => "Escape",
        Key::Space => "space",
        Key::Tab => "Tab",
        Key::Enter => "Return",
        Key::Backspace => "BackSpace",
        Key::Delete => "Delete",
        Key::Insert => "Insert",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "Page_Up",
        Key::PageDown => "Page_Down",
        Key::Left => "Left",
        Key::Up => "Up",
        Key::Right => "Right",
        Key::Down => "Down",
        Key::Semicolon => "semicolon",
        Key::Equals => "equal",
        Key::Comma => "comma",
        Key::Minus => "minus",
        Key::Period => "period",
        Key::Slash => "slash",
        Key::Backtick => "grave",
        Key::LeftBracket => "bracketleft",
        Key::Backslash => "backslash",
        Key::RightBracket => "bracketright",
        Key::Quote => "apostrophe",
        Key::ScrollLock => "Scroll_Lock",
        Key::Pause => "Pause",
        Key::ContextMenu => "Menu",
        Key::NumpadAdd => "KP_Add",
        Key::NumpadSubtract => "KP_Subtract",
        Key::NumpadMultiply => "KP_Multiply",
        Key::NumpadDivide => "KP_Divide",
        Key::NumpadDecimal => "KP_Decimal",
        Key::Letter(letter) => return Some(letter.to_ascii_lowercase().to_string()),
        Key::Digit(digit) => return Some(digit.to_string()),
        Key::Function(number) => return Some(format!("F{number}")),
        Key::Numpad(number) => return Some(format!("KP_{number}")),
        _ => return None,
    };
    Some(name.to_owned())
}

pub(super) fn trigger(shortcut: &Shortcut) -> Option<String> {
    let mut parts = shortcut
        .modifier_keys()
        .into_iter()
        .filter_map(|key| key.modifier())
        .map(|modifier| match modifier {
            Modifier::Ctrl => "CTRL",
            Modifier::Alt => "ALT",
            Modifier::Shift => "SHIFT",
            Modifier::Meta => "LOGO",
        })
        .map(str::to_owned)
        .collect::<Vec<_>>();
    parts.push(keysym_name(shortcut.key())?);
    Some(parts.join("+"))
}

fn replay(shortcut: &Shortcut, down: bool) {
    let foreground = crate::platform::foreground_window;
    let modifiers = shortcut.modifier_keys();
    if down {
        for key in &modifiers {
            talk_key_state::on_key(*key, true, false, foreground);
        }
        talk_key_state::on_key(shortcut.key(), true, false, foreground);
    } else {
        talk_key_state::on_key(shortcut.key(), false, true, foreground);
        for key in modifiers.iter().rev() {
            talk_key_state::on_key(*key, false, true, foreground);
        }
    }
}

fn on_signal(bound: &Shared, id: &str, down: bool) {
    let Ok(mut bound) = bound.lock() else {
        return;
    };
    if let Some(entry) = bound.iter_mut().find(|entry| entry.id == id)
        && entry.down != down
    {
        entry.down = down;
        replay(&entry.shortcut, down);
    }
}

fn bind(
    portal: &Portal,
    shortcuts: &[Shortcut; 2],
    bound: &Shared,
) -> Result<Path<'static>, String> {
    let session = portal.create_session(INTERFACE)?;
    let mut entries = Vec::new();
    let mut requested = Vec::new();
    for (name, shortcut) in ["Hold to talk", "Toggle dictation"]
        .into_iter()
        .zip(shortcuts)
    {
        let Some(trigger) = trigger(shortcut) else {
            crate::logfile::write(&format!(
                "talk keys: {name} uses a key the desktop can't register on Wayland"
            ));
            continue;
        };
        let id = format!("{name} {trigger}");
        let mut details = PropMap::new();
        details.insert("description".to_owned(), option(name.to_owned()));
        details.insert("preferred_trigger".to_owned(), option(trigger));
        requested.push((id.clone(), details));
        entries.push(Bound {
            id,
            shortcut: *shortcut,
            down: false,
        });
    }
    if let Ok(mut current) = bound.lock() {
        *current = entries;
    }

    let (code, _) = portal.request(
        INTERFACE,
        "BindShortcuts",
        (session.clone(), requested, ""),
        PropMap::new(),
        APPROVAL_TIMEOUT,
    )?;
    crate::logfile::write(&format!("talk keys: desktop shortcuts bound (code {code})"));
    Ok(session)
}

fn listen(portal: &Portal, bound: &Shared) -> Result<(), String> {
    for (signal, down) in [("Activated", true), ("Deactivated", false)] {
        let bound = Arc::clone(bound);
        portal
            .bus
            .add_match(
                MatchRule::new_signal(INTERFACE, signal),
                move |(_, id): (Path<'static>, String), _, _| {
                    on_signal(&bound, &id, down);
                    true
                },
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn serve(enabled: &AtomicBool) -> Result<(), String> {
    super::launcher::install();
    let portal = Portal::connect()?;
    let bound: Shared = Arc::new(Mutex::new(Vec::new()));
    listen(&portal, &bound)?;
    crate::logfile::write("talk keys: using the desktop's global shortcuts (Wayland)");
    let mut session: Option<(Path<'static>, [Shortcut; 2])> = None;
    while enabled.load(Ordering::Acquire) {
        let wanted = talk_key_state::shortcuts();
        if let Some(wanted) = wanted
            && session.as_ref().map(|(_, current)| current) != Some(&wanted)
        {
            if let Some((old, _)) = session.take() {
                portal.close(&old);
            }
            session = Some((bind(&portal, &wanted, &bound)?, wanted));
        }

        portal
            .bus
            .process(POLL)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn available() -> Result<(), String> {
    Portal::connect()?
        .proxy()
        .get::<u32>(INTERFACE, "version")
        .map(drop)
        .map_err(|_| "the desktop doesn't offer global shortcuts".to_owned())
}

pub fn run(enabled: Arc<AtomicBool>) {
    while enabled.load(Ordering::Acquire) {
        if let Err(why) = serve(&enabled) {
            crate::logfile::write(&format!("talk keys: desktop shortcuts unavailable: {why}"));
            let resume = std::time::Instant::now() + RETRY;
            while enabled.load(Ordering::Acquire) && std::time::Instant::now() < resume {
                std::thread::sleep(POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_become_desktop_triggers() {
        let trigger_of = |text| trigger(&Shortcut::parse(text).unwrap());
        assert_eq!(trigger_of("Control+Space").as_deref(), Some("CTRL+space"));
        assert_eq!(
            trigger_of("Control+Shift+KeyD").as_deref(),
            Some("CTRL+SHIFT+d")
        );
        assert_eq!(
            trigger_of("AltRight+Meta+F8").as_deref(),
            Some("ALT+LOGO+F8")
        );
        assert_eq!(trigger_of("AltRight"), None);
    }
}

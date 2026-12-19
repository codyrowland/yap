#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(all(test, not(target_os = "linux")))]
#[path = "linux/wayland_state.rs"]
mod wayland_state;
#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
use linux as imp;
#[cfg(target_os = "macos")]
use macos as imp;
#[cfg(windows)]
use windows as imp;

use std::process::ExitStatus;

use tauri::WebviewWindow;
use yap_app::credential_store::CredentialStore;

pub use imp::FILE_MANAGER;
pub use imp::field_watch::FieldWatch;
pub use imp::helper_process::HelperProcess;
pub use imp::input::Destination;
pub use imp::keyboard_hook;
#[cfg(target_os = "linux")]
pub use imp::use_xwayland;

pub const BACKGROUND_ARG: &str = "--background";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowId {
    Native(isize),
    #[cfg(target_os = "linux")]
    Wayland(Option<Destination>),
}

impl WindowId {
    pub fn destination(self) -> Option<Destination> {
        match self {
            Self::Native(_) => focused_destination(),
            #[cfg(target_os = "linux")]
            Self::Wayland(target) => target,
        }
    }
}

pub enum PasteResult {
    Pasted,
    /// The clipboard was busy or held nothing that can be restored; nothing
    /// was sent.
    Unavailable(String),
    Failed,
}

pub fn focused_destination() -> Option<Destination> {
    imp::input::focused_destination()
}

pub fn still_focused(original: &Destination) -> bool {
    modifiers_released() && original.safe_to_insert(focused_destination().as_ref())
}

pub fn foreground_window() -> Option<WindowId> {
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        // An unknown external field can never be used as a paste target.
        // Yap's own window verifies focus independently through its webview.
        return Some(WindowId::Wayland(focused_destination()));
    }
    Some(imp::input::foreground_window())
        .filter(|window| *window != 0)
        .map(WindowId::Native)
}

pub fn app_in_front() -> bool {
    imp::input::app_in_front()
}

pub fn modifiers_released() -> bool {
    imp::input::modifiers_released()
}

pub fn insert(
    text: &str,
    method: yap_app::settings::Insertion,
    target: &Destination,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> bool {
    use yap_app::settings::Insertion;
    let ready = || !cancelled.load(std::sync::atomic::Ordering::Acquire) && still_focused(target);
    if !ready() {
        return false;
    }
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        return matches!(
            linux::remote::paste(text, target, cancelled),
            PasteResult::Pasted
        );
    }
    if method == Insertion::Type {
        return imp::input::type_text(text);
    }
    match imp::clipboard::paste(text) {
        PasteResult::Pasted => true,
        PasteResult::Unavailable(reason) => {
            crate::logfile::write(&format!("paste unavailable ({reason}); trying typing"));
            ready() && imp::input::type_text(text)
        }
        PasteResult::Failed => false,
    }
}

pub fn undo(target: &Destination) -> bool {
    if !still_focused(target) {
        return false;
    }
    #[cfg(target_os = "linux")]
    if linux::wayland() {
        return linux::remote::undo(target);
    }
    imp::clipboard::undo()
}

pub fn accessibility_ready() -> bool {
    imp::input::accessibility_ready()
}

pub fn mute_speakers() -> Option<String> {
    imp::speakers::mute()
}

pub fn unmute_speakers(device: &str) {
    imp::speakers::unmute(device);
}

pub fn credential_store() -> &'static dyn CredentialStore {
    imp::credentials::store()
}

pub fn set_open_at_login(enabled: bool) -> Result<(), String> {
    imp::autostart::set(enabled)
}

pub fn launched_in_background() -> bool {
    std::env::args().any(|arg| arg == BACKGROUND_ARG)
}

pub fn set_visible_without_focus(window: &WebviewWindow, visible: bool) {
    imp::window::set_visible_without_focus(window, visible);
}

pub fn is_active_window(window: &WebviewWindow) -> bool {
    imp::window::is_active(window)
}

pub fn activate_window(window: &WebviewWindow) {
    imp::window::activate(window);
}

pub fn missing_runtime(exit: &ExitStatus) -> Option<&'static str> {
    imp::helper_process::missing_runtime(exit)
}

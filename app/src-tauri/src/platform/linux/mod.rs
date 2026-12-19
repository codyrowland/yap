pub mod autostart;
pub mod clipboard;
pub mod credentials;
pub mod field_watch;
pub use super::unix::helper_process;
pub mod input;
pub mod keyboard_hook;
mod launcher;
mod portal;
pub(super) mod remote;
mod shortcuts;
pub mod speakers;
mod wayland_state;
pub mod window;
mod x11;

pub const FILE_MANAGER: &str = "xdg-open";

pub(super) fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

pub fn use_xwayland() {
    if wayland()
        && std::env::var_os("DISPLAY").is_some_and(|display| !display.is_empty())
        && std::env::var_os("GDK_BACKEND").is_none()
    {
        unsafe { std::env::set_var("GDK_BACKEND", "x11") };
    }
}

static SYNTHETIC_KEYS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_synthetic_keys(count: usize) {
    SYNTHETIC_KEYS.fetch_add(count, std::sync::atomic::Ordering::AcqRel);
}

fn take_synthetic_key() -> bool {
    let mut pending = SYNTHETIC_KEYS.load(std::sync::atomic::Ordering::Acquire);
    while pending > 0 {
        match SYNTHETIC_KEYS.compare_exchange(
            pending,
            pending - 1,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(current) => pending = current,
        }
    }
    false
}

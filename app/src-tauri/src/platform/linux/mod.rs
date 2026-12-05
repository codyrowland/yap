pub mod autostart;
pub mod clipboard;
pub mod credentials;
pub mod field_watch;
pub use super::unix::helper_process;
pub mod input;
pub mod keyboard_hook;
pub mod speakers;
pub mod window;
mod x11;

pub const FILE_MANAGER: &str = "xdg-open";

const NOT_YET: &str = "isn't available on Linux yet";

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

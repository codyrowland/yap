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

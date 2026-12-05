use yap_app::talk_keys::{Key, Modifier};

use super::NOT_YET;

pub const ALTGR_ADDS_CTRL: bool = false;

pub const RESERVED_SHORTCUTS: &[(&[Modifier], Key)] = &[];

pub const RESERVED_MESSAGE: &str = "Linux reserves this shortcut";

pub struct KeyboardHook;

pub fn start() -> Result<KeyboardHook, String> {
    crate::logfile::write(&format!("talk keys: listening {NOT_YET}"));
    Ok(KeyboardHook)
}

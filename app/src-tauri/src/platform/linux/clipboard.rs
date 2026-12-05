use super::NOT_YET;
use crate::platform::PasteResult;

pub fn paste(_text: &str) -> PasteResult {
    PasteResult::Unavailable(format!("pasting {NOT_YET}"))
}

pub fn undo() -> bool {
    false
}

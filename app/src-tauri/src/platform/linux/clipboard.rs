use crate::platform::PasteResult;

pub fn paste(_text: &str) -> PasteResult {
    PasteResult::Failed
}

pub fn undo() -> bool {
    false
}

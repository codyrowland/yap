use tauri::WebviewWindow;

pub fn set_visible_without_focus(window: &WebviewWindow, visible: bool) {
    let _ = if visible {
        window.show()
    } else {
        window.hide()
    };
}

pub fn is_active(window: &WebviewWindow) -> bool {
    window.is_focused().unwrap_or(false)
}

pub fn activate(window: &WebviewWindow) {
    let _ = window.set_focus();
}

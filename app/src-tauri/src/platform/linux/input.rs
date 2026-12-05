#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination;

impl Destination {
    pub fn app_name(&self) -> String {
        "Unknown app".to_owned()
    }

    pub fn safe_to_insert(&self, _current: Option<&Destination>) -> bool {
        false
    }
}

pub fn accessibility_ready() -> bool {
    true
}

pub fn foreground_window() -> isize {
    0
}

pub fn app_in_front() -> bool {
    false
}

pub fn focused_destination() -> Option<Destination> {
    None
}

pub fn modifiers_released() -> bool {
    true
}

pub fn type_text(_text: &str) -> bool {
    false
}

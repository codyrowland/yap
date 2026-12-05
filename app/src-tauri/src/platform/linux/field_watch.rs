use super::NOT_YET;
use super::input::Destination;

pub struct FieldWatch;

impl FieldWatch {
    pub fn start() -> Self {
        Self
    }

    pub fn capture(&self, _id: u64, _target: Option<Destination>) {}

    pub fn cancel(&self) {}

    pub fn check(&self, _id: u64) -> Result<(), String> {
        Err(format!("checking the focused field {NOT_YET}"))
    }
}

use std::sync::Mutex;

use super::input::{Destination, focused_destination};

pub struct FieldWatch {
    watched: Mutex<Option<(u64, Option<Destination>)>>,
}

impl FieldWatch {
    pub fn start() -> Self {
        Self {
            watched: Mutex::new(None),
        }
    }

    pub fn capture(&self, id: u64, target: Option<Destination>) {
        if let Ok(mut watched) = self.watched.lock() {
            *watched = Some((id, target));
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut watched) = self.watched.lock() {
            *watched = None;
        }
    }

    pub fn check(&self, id: u64) -> Result<(), String> {
        let watched = self
            .watched
            .lock()
            .map_err(|error| error.to_string())?
            .take();
        match watched {
            Some((watched, Some(target))) if watched == id => {
                if focused_destination().as_ref() == Some(&target) {
                    Ok(())
                } else {
                    Err("focus moved to another window".to_owned())
                }
            }
            Some((watched, None)) if watched == id => Err("no focused window".to_owned()),
            _ => Err("a different recording was being watched".to_owned()),
        }
    }
}

//! Wayland focus and transfer checks, independent of the desktop bus.
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(super) const ROLE_PASSWORD_TEXT: u32 = 40;
pub(super) const ROLE_TERMINAL: u32 = 60;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Focus {
    pub pid: Option<u32>,
    pub element: (String, String),
    pub role: u32,
    pub editable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FieldId {
    pub pid: u32,
    pub frame: (String, String),
    pub element: (String, String),
    pub terminal: bool,
}

#[derive(Default)]
pub(super) struct FocusState {
    pub active: Option<Focus>,
    pub focus: Option<Focus>,
}

impl FocusState {
    pub fn field(&self) -> Option<FieldId> {
        let active = self.active.as_ref()?;
        let focus = self.focus.as_ref()?;
        let pid = active.pid?;
        let terminal = focus.role == ROLE_TERMINAL;
        if focus.pid != Some(pid)
            || active.element.0 != focus.element.0
            || matches!(focus.role, 0 | ROLE_PASSWORD_TEXT)
            || !(focus.editable || terminal)
        {
            return None;
        }
        Some(FieldId {
            pid,
            frame: active.element.clone(),
            element: focus.element.clone(),
            terminal,
        })
    }

    pub fn lost(&mut self, kind: &str, sender: &str, path: &str) {
        let matches = |item: &Focus| item.element.0 == sender && item.element.1 == path;
        if kind == "active" && self.active.as_ref().is_some_and(matches) {
            self.active = None;
            if self
                .focus
                .as_ref()
                .is_some_and(|field| field.element.0 == sender)
            {
                self.focus = None;
            }
        } else if kind == "focused" && self.focus.as_ref().is_some_and(matches) {
            self.focus = None;
        }
    }
}

#[derive(Default)]
pub(super) struct Selection {
    pub generation: u64,
    pub ours: bool,
    pub formats: Option<Vec<String>>,
}

impl Selection {
    pub fn changed(&mut self, ours: bool, formats: Option<Vec<String>>) {
        self.generation += 1;
        self.ours = ours;
        self.formats = formats;
    }

    pub fn owns_offer(&self, original: u64) -> bool {
        self.ours && self.generation == original + 1
    }
}

// Modifier calls can block. Recheck the target immediately before the
// action and always try to release every key, even after a failed call.
pub(super) fn send_chord(
    modifiers: &[i32],
    key: i32,
    mut send: impl FnMut(i32, bool) -> bool,
    ready: impl FnOnce() -> bool,
) -> Option<Instant> {
    let mut pressed = 0;
    let mut ok = true;
    for modifier in modifiers {
        pressed += 1;
        if !send(*modifier, true) {
            ok = false;
            break;
        }
    }
    ok = ok && ready();
    let sent = Instant::now();
    if ok {
        ok = send(key, true);
        ok &= send(key, false);
    }
    for modifier in modifiers[..pressed].iter().rev() {
        ok &= send(*modifier, false);
    }
    ok.then_some(sent)
}

// The portal descriptors must be nonblocking. One absolute deadline covers
// all chunks, even when the peer keeps making tiny amounts of progress.
fn transfer(
    deadline: Instant,
    cancelled: &AtomicBool,
    mut step: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match step() {
            Ok(true) => return Ok(()),
            Ok(false) => (),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(e),
        }
    }
}

pub(super) fn read_bounded(
    mut reader: impl Read,
    remaining: usize,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buf = [0; 16384];
    transfer(deadline, cancelled, || {
        let n = reader.read(&mut buf)?;
        if n > remaining - bytes.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        bytes.extend_from_slice(&buf[..n]);
        Ok(n == 0)
    })?;
    Ok(bytes)
}

pub(super) fn write_bounded(
    mut writer: impl Write,
    mut data: &[u8],
    deadline: Instant,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    transfer(deadline, cancelled, || {
        if data.is_empty() {
            return Ok(true);
        }
        let n = writer.write(data)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[n..];
        Ok(data.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_matching_window_and_safe_field() {
        let mut state = FocusState::default();
        assert!(state.field().is_none());
        let field = Focus {
            pid: Some(7),
            element: (":1.2".into(), "/field".into()),
            role: 79,
            editable: true,
        };
        state.active = Some(Focus {
            element: (":1.2".into(), "/window".into()),
            ..field.clone()
        });
        assert!(state.field().is_none());
        for bad in [
            Focus {
                pid: None,
                ..field.clone()
            },
            Focus {
                pid: Some(9),
                ..field.clone()
            },
            Focus {
                role: ROLE_PASSWORD_TEXT,
                ..field.clone()
            },
            Focus {
                editable: false,
                ..field.clone()
            },
        ] {
            state.focus = Some(bad);
            assert!(state.field().is_none());
        }
        state.focus = Some(field.clone());
        let original = state.field().unwrap();
        state.focus.as_mut().unwrap().element.1 = "/other".into();
        assert_ne!(state.field(), Some(original));
        state.lost("focused", ":1.2", "/other");
        assert!(state.field().is_none());
        state.focus = Some(field);
        state.lost("active", ":1.2", "/window");
        assert!(state.field().is_none() && state.focus.is_none());
    }

    #[test]
    fn ownership_must_be_confirmed_and_uninterrupted() {
        let mut selection = Selection::default();
        selection.changed(false, Some(vec![]));
        let original = selection.generation;
        assert!(!selection.owns_offer(original));
        selection.changed(true, None);
        assert!(selection.owns_offer(original));
        selection.changed(false, None);
        assert!(!selection.owns_offer(original));
        selection.changed(true, None);
        assert!(!selection.owns_offer(original));
    }

    #[test]
    fn late_focus_loss_or_key_failure_aborts_and_releases_modifiers() {
        for (ready, key_ok) in [(false, true), (true, false)] {
            let mut events = Vec::new();
            let sent = send_chord(
                &[1, 2],
                3,
                |key, down| {
                    events.push((key, down));
                    key_ok || key != 2
                },
                || ready,
            );
            assert!(sent.is_none());
            assert_eq!(events, [(1, true), (2, true), (2, false), (1, false)]);
        }
        let mut events = Vec::new();
        assert!(
            send_chord(
                &[1],
                3,
                |key, down| {
                    events.push((key, down));
                    key != 3
                },
                || true
            )
            .is_none()
        );
        assert_eq!(events, [(1, true), (3, true), (3, false), (1, false)]);
    }

    #[test]
    fn transfers_obey_size_deadline_and_cancellation() {
        let flag = AtomicBool::new(false);
        let later = Instant::now() + Duration::from_secs(1);
        assert_eq!(read_bounded(&b"abc"[..], 3, later, &flag).unwrap(), b"abc");
        assert_eq!(
            read_bounded(&b"abc"[..], 2, later, &flag)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut output = Vec::new();
        write_bounded(&mut output, b"abc", later, &flag).unwrap();
        assert_eq!(output, b"abc");
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            transfer(deadline, &flag, || Err(io::ErrorKind::WouldBlock.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        flag.store(true, Ordering::Release);
        assert_eq!(
            write_bounded(io::sink(), b"x", later, &flag)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
    }
}

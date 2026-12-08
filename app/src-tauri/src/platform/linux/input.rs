use std::time::Duration;

use x11_dl::xlib::ShiftMask;
use x11_dl::xtest::Xf86vmode as XTest;

use super::x11::X;

const POINTER_ROOT: u64 = 1;
const SHIFT_KEYCODE: u32 = 50;
const MODIFIER_KEYCODES: [usize; 8] = [37, 105, 50, 62, 64, 108, 133, 134];
const RETURN: u64 = 0xff0d;
const TAB: u64 = 0xff09;
const UNICODE_KEYSYM: u64 = 0x0100_0000;
const REMAP_SETTLE: Duration = Duration::from_millis(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    window: u64,
    pid: Option<u32>,
    class: Option<String>,
    frame: Option<String>,
}

impl Destination {
    pub fn app_name(&self) -> String {
        self.pid
            .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .or_else(|| self.class.clone())
            .unwrap_or_else(|| "Unknown app".to_owned())
    }

    pub fn safe_to_insert(&self, current: Option<&Destination>) -> bool {
        Some(self) == current
    }

    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    #[cfg(test)]
    pub(super) fn for_test(pid: u32) -> Self {
        Self {
            window: 1,
            pid: Some(pid),
            class: None,
            frame: None,
        }
    }
}

fn top_level(x: &X, mut window: u64) -> u64 {
    let root = x.root();
    while let Some(parent) = x.parent(window) {
        if parent == root || parent == 0 {
            break;
        }
        window = parent;
    }
    window
}

fn focused_window(x: &X) -> Option<u64> {
    if let Some(active) = x.cardinal(x.root(), "_NET_ACTIVE_WINDOW") {
        return Some(active);
    }

    let (mut focus, mut revert) = (0, 0);
    unsafe { (x.xlib.XGetInputFocus)(x.display, &mut focus, &mut revert) };
    (focus > POINTER_ROOT && focus != x.root()).then(|| top_level(x, focus))
}

pub fn accessibility_ready() -> bool {
    if !super::wayland() {
        return true;
    }

    match super::shortcuts::available().and_then(|()| super::remote::approve()) {
        Ok(()) => true,
        Err(why) => {
            crate::logfile::write(&format!("Wayland permissions: {why}"));
            false
        }
    }
}

pub fn foreground_window() -> isize {
    X::open()
        .and_then(|x| focused_window(&x))
        .map_or(0, |window| window as isize)
}

pub fn app_in_front() -> bool {
    focused_destination().and_then(|destination| destination.pid) == Some(std::process::id())
}

pub fn focused_destination() -> Option<Destination> {
    if super::wayland() {
        let active = super::field_watch::active_window();
        return Some(Destination {
            window: 0,
            pid: active.as_ref().and_then(|active| active.pid),
            class: None,
            frame: active.map(|active| active.frame),
        });
    }

    let x = X::open()?;
    let window = focused_window(&x)?;
    let pid = x.cardinal(window, "_NET_WM_PID").map(|pid| pid as u32);
    let class = x
        .bytes(window, "WM_CLASS")
        .and_then(|bytes| window_class(&bytes));
    Some(Destination {
        window,
        pid,
        class,
        frame: None,
    })
}

fn window_class(bytes: &[u8]) -> Option<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .last()
        .map(|class| String::from_utf8_lossy(class).into_owned())
}

pub fn modifiers_released() -> bool {
    let Some(x) = X::open() else {
        return true;
    };
    let mut keys = [0_i8; 32];
    unsafe { (x.xlib.XQueryKeymap)(x.display, keys.as_mut_ptr()) };
    MODIFIER_KEYCODES
        .iter()
        .all(|code| keys[code / 8] as u8 & (1 << (code % 8)) == 0)
}

fn keysym(character: char) -> u64 {
    match character {
        '\n' => RETURN,
        '\t' => TAB,
        ' '..='~' | '\u{a0}'..='\u{ff}' => character as u64,
        other => UNICODE_KEYSYM | other as u64,
    }
}

struct Keyboard {
    x: X,
    xtest: XTest,
    min: i32,
    per_code: usize,
    syms: Vec<u64>,
    spare: Option<u32>,
}

impl Keyboard {
    fn open() -> Option<Keyboard> {
        let x = X::open()?;
        let xtest = XTest::open().ok()?;
        let (mut min, mut max) = (0, 0);
        unsafe { (x.xlib.XDisplayKeycodes)(x.display, &mut min, &mut max) };
        let count = max - min + 1;
        let mut per_code = 0;
        let mapping =
            unsafe { (x.xlib.XGetKeyboardMapping)(x.display, min as u8, count, &mut per_code) };
        if mapping.is_null() || per_code < 2 {
            return None;
        }

        let per_code = per_code as usize;
        let syms = unsafe { std::slice::from_raw_parts(mapping, count as usize * per_code) }
            .iter()
            .map(|sym| *sym as u64)
            .collect::<Vec<_>>();
        unsafe { (x.xlib.XFree)(mapping.cast()) };
        let spare = syms
            .chunks(per_code)
            .rposition(|row| row.iter().all(|sym| *sym == 0))
            .map(|index| (min as usize + index) as u32);
        Some(Keyboard {
            x,
            xtest,
            min,
            per_code,
            syms,
            spare,
        })
    }

    fn find(&self, sym: u64) -> Option<(u32, bool)> {
        self.syms
            .chunks(self.per_code)
            .enumerate()
            .find_map(|(index, row)| {
                let code = (self.min as usize + index) as u32;
                if row[0] == sym {
                    Some((code, false))
                } else if row[1] == sym {
                    Some((code, true))
                } else {
                    None
                }
            })
    }

    fn tap(&self, code: u32, shift: bool) {
        let fake = self.xtest.XTestFakeKeyEvent;
        super::note_synthetic_keys(if shift { 4 } else { 2 });
        unsafe {
            if shift {
                fake(self.x.display, SHIFT_KEYCODE, 1, 0);
            }
            fake(self.x.display, code, 1, 0);
            fake(self.x.display, code, 0, 0);
            if shift {
                fake(self.x.display, SHIFT_KEYCODE, 0, 0);
            }
            (self.x.xlib.XFlush)(self.x.display);
        }
    }

    fn remap(&self, code: u32, sym: u64) {
        let mut row = [sym, sym];
        unsafe {
            (self.x.xlib.XChangeKeyboardMapping)(
                self.x.display,
                code as i32,
                2,
                row.as_mut_ptr(),
                1,
            )
        };
        self.x.sync();
    }

    fn type_char(&self, character: char) -> bool {
        let sym = keysym(character);
        if let Some((code, shift)) = self.find(sym)
            && !super::keyboard_hook::grabbed(code, if shift { ShiftMask } else { 0 })
        {
            self.tap(code, shift);
            return true;
        }

        let Some(spare) = self.spare else {
            return false;
        };
        self.remap(spare, sym);
        std::thread::sleep(REMAP_SETTLE);
        self.tap(spare, false);
        std::thread::sleep(REMAP_SETTLE);
        true
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        if let Some(spare) = self.spare {
            self.remap(spare, 0);
        }
    }
}

pub fn type_text(text: &str) -> bool {
    if super::wayland() {
        return matches!(
            super::remote::paste(text),
            crate::platform::PasteResult::Pasted
        );
    }

    let Some(keyboard) = Keyboard::open() else {
        return false;
    };
    text.chars().all(|character| keyboard.type_char(character))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_map_to_keysyms() {
        assert_eq!(keysym('a'), 0x61);
        assert_eq!(keysym(' '), 0x20);
        assert_eq!(keysym('é'), 0xe9);
        assert_eq!(keysym('\n'), RETURN);
        assert_eq!(keysym('—'), 0x0100_2014);
    }

    #[test]
    fn window_class_is_the_second_name() {
        assert_eq!(window_class(b"xterm\0XTerm\0").as_deref(), Some("XTerm"));
        assert_eq!(window_class(b"tk\0").as_deref(), Some("tk"));
        assert_eq!(window_class(b""), None);
    }
}

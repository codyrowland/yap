use std::ffi::CString;
use std::mem::MaybeUninit;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use x11_dl::xinput2::{
    XI_RawKeyPress, XI_RawKeyPressMask, XI_RawKeyRelease, XI_RawKeyReleaseMask, XIAllDevices,
    XIAllMasterDevices, XIEventMask, XIRawEvent, XISlaveKeyboard, XInput2,
};
use x11_dl::xlib::{
    AnyKey, AnyModifier, ControlMask, Display, GenericEvent, GrabModeAsync, KeyPress, KeyRelease,
    LockMask, Mod1Mask, Mod2Mask, Mod4Mask, ShiftMask, XEvent, Xlib,
};
use yap_app::talk_keys::{Key, Modifier, Shortcut, Side};

use crate::talk_key_state;

pub const ALTGR_ADDS_CTRL: bool = false;

pub const RESERVED_SHORTCUTS: &[(&[Modifier], Key)] = &[];

pub const RESERVED_MESSAGE: &str = "Linux reserves this shortcut";

pub fn supported(shortcut: &Shortcut) -> Result<(), String> {
    if super::wayland() && super::shortcuts::trigger(shortcut).is_none() {
        return Err(
            "On Wayland your desktop can't use this as a talk key. Add Ctrl, Alt, Shift or Super to a letter, number, F-key or Space."
                .to_owned(),
        );
    }

    Ok(())
}

const EVDEV_OFFSET: i32 = 8;
const POLL: Duration = Duration::from_millis(10);
const LOCK_MASKS: [u32; 4] = [0, LockMask, Mod2Mask, LockMask | Mod2Mask];

fn key_from_evdev(code: i32) -> Key {
    let modifier = Key::Modifier;
    match code {
        29 => modifier(Modifier::Ctrl, Side::Left),
        97 => modifier(Modifier::Ctrl, Side::Right),
        56 => modifier(Modifier::Alt, Side::Left),
        100 => modifier(Modifier::Alt, Side::Right),
        42 => modifier(Modifier::Shift, Side::Left),
        54 => modifier(Modifier::Shift, Side::Right),
        125 => modifier(Modifier::Meta, Side::Left),
        126 => modifier(Modifier::Meta, Side::Right),
        30 => Key::Letter('A'),
        48 => Key::Letter('B'),
        46 => Key::Letter('C'),
        32 => Key::Letter('D'),
        18 => Key::Letter('E'),
        33 => Key::Letter('F'),
        34 => Key::Letter('G'),
        35 => Key::Letter('H'),
        23 => Key::Letter('I'),
        36 => Key::Letter('J'),
        37 => Key::Letter('K'),
        38 => Key::Letter('L'),
        50 => Key::Letter('M'),
        49 => Key::Letter('N'),
        24 => Key::Letter('O'),
        25 => Key::Letter('P'),
        16 => Key::Letter('Q'),
        19 => Key::Letter('R'),
        31 => Key::Letter('S'),
        20 => Key::Letter('T'),
        22 => Key::Letter('U'),
        47 => Key::Letter('V'),
        17 => Key::Letter('W'),
        45 => Key::Letter('X'),
        21 => Key::Letter('Y'),
        44 => Key::Letter('Z'),
        11 => Key::Digit(0),
        2..=10 => Key::Digit((code - 1) as u8),
        59..=68 => Key::Function((code - 58) as u8),
        87 => Key::Function(11),
        88 => Key::Function(12),
        183..=194 => Key::Function((code - 170) as u8),
        82 => Key::Numpad(0),
        79 => Key::Numpad(1),
        80 => Key::Numpad(2),
        81 => Key::Numpad(3),
        75 => Key::Numpad(4),
        76 => Key::Numpad(5),
        77 => Key::Numpad(6),
        71 => Key::Numpad(7),
        72 => Key::Numpad(8),
        73 => Key::Numpad(9),
        1 => Key::Escape,
        57 => Key::Space,
        15 => Key::Tab,
        28 => Key::Enter,
        14 => Key::Backspace,
        111 => Key::Delete,
        110 => Key::Insert,
        102 => Key::Home,
        107 => Key::End,
        104 => Key::PageUp,
        109 => Key::PageDown,
        105 => Key::Left,
        103 => Key::Up,
        106 => Key::Right,
        108 => Key::Down,
        39 => Key::Semicolon,
        13 => Key::Equals,
        51 => Key::Comma,
        12 => Key::Minus,
        52 => Key::Period,
        53 => Key::Slash,
        41 => Key::Backtick,
        26 => Key::LeftBracket,
        43 => Key::Backslash,
        27 => Key::RightBracket,
        40 => Key::Quote,
        86 => Key::IntlBackslash,
        58 => Key::CapsLock,
        69 => Key::NumLock,
        70 => Key::ScrollLock,
        119 => Key::Pause,
        127 => Key::ContextMenu,
        78 => Key::NumpadAdd,
        74 => Key::NumpadSubtract,
        55 => Key::NumpadMultiply,
        98 => Key::NumpadDivide,
        83 => Key::NumpadDecimal,
        _ => Key::Native(code as u32),
    }
}

fn evdev_from_key(key: Key) -> Option<i32> {
    (0..248).find(|code| key_from_evdev(*code) == key)
}

fn modifier_mask(shortcut: &Shortcut) -> u32 {
    [
        (Modifier::Ctrl, ControlMask),
        (Modifier::Shift, ShiftMask),
        (Modifier::Alt, Mod1Mask),
        (Modifier::Meta, Mod4Mask),
    ]
    .into_iter()
    .filter(|(modifier, _)| shortcut.uses(&[*modifier], shortcut.key()))
    .fold(0, |mask, (_, bit)| mask | bit)
}

static GRABBED: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

pub(super) fn grabbed(keycode: u32, modifiers: u32) -> bool {
    GRABBED
        .lock()
        .is_ok_and(|grabbed| grabbed.contains(&(keycode, modifiers)))
}

fn grab(connection: &Connection, shortcuts: &[Shortcut; 2]) {
    let display = connection.display;
    let mut grabbed = Vec::new();
    unsafe {
        let root = (connection.xlib.XDefaultRootWindow)(display);
        (connection.xlib.XUngrabKey)(display, AnyKey, AnyModifier, root);
        for shortcut in shortcuts {
            if shortcut.key().modifier().is_some() {
                continue;
            }

            let Some(code) = evdev_from_key(shortcut.key()) else {
                continue;
            };
            grabbed.push(((code + EVDEV_OFFSET) as u32, modifier_mask(shortcut)));
            super::x11::take_error();
            for lock in LOCK_MASKS {
                (connection.xlib.XGrabKey)(
                    display,
                    code + EVDEV_OFFSET,
                    modifier_mask(shortcut) | lock,
                    root,
                    0,
                    GrabModeAsync,
                    GrabModeAsync,
                );
            }
            (connection.xlib.XSync)(display, 0);
            if super::x11::take_error() {
                crate::logfile::write(&format!(
                    "talk keys: another app already uses {:?}, so it also reaches the focused app",
                    shortcut.key()
                ));
            }
        }
    }
    if let Ok(mut current) = GRABBED.lock() {
        *current = grabbed;
    }
}

pub struct KeyboardHook {
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Connection {
    xlib: Xlib,
    xinput: XInput2,
    display: *mut Display,
    opcode: i32,
    xtest_keyboard: i32,
}

impl Drop for Connection {
    fn drop(&mut self) {
        super::x11::unwatch_errors(self.display);
        unsafe { (self.xlib.XCloseDisplay)(self.display) };
    }
}

fn connect() -> Result<Connection, String> {
    let xlib = Xlib::open().map_err(|error| error.to_string())?;
    let xinput = XInput2::open().map_err(|error| error.to_string())?;
    let display = unsafe { (xlib.XOpenDisplay)(null()) };
    if display.is_null() {
        return Err("no X11 display (Wayland isn't supported yet)".to_owned());
    }

    super::x11::watch_errors(&xlib, display);
    let mut connection = Connection {
        xlib,
        xinput,
        display,
        opcode: 0,
        xtest_keyboard: 0,
    };
    let name = CString::new("XInputExtension").unwrap_or_default();
    let (mut event, mut error) = (0, 0);
    let found = unsafe {
        (connection.xlib.XQueryExtension)(
            display,
            name.as_ptr(),
            &mut connection.opcode,
            &mut event,
            &mut error,
        )
    };
    let (mut major, mut minor) = (2, 0);
    if found == 0
        || unsafe { (connection.xinput.XIQueryVersion)(display, &mut major, &mut minor) } != 0
    {
        return Err("the X server has no XInput2".to_owned());
    }

    let mut bits = (XI_RawKeyPressMask | XI_RawKeyReleaseMask).to_le_bytes();
    let mut mask = XIEventMask {
        deviceid: XIAllMasterDevices,
        mask_len: bits.len() as i32,
        mask: bits.as_mut_ptr(),
    };
    unsafe {
        let root = (connection.xlib.XDefaultRootWindow)(display);
        (connection.xinput.XISelectEvents)(display, root, &mut mask, 1);
        (connection.xlib.XkbSetDetectableAutoRepeat)(display, 1, null_mut());
        (connection.xlib.XFlush)(display);
    }
    connection.xtest_keyboard = xtest_keyboard(&connection);
    Ok(connection)
}

fn xtest_keyboard(connection: &Connection) -> i32 {
    let mut count = 0;
    let devices =
        unsafe { (connection.xinput.XIQueryDevice)(connection.display, XIAllDevices, &mut count) };
    if devices.is_null() {
        return 0;
    }

    let found = unsafe { std::slice::from_raw_parts(devices, count.max(0) as usize) }
        .iter()
        .find(|device| {
            device._use == XISlaveKeyboard
                && !device.name.is_null()
                && unsafe { std::ffi::CStr::from_ptr(device.name) }
                    .to_string_lossy()
                    .contains("XTEST")
        })
        .map_or(0, |device| device.deviceid);
    unsafe { (connection.xinput.XIFreeDeviceInfo)(devices) };
    found
}

fn next_key(connection: &Connection) -> Option<(i32, bool, bool)> {
    let mut event = MaybeUninit::<XEvent>::uninit();
    unsafe { (connection.xlib.XNextEvent)(connection.display, event.as_mut_ptr()) };
    let mut event = unsafe { event.assume_init() };
    let kind = event.get_type();
    if kind == KeyPress || kind == KeyRelease {
        let code = unsafe { event.key.keycode } as i32;
        return Some((code - EVDEV_OFFSET, kind == KeyPress, false));
    }

    if kind != GenericEvent {
        return None;
    }

    let cookie = unsafe { &mut event.generic_event_cookie };
    if cookie.extension != connection.opcode
        || unsafe { (connection.xlib.XGetEventData)(connection.display, cookie) } == 0
    {
        return None;
    }

    let raw = unsafe { &*(cookie.data as *const XIRawEvent) };
    let key = if raw.evtype == XI_RawKeyPress {
        Some((
            raw.detail - EVDEV_OFFSET,
            true,
            raw.sourceid == connection.xtest_keyboard,
        ))
    } else if raw.evtype == XI_RawKeyRelease {
        Some((
            raw.detail - EVDEV_OFFSET,
            false,
            raw.sourceid == connection.xtest_keyboard,
        ))
    } else {
        None
    };
    unsafe { (connection.xlib.XFreeEventData)(connection.display, cookie) };
    key
}

pub fn start() -> Result<KeyboardHook, String> {
    let running = Arc::new(AtomicBool::new(true));
    let enabled = Arc::clone(&running);
    if super::wayland() {
        let thread = std::thread::spawn(move || super::shortcuts::run(enabled));
        return Ok(KeyboardHook {
            running,
            thread: Some(thread),
        });
    }

    let thread = std::thread::spawn(move || {
        let connection = match connect() {
            Ok(connection) => connection,
            Err(why) => {
                crate::logfile::write(&format!("talk keys: can't listen: {why}"));
                return;
            }
        };
        crate::logfile::write("talk keys: listening for XInput2 raw key events");
        let mut grabbed = None;
        let mut down_keys = [false; 256];
        while enabled.load(Ordering::Acquire) {
            let shortcuts = talk_key_state::shortcuts();
            if shortcuts != grabbed
                && let Some(current) = &shortcuts
            {
                grab(&connection, current);
                grabbed = shortcuts;
            }

            while unsafe { (connection.xlib.XPending)(connection.display) } > 0 {
                if let Some((code, down, synthetic)) = next_key(&connection)
                    && !(synthetic && super::take_synthetic_key())
                    && let Some(was_down) = down_keys.get_mut(code as usize)
                    && *was_down != down
                {
                    *was_down = down;
                    talk_key_state::on_key(
                        key_from_evdev(code),
                        down,
                        !down,
                        crate::platform::foreground_window,
                    );
                }
            }
            std::thread::sleep(POLL);
        }

        crate::logfile::write("talk-key hook stopped");
    });
    Ok(KeyboardHook {
        running,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_codes_map_to_keys() {
        assert_eq!(
            key_from_evdev(100),
            Key::Modifier(Modifier::Alt, Side::Right)
        );
        assert_eq!(key_from_evdev(57), Key::Space);
        assert_eq!(key_from_evdev(30), Key::Letter('A'));
        assert_eq!(key_from_evdev(2), Key::Digit(1));
        assert_eq!(key_from_evdev(11), Key::Digit(0));
        assert_eq!(key_from_evdev(59), Key::Function(1));
        assert_eq!(key_from_evdev(88), Key::Function(12));
        assert_eq!(key_from_evdev(183), Key::Function(13));
        assert_eq!(key_from_evdev(194), Key::Function(24));
        assert_eq!(key_from_evdev(240), Key::Native(240));
    }

    #[test]
    fn shortcuts_map_to_grab_keys_and_masks() {
        let shortcut = Shortcut::parse("Control+Shift+Space").unwrap();
        assert_eq!(evdev_from_key(shortcut.key()), Some(57));
        assert_eq!(modifier_mask(&shortcut), ControlMask | ShiftMask);
        let shortcut = Shortcut::parse("AltRight+Meta+KeyD").unwrap();
        assert_eq!(evdev_from_key(shortcut.key()), Some(32));
        assert_eq!(modifier_mask(&shortcut), Mod1Mask | Mod4Mask);
        assert_eq!(modifier_mask(&Shortcut::parse("F8").unwrap()), 0);
    }
}

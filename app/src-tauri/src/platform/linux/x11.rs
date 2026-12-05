use std::ffi::CString;
use std::os::raw::c_int;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, Once};

use x11_dl::xlib::{Display, XErrorEvent, Xlib};

type ErrorHandler = unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int;

static OWN_DISPLAYS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static PREVIOUS_HANDLER: AtomicUsize = AtomicUsize::new(0);
static ERROR_SEEN: AtomicBool = AtomicBool::new(false);
static INSTALL: Once = Once::new();

unsafe extern "C" fn on_error(display: *mut Display, event: *mut XErrorEvent) -> c_int {
    let own = OWN_DISPLAYS
        .lock()
        .is_ok_and(|displays| displays.contains(&(display as usize)));
    if own {
        ERROR_SEEN.store(true, Ordering::Release);
        return 0;
    }

    match PREVIOUS_HANDLER.load(Ordering::Acquire) {
        0 => 0,
        previous => unsafe { std::mem::transmute::<usize, ErrorHandler>(previous)(display, event) },
    }
}

pub fn watch_errors(xlib: &Xlib, display: *mut Display) {
    INSTALL.call_once(|| {
        let previous = unsafe { (xlib.XSetErrorHandler)(Some(on_error)) };
        PREVIOUS_HANDLER.store(
            previous.map_or(0, |handler| handler as usize),
            Ordering::Release,
        );
    });
    if let Ok(mut displays) = OWN_DISPLAYS.lock() {
        displays.push(display as usize);
    }
}

pub fn unwatch_errors(display: *mut Display) {
    if let Ok(mut displays) = OWN_DISPLAYS.lock() {
        displays.retain(|own| *own != display as usize);
    }
}

pub fn take_error() -> bool {
    ERROR_SEEN.swap(false, Ordering::AcqRel)
}

pub struct X {
    pub xlib: Xlib,
    pub display: *mut Display,
}

impl Drop for X {
    fn drop(&mut self) {
        unwatch_errors(self.display);
        unsafe { (self.xlib.XCloseDisplay)(self.display) };
    }
}

impl X {
    pub fn open() -> Option<X> {
        let xlib = Xlib::open().ok()?;
        let display = unsafe { (xlib.XOpenDisplay)(null()) };
        if display.is_null() {
            return None;
        }

        watch_errors(&xlib, display);
        Some(X { xlib, display })
    }

    pub fn root(&self) -> u64 {
        unsafe { (self.xlib.XDefaultRootWindow)(self.display) }
    }

    pub fn atom(&self, name: &str) -> u64 {
        let name = CString::new(name).unwrap_or_default();
        unsafe { (self.xlib.XInternAtom)(self.display, name.as_ptr(), 0) }
    }

    pub fn cardinal(&self, window: u64, property: &str) -> Option<u64> {
        let (mut kind, mut format, mut count, mut remaining) = (0, 0, 0, 0);
        let mut data = null_mut();
        let status = unsafe {
            (self.xlib.XGetWindowProperty)(
                self.display,
                window,
                self.atom(property),
                0,
                1,
                0,
                0,
                &mut kind,
                &mut format,
                &mut count,
                &mut remaining,
                &mut data,
            )
        };
        if status != 0 || data.is_null() {
            return None;
        }

        let value = (format == 32 && count == 1).then(|| unsafe { *(data as *const u64) });
        unsafe { (self.xlib.XFree)(data.cast()) };
        value.filter(|value| *value != 0)
    }

    pub fn bytes(&self, window: u64, property: &str) -> Option<Vec<u8>> {
        let (mut kind, mut format, mut count, mut remaining) = (0, 0, 0, 0);
        let mut data = null_mut();
        let status = unsafe {
            (self.xlib.XGetWindowProperty)(
                self.display,
                window,
                self.atom(property),
                0,
                1024,
                0,
                0,
                &mut kind,
                &mut format,
                &mut count,
                &mut remaining,
                &mut data,
            )
        };
        if status != 0 || data.is_null() {
            return None;
        }

        let bytes = (format == 8)
            .then(|| unsafe { std::slice::from_raw_parts(data, count as usize) }.to_vec());
        unsafe { (self.xlib.XFree)(data.cast()) };
        bytes
    }

    pub fn parent(&self, window: u64) -> Option<u64> {
        let (mut root, mut parent, mut children, mut count) = (0, 0, null_mut(), 0);
        let ok = unsafe {
            (self.xlib.XQueryTree)(
                self.display,
                window,
                &mut root,
                &mut parent,
                &mut children,
                &mut count,
            )
        };
        if !children.is_null() {
            unsafe { (self.xlib.XFree)(children.cast()) };
        }

        (ok != 0).then_some(parent)
    }

    pub fn sync(&self) {
        unsafe { (self.xlib.XSync)(self.display, 0) };
    }
}

use std::ffi::CString;
use std::ptr::{null, null_mut};

use x11_dl::xlib::{Display, Xlib};

pub struct X {
    pub xlib: Xlib,
    pub display: *mut Display,
}

impl Drop for X {
    fn drop(&mut self) {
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

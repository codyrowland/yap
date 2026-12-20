use std::mem::MaybeUninit;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use x11_dl::xlib::{
    AnyPropertyType, CurrentTime, NoEventMask, PropModeReplace, PropertyChangeMask, PropertyDelete,
    PropertyNotify, SelectionClear, SelectionNotify, SelectionRequest, XA_ATOM, XEvent,
    XPropertyEvent, XSelectionEvent, XSelectionRequestEvent,
};
use x11_dl::xtest::Xf86vmode as XTest;

use super::x11::X;
use crate::platform::{PasteGuard, PasteResult};

const CONTROL_L: u64 = 0xffe3;
const KEY_V: u64 = 0x76;
const KEY_Z: u64 = 0x7a;
const CONVERT_TIMEOUT: Duration = Duration::from_millis(500);
const PASTE_TIMEOUT: Duration = Duration::from_secs(1);
const PASTE_SETTLE: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_millis(10);
const CHUNK: usize = 64 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(5);
const TEXT_TARGETS: [&str; 5] = [
    "UTF8_STRING",
    "STRING",
    "TEXT",
    "text/plain;charset=utf-8",
    "text/plain",
];
const SKIPPED_TARGETS: [&str; 7] = [
    "TARGETS",
    "MULTIPLE",
    "TIMESTAMP",
    "SAVE_TARGETS",
    "DELETE",
    "INSERT_PROPERTY",
    "INSERT_SELECTION",
];

enum Command {
    Paste(String, PasteGuard, Sender<PasteResult>),
}

#[derive(Clone)]
struct Item {
    target: u64,
    kind: u64,
    format: i32,
    count: usize,
    data: Vec<u8>,
}

struct Transfer {
    requestor: u64,
    property: u64,
    item: Item,
    sent: usize,
    last: Instant,
}

struct Clipboard {
    x: X,
    xtest: XTest,
    window: u64,
    clipboard: u64,
    targets: u64,
    incr: u64,
    property: u64,
    contents: Vec<Item>,
    transcript_served: bool,
    transfers: Vec<Transfer>,
}

fn chord(x: &X, xtest: &XTest, key: u64) -> bool {
    let control = unsafe { (x.xlib.XKeysymToKeycode)(x.display, CONTROL_L) } as u32;
    let letter = unsafe { (x.xlib.XKeysymToKeycode)(x.display, key) } as u32;
    if control == 0 || letter == 0 {
        return false;
    }

    let fake = xtest.XTestFakeKeyEvent;
    super::note_synthetic_keys(4);
    unsafe {
        fake(x.display, control, 1, 0);
        fake(x.display, letter, 1, 0);
        fake(x.display, letter, 0, 0);
        fake(x.display, control, 0, 0);
        (x.xlib.XFlush)(x.display);
    }
    true
}

fn byte_len(format: i32, count: usize) -> usize {
    match format {
        16 => count * 2,
        32 => count * size_of::<std::os::raw::c_long>(),
        _ => count,
    }
}

impl Clipboard {
    fn open() -> Option<Clipboard> {
        let x = X::open()?;
        let xtest = XTest::open().ok()?;
        let window =
            unsafe { (x.xlib.XCreateSimpleWindow)(x.display, x.root(), 0, 0, 1, 1, 0, 0, 0) };
        let clipboard = x.atom("CLIPBOARD");
        let targets = x.atom("TARGETS");
        let incr = x.atom("INCR");
        let property = x.atom("YAP_CLIPBOARD");
        Some(Clipboard {
            x,
            xtest,
            window,
            clipboard,
            targets,
            incr,
            property,
            contents: Vec::new(),
            transcript_served: false,
            transfers: Vec::new(),
        })
    }

    fn owner(&self) -> u64 {
        unsafe { (self.x.xlib.XGetSelectionOwner)(self.x.display, self.clipboard) }
    }

    fn serve(&mut self, request: &XSelectionRequestEvent) {
        let property = if request.property == 0 {
            request.target
        } else {
            request.property
        };
        let display = self.x.display;
        let change = self.x.xlib.XChangeProperty;
        let served = if request.target == self.targets {
            let atoms = std::iter::once(self.targets)
                .chain(self.contents.iter().map(|item| item.target))
                .map(|atom| atom as std::os::raw::c_ulong)
                .collect::<Vec<_>>();
            unsafe {
                change(
                    display,
                    request.requestor,
                    property,
                    XA_ATOM,
                    32,
                    PropModeReplace,
                    atoms.as_ptr().cast(),
                    atoms.len() as i32,
                )
            };
            true
        } else if let Some(item) = self
            .contents
            .iter()
            .find(|item| item.target == request.target && item.data.len() > CHUNK)
        {
            let size = [item.data.len() as std::os::raw::c_long];
            unsafe {
                (self.x.xlib.XSelectInput)(display, request.requestor, PropertyChangeMask);
                change(
                    display,
                    request.requestor,
                    property,
                    self.incr,
                    32,
                    PropModeReplace,
                    size.as_ptr().cast(),
                    1,
                )
            };
            self.transfers.push(Transfer {
                requestor: request.requestor,
                property,
                item: item.clone(),
                sent: 0,
                last: Instant::now(),
            });
            true
        } else if let Some(item) = self
            .contents
            .iter()
            .find(|item| item.target == request.target)
        {
            unsafe {
                change(
                    display,
                    request.requestor,
                    property,
                    item.kind,
                    item.format,
                    PropModeReplace,
                    item.data.as_ptr(),
                    item.count as i32,
                )
            };
            true
        } else {
            false
        };
        if served && request.target != self.targets {
            self.transcript_served = true;
        }

        let mut reply = XEvent {
            selection: XSelectionEvent {
                type_: SelectionNotify,
                serial: 0,
                send_event: 1,
                display,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property: if served { property } else { 0 },
                time: request.time,
            },
        };
        unsafe {
            (self.x.xlib.XSendEvent)(display, request.requestor, 0, 0, &mut reply);
            (self.x.xlib.XFlush)(display);
        }
    }

    fn send_chunk(&mut self, event: &XPropertyEvent) {
        if event.state != PropertyDelete {
            return;
        }

        let Some(index) = self.transfers.iter().position(|transfer| {
            transfer.requestor == event.window && transfer.property == event.atom
        }) else {
            return;
        };
        let transfer = &mut self.transfers[index];
        let unit = byte_len(transfer.item.format, 1);
        let bytes = (transfer.item.data.len() - transfer.sent).min(CHUNK / unit * unit);
        let chunk = &transfer.item.data[transfer.sent..transfer.sent + bytes];
        unsafe {
            (self.x.xlib.XChangeProperty)(
                self.x.display,
                transfer.requestor,
                transfer.property,
                transfer.item.kind,
                transfer.item.format,
                PropModeReplace,
                chunk.as_ptr(),
                (bytes / unit) as i32,
            );
        }
        transfer.sent += bytes;
        transfer.last = Instant::now();
        if bytes == 0 {
            let requestor = transfer.requestor;
            self.transfers.remove(index);
            if !self
                .transfers
                .iter()
                .any(|transfer| transfer.requestor == requestor)
            {
                unsafe { (self.x.xlib.XSelectInput)(self.x.display, requestor, NoEventMask) };
            }
        }
        unsafe { (self.x.xlib.XFlush)(self.x.display) };
    }

    fn pump(&mut self) -> Option<XSelectionEvent> {
        self.transfers
            .retain(|transfer| transfer.last.elapsed() < TRANSFER_TIMEOUT);
        while unsafe { (self.x.xlib.XPending)(self.x.display) } > 0 {
            let mut event = MaybeUninit::<XEvent>::uninit();
            unsafe { (self.x.xlib.XNextEvent)(self.x.display, event.as_mut_ptr()) };
            let event = unsafe { event.assume_init() };
            let kind = event.get_type();
            if kind == SelectionRequest {
                self.serve(unsafe { &event.selection_request });
            } else if kind == PropertyNotify {
                self.send_chunk(unsafe { &event.property });
            } else if kind == SelectionClear {
                self.contents.clear();
            } else if kind == SelectionNotify {
                return Some(unsafe { event.selection });
            }
        }
        None
    }

    fn pump_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            self.pump();
            std::thread::sleep(POLL);
        }
    }

    fn read_property(&self) -> Option<Item> {
        let (mut kind, mut format, mut count, mut remaining) = (0, 0, 0, 0);
        let mut data = null_mut();
        let status = unsafe {
            (self.x.xlib.XGetWindowProperty)(
                self.x.display,
                self.window,
                self.property,
                0,
                0x1fff_ffff,
                1,
                AnyPropertyType as u64,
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

        if kind == 0 {
            unsafe { (self.x.xlib.XFree)(data.cast()) };
            return None;
        }

        let count = count as usize;
        let bytes = unsafe { std::slice::from_raw_parts(data, byte_len(format, count)) }.to_vec();
        unsafe { (self.x.xlib.XFree)(data.cast()) };
        Some(Item {
            target: 0,
            kind,
            format,
            count,
            data: bytes,
        })
    }

    fn convert(&mut self, target: u64) -> Option<Item> {
        unsafe {
            (self.x.xlib.XConvertSelection)(
                self.x.display,
                self.clipboard,
                target,
                self.property,
                self.window,
                CurrentTime,
            );
            (self.x.xlib.XFlush)(self.x.display);
        }
        let deadline = Instant::now() + CONVERT_TIMEOUT;
        loop {
            if let Some(notify) = self.pump()
                && notify.target == target
            {
                if notify.property == 0 {
                    return None;
                }
                let item = self.read_property()?;
                if item.kind == self.incr {
                    return self.read_incr().map(|item| Item { target, ..item });
                }
                return Some(Item { target, ..item });
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(POLL);
        }
    }

    fn read_incr(&mut self) -> Option<Item> {
        let mut whole: Option<Item> = None;
        let mut deadline = Instant::now() + CONVERT_TIMEOUT;
        while Instant::now() < deadline {
            self.pump();
            match (self.read_property(), &mut whole) {
                (Some(chunk), _) if chunk.count == 0 => return whole,
                (Some(chunk), Some(whole)) => {
                    whole.count += chunk.count;
                    whole.data.extend_from_slice(&chunk.data);
                    deadline = Instant::now() + CONVERT_TIMEOUT;
                }
                (Some(chunk), None) => {
                    whole = Some(chunk);
                    deadline = Instant::now() + CONVERT_TIMEOUT;
                }
                (None, _) => std::thread::sleep(POLL),
            }
        }
        None
    }

    fn save(&mut self) -> Result<Vec<Item>, String> {
        match self.owner() {
            0 => return Ok(Vec::new()),
            owner if owner == self.window => return Ok(self.contents.clone()),
            _ => {}
        }

        let listed = self
            .convert(self.targets)
            .filter(|item| item.format == 32)
            .map(|item| {
                item.data
                    .chunks(size_of::<std::os::raw::c_ulong>())
                    .filter_map(|chunk| chunk.try_into().ok())
                    .map(|chunk| std::os::raw::c_ulong::from_ne_bytes(chunk) as u64)
                    .collect::<Vec<_>>()
            })
            .ok_or("the clipboard owner didn't list its formats")?;
        let skipped = SKIPPED_TARGETS.map(|name| self.x.atom(name));
        let mut saved = Vec::new();
        for target in listed {
            if target == 0
                || skipped.contains(&target)
                || saved.iter().any(|item: &Item| item.target == target)
            {
                continue;
            }
            if let Some(item) = self.convert(target) {
                saved.push(item);
            }
        }
        if saved.is_empty() {
            return Err("nothing on the clipboard can be restored".to_owned());
        }

        Ok(saved)
    }

    fn take_ownership(&mut self, contents: Vec<Item>) -> bool {
        self.contents = contents;
        unsafe {
            (self.x.xlib.XSetSelectionOwner)(
                self.x.display,
                self.clipboard,
                self.window,
                CurrentTime,
            )
        };
        self.owner() == self.window
    }

    fn text_items(&self, text: &str) -> Vec<Item> {
        let utf8 = self.x.atom("UTF8_STRING");
        let mut items = TEXT_TARGETS
            .iter()
            .map(|name| Item {
                target: self.x.atom(name),
                kind: utf8,
                format: 8,
                count: text.len(),
                data: text.as_bytes().to_vec(),
            })
            .collect::<Vec<_>>();
        items.push(Item {
            target: self.x.atom("x-kde-passwordManagerHint"),
            kind: utf8,
            format: 8,
            count: 6,
            data: b"secret".to_vec(),
        });
        items
    }

    fn paste(&mut self, text: &str, guard: PasteGuard) -> PasteResult {
        let owner = self.owner();
        let saved = match self.save() {
            Ok(saved) => saved,
            Err(reason) => return PasteResult::Unavailable(reason),
        };
        if !guard.ready() || self.owner() != owner || !self.take_ownership(self.text_items(text)) {
            return PasteResult::Failed;
        }

        self.transcript_served = false;
        let sent = guard.send(
            || self.owner() == self.window,
            || chord(&self.x, &self.xtest, KEY_V),
        );
        let deadline = Instant::now() + PASTE_TIMEOUT;
        while sent && !self.transcript_served && Instant::now() < deadline {
            self.pump();
            std::thread::sleep(POLL);
        }
        if sent {
            self.pump_for(PASTE_SETTLE);
        }

        if self.owner() == self.window {
            if saved.is_empty() {
                self.contents.clear();
                unsafe {
                    (self.x.xlib.XSetSelectionOwner)(self.x.display, self.clipboard, 0, CurrentTime)
                };
            } else {
                self.contents = saved;
            }
        }

        if !sent {
            PasteResult::Failed
        } else if !self.transcript_served {
            PasteResult::Unavailable("the focused app didn't paste with Ctrl+V".to_owned())
        } else {
            PasteResult::Pasted
        }
    }
}

fn run(commands: Receiver<Command>) {
    let Some(mut clipboard) = Clipboard::open() else {
        return;
    };
    loop {
        match commands.recv_timeout(POLL) {
            Ok(Command::Paste(text, guard, reply)) => {
                let _ = reply.send(clipboard.paste(&text, guard));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                clipboard.pump();
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn commands() -> &'static Sender<Command> {
    static COMMANDS: OnceLock<Sender<Command>> = OnceLock::new();
    COMMANDS.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || run(receiver));
        sender
    })
}

pub fn paste(text: &str, guard: PasteGuard) -> PasteResult {
    let (reply, result) = mpsc::channel();
    if commands()
        .send(Command::Paste(text.to_owned(), guard, reply))
        .is_err()
    {
        return PasteResult::Unavailable("no X11 display".to_owned());
    }

    result
        .recv()
        .unwrap_or_else(|_| PasteResult::Unavailable("no X11 display".to_owned()))
}

pub fn undo() -> bool {
    let (Some(x), Ok(xtest)) = (X::open(), XTest::open()) else {
        return false;
    };
    chord(&x, &xtest, KEY_Z)
}

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbus::Path;
use dbus::arg::{OwnedFd, PropMap, RefArg};
use dbus::blocking::Connection;
use dbus::message::MatchRule;

use super::portal::{Portal, flag, option, text};
use super::wayland_state::{Selection, read_bounded, write_bounded};
use crate::platform::{self, Destination, PasteResult};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_FORMATS: usize = 64;
const REMOTE_DESKTOP: &str = "org.freedesktop.portal.RemoteDesktop";
const CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";
const KEYBOARD: u32 = 1;
const PERSIST_UNTIL_REVOKED: u32 = 2;
const SHIFT_L: i32 = 0xffe1;
const CONTROL_L: i32 = 0xffe3;
const KEY_V: i32 = 0x76;
const KEY_SHIFTED_V: i32 = 0x56;
const KEY_Z: i32 = 0x7a;
const TEXT_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const OWNER_WAIT: Duration = Duration::from_millis(300);
const WARM_UP: Duration = Duration::from_millis(100);
const PASTE_TIMEOUT: Duration = Duration::from_secs(1);
const PASTE_SETTLE: Duration = Duration::from_millis(100);
const RESTORE_SETTLE: Duration = Duration::from_millis(300);
const STEP: Duration = Duration::from_millis(20);
const PROMPT_SHOWN: Duration = Duration::from_secs(1);
const PROMPT_CLOSING: Duration = Duration::from_millis(700);

type Formats = Vec<(String, Vec<u8>)>;

#[derive(Default)]
struct Clipboard {
    selection: Selection,
    serving: Formats,
    last_transfer: Option<Instant>,
}

struct Remote {
    portal: Portal,
    session: Path<'static>,
    clipboard: bool,
    state: Arc<Mutex<Clipboard>>,
    cancelled: Arc<AtomicBool>,
}

fn token_path() -> Option<PathBuf> {
    Some(super::launcher::data_home()?.join("com.yap.desktop/remote-desktop-token"))
}

fn strings(value: &dyn RefArg) -> Vec<String> {
    if let Some(text) = value.as_str() {
        return vec![text.to_owned()];
    }

    value
        .as_iter()
        .map(|items| items.flat_map(strings).collect())
        .unwrap_or_default()
}

fn nonblocking(fd: OwnedFd) -> io::Result<File> {
    // Take exclusive ownership of the descriptor returned by the portal.
    let file = unsafe { File::from_raw_fd(fd.into_fd()) };
    let raw = file.as_raw_fd();
    // SAFETY: file keeps raw open for both calls. Preserve all other flags.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(file)
}

fn serve(
    bus: &Connection,
    session: &Path<'static>,
    data: Option<&[u8]>,
    serial: u32,
    cancelled: &AtomicBool,
) -> bool {
    let proxy = bus.with_proxy(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        TRANSFER_TIMEOUT,
    );
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let written = data.is_some_and(|data| {
        proxy
            .method_call::<(OwnedFd,), _, _, _>(
                CLIPBOARD,
                "SelectionWrite",
                (session.clone(), serial),
            )
            .ok()
            .is_some_and(|(fd,)| {
                nonblocking(fd)
                    .and_then(|file| write_bounded(file, data, deadline, cancelled))
                    .is_ok()
            })
    });
    proxy
        .method_call::<(), _, _, _>(
            CLIPBOARD,
            "SelectionWriteDone",
            (session.clone(), serial, written),
        )
        .is_ok()
        && written
}

impl Remote {
    fn open(approval: Duration, cancelled: Arc<AtomicBool>) -> Result<Remote, String> {
        let portal = Portal::connect()?;
        let session = portal.create_session(REMOTE_DESKTOP)?;
        let mut options = PropMap::new();
        options.insert("types".to_owned(), option(KEYBOARD));
        options.insert("persist_mode".to_owned(), option(PERSIST_UNTIL_REVOKED));
        if let Some(token) = token_path().and_then(|path| std::fs::read_to_string(path).ok()) {
            options.insert("restore_token".to_owned(), option(token.trim().to_owned()));
        }
        let (code, _) = portal.request(
            REMOTE_DESKTOP,
            "SelectDevices",
            (session.clone(),),
            options,
            SESSION_TIMEOUT,
        )?;
        if code != 0 {
            portal.close(&session);
            return Err(format!("the desktop refused keyboard access (code {code})"));
        }

        let _ = portal.proxy().method_call::<(), _, _, _>(
            CLIPBOARD,
            "RequestClipboard",
            (session.clone(), PropMap::new()),
        );
        let mut remote = Remote {
            portal,
            session,
            clipboard: false,
            state: Arc::new(Mutex::new(Clipboard::default())),
            cancelled,
        };
        remote.watch_clipboard()?;
        let asked = Instant::now();
        let (code, results) = remote.portal.request(
            REMOTE_DESKTOP,
            "Start",
            (remote.session.clone(), ""),
            PropMap::new(),
            approval,
        )?;
        if code != 0 {
            return Err(format!(
                "the desktop didn't allow Yap to paste (code {code})"
            ));
        }

        if let (Some(token), Some(path)) = (text(&results, "restore_token"), token_path()) {
            let _ = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(path, token));
        }
        remote.clipboard = flag(&results, "clipboard_enabled");
        if asked.elapsed() > PROMPT_SHOWN {
            remote.wait(PROMPT_CLOSING, |_| false);
        }

        Ok(remote)
    }

    fn watch_clipboard(&self) -> Result<(), String> {
        let session = self.session.clone();
        let state = Arc::clone(&self.state);
        let (sender,): (String,) = self
            .portal
            .bus
            .with_proxy(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                SESSION_TIMEOUT,
            )
            .method_call(
                "org.freedesktop.DBus",
                "GetNameOwner",
                ("org.freedesktop.portal.Desktop",),
            )
            .map_err(|error| error.to_string())?;
        self.portal
            .bus
            .add_match(
                MatchRule::new_signal(CLIPBOARD, "SelectionOwnerChanged")
                    .with_strict_sender(sender.clone()),
                move |(handle, options): (Path<'static>, PropMap), _, _| {
                    if handle == session
                        && let Ok(mut state) = state.lock()
                    {
                        let formats = options
                            .get("mime_types")
                            .map(|types| strings(types.0.as_ref()));
                        let ours = flag(&options, "session_is_owner");
                        state.selection.changed(ours, formats);
                        if !ours {
                            state.serving.clear();
                        }
                    }
                    true
                },
            )
            .map_err(|error| error.to_string())?;

        let session = self.session.clone();
        let state = Arc::clone(&self.state);
        let cancelled = Arc::clone(&self.cancelled);
        self.portal
            .bus
            .add_match(
                MatchRule::new_signal(CLIPBOARD, "SelectionTransfer").with_strict_sender(sender),
                move |(handle, mime, serial): (Path<'static>, String, u32), bus, _| {
                    if handle == session
                        && let Ok(mut state) = state.lock()
                    {
                        let data = state
                            .serving
                            .iter()
                            .find(|(kind, _)| kind == &mime)
                            .map(|(_, data)| data.as_slice());
                        if serve(bus, &session, data, serial, &cancelled) {
                            state.last_transfer = Some(Instant::now());
                        }
                    }
                    true
                },
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn wait(&self, duration: Duration, done: impl Fn(&Remote) -> bool) {
        let deadline = Instant::now() + duration;
        while !done(self) && Instant::now() < deadline && !self.cancelled.load(Ordering::Acquire) {
            if self.portal.bus.process(STEP).is_err() {
                break;
            }
        }
    }

    // Process queued ownership changes before making a decision. Fail closed
    // if the bus is disconnected or the queue cannot be drained promptly.
    fn drain(&self) -> bool {
        let deadline = Instant::now() + STEP;
        while Instant::now() < deadline {
            match self.portal.bus.process(Duration::ZERO) {
                Ok(false) => return true,
                Ok(true) => (),
                Err(_) => return false,
            }
        }
        false
    }

    fn key(&self, keysym: i32, down: bool) -> bool {
        self.portal
            .proxy()
            .method_call::<(), _, _, _>(
                REMOTE_DESKTOP,
                "NotifyKeyboardKeysym",
                (
                    self.session.clone(),
                    PropMap::new(),
                    keysym,
                    u32::from(down),
                ),
            )
            .is_ok()
    }

    fn ready(&self, target: &Destination, original: Option<u64>) -> bool {
        self.drain()
            && !self.cancelled.load(Ordering::Acquire)
            && original.is_none_or(|generation| self.owns(generation))
            && platform::still_focused(target)
    }

    fn chord(
        &self,
        target: &Destination,
        original: Option<u64>,
        modifiers: &[i32],
        keysym: i32,
    ) -> Option<Instant> {
        if !self.ready(target, original) {
            return None;
        }
        let shift = self.key(SHIFT_L, true);
        if !self.key(SHIFT_L, false) || !shift {
            return None;
        }
        self.wait(WARM_UP, |_| false);
        if !super::field_watch::verify(target) || !self.ready(target, original) {
            return None;
        }

        // Our own modifiers are down at the final check.
        super::wayland_state::send_chord(
            modifiers,
            keysym,
            |key, down| self.key(key, down),
            || {
                self.drain()
                    && !self.cancelled.load(Ordering::Acquire)
                    && original.is_none_or(|generation| self.owns(generation))
                    && target.safe_to_insert(platform::focused_destination().as_ref())
            },
        )
    }

    fn original(&self) -> Result<(u64, Formats), String> {
        self.wait(OWNER_WAIT, |remote| {
            remote
                .state
                .lock()
                .is_ok_and(|s| s.selection.formats.is_some())
        });
        let (generation, types) = {
            let state = self.state.lock().map_err(|e| e.to_string())?;
            (
                state.selection.generation,
                state
                    .selection
                    .formats
                    .clone()
                    .ok_or("unknown clipboard owner")?,
            )
        };
        if types.len() > MAX_FORMATS {
            return Err("too many clipboard formats".into());
        }
        let deadline = Instant::now() + TRANSFER_TIMEOUT;
        let mut remaining = MAX_BYTES;
        let mut contents = Vec::new();
        for kind in types {
            if contents.iter().any(|(seen, _)| *seen == kind) {
                continue;
            }
            if self.cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err("clipboard read cancelled or timed out".into());
            }
            let mut proxy = self.portal.proxy();
            proxy.timeout = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            let (fd,): (OwnedFd,) = proxy
                .method_call(
                    CLIPBOARD,
                    "SelectionRead",
                    (self.session.clone(), kind.as_str()),
                )
                .map_err(|e| e.to_string())?;
            let data = nonblocking(fd)
                .and_then(|file| read_bounded(file, remaining, deadline, &self.cancelled))
                .map_err(|e| format!("could not save clipboard: {e}"))?;
            remaining -= data.len();
            contents.push((kind, data));
        }
        Ok((generation, contents))
    }

    fn offer(&self, contents: Formats) -> Result<(), String> {
        let types = contents
            .iter()
            .map(|(kind, _)| kind.clone())
            .collect::<Vec<_>>();
        let mut options = PropMap::new();
        options.insert("mime_types".to_owned(), option(types));
        self.portal
            .proxy()
            .method_call::<(), _, _, _>(CLIPBOARD, "SetSelection", (self.session.clone(), options))
            .map_err(|e| e.to_string())?;
        self.state.lock().map_err(|e| e.to_string())?.serving = contents;
        Ok(())
    }

    fn owns(&self, generation: u64) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.selection.owns_offer(generation))
    }

    fn read_since(&self, since: Instant) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.last_transfer.is_some_and(|at| at >= since))
    }

    fn paste(&self, text: &str, target: &Destination) -> Result<(), String> {
        if !self.clipboard {
            return Err("the desktop denied clipboard access".into());
        }
        let (generation, original) = self.original()?;
        let contents = TEXT_TYPES
            .iter()
            .map(|kind| ((*kind).to_owned(), text.as_bytes().to_vec()))
            .collect();
        if !super::field_watch::verify(target)
            || !self.ready(target, None)
            || !self
                .state
                .lock()
                .is_ok_and(|s| s.selection.generation == generation)
        {
            return Err("focus or clipboard changed".into());
        }
        self.offer(contents)?;
        self.wait(OWNER_WAIT, |remote| remote.owns(generation));
        let (modifiers, key): (&[i32], i32) = if target.terminal() {
            (&[CONTROL_L, SHIFT_L], KEY_SHIFTED_V)
        } else {
            (&[CONTROL_L], KEY_V)
        };
        let pasted = self
            .chord(target, Some(generation), modifiers, key)
            .is_some_and(|sent| {
                self.wait(PASTE_TIMEOUT, |remote| remote.read_since(sent));
                let pasted = self.read_since(sent);
                self.wait(PASTE_SETTLE, |_| false);
                pasted
            });

        if self.drain() && self.owns(generation) {
            match self.offer(original) {
                Ok(()) => self.wait(RESTORE_SETTLE, |_| false),
                Err(why) => crate::logfile::write(&format!("clipboard restore failed: {why}")),
            }
        }
        if pasted {
            Ok(())
        } else {
            Err("could not verify or complete paste".into())
        }
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.portal.close(&self.session);
    }
}

pub fn approve() -> Result<(), String> {
    Remote::open(APPROVAL_TIMEOUT, Arc::new(AtomicBool::new(false))).map(drop)
}

fn approval_wait() -> Duration {
    if token_path().is_some_and(|path| path.exists()) {
        SESSION_TIMEOUT
    } else {
        APPROVAL_TIMEOUT
    }
}

pub fn paste(text: &str, target: &Destination, cancelled: Arc<AtomicBool>) -> PasteResult {
    match Remote::open(approval_wait(), cancelled).and_then(|remote| remote.paste(text, target)) {
        Ok(()) => PasteResult::Pasted,
        Err(why) => {
            crate::logfile::write(&format!("paste: {why}"));
            PasteResult::Failed
        }
    }
}

pub fn undo(target: &Destination) -> bool {
    match Remote::open(approval_wait(), Arc::new(AtomicBool::new(false))) {
        Ok(remote) => {
            let sent = remote.chord(target, None, &[CONTROL_L], KEY_Z).is_some();
            remote.wait(PASTE_SETTLE, |_| false);
            sent
        }
        Err(why) => {
            crate::logfile::write(&format!("undo: {why}"));
            false
        }
    }
}

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbus::Path;
use dbus::arg::{OwnedFd, PropMap, RefArg};
use dbus::blocking::Connection;
use dbus::message::MatchRule;

use super::portal::{Portal, flag, option, text};
use crate::platform::PasteResult;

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

type Contents = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

struct Remote {
    portal: Portal,
    session: Path<'static>,
    clipboard: bool,
    owner: Arc<Mutex<Option<Vec<String>>>>,
    serving: Contents,
    transfers: Arc<Mutex<Vec<Instant>>>,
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

fn read_fd(fd: OwnedFd) -> Option<Vec<u8>> {
    let mut file = unsafe { File::from_raw_fd(fd.into_fd()) };
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    Some(data)
}

fn serve(bus: &Connection, session: &Path<'static>, serving: &Contents, mime: &str, serial: u32) {
    let data = serving.lock().ok().and_then(|serving| {
        serving
            .iter()
            .find(|(kind, _)| kind == mime)
            .or_else(|| serving.first())
            .map(|(_, data)| data.clone())
    });
    let proxy = bus.with_proxy(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        SESSION_TIMEOUT,
    );
    let written = proxy
        .method_call::<(OwnedFd,), _, _, _>(CLIPBOARD, "SelectionWrite", (session.clone(), serial))
        .ok()
        .zip(data)
        .is_some_and(|((fd,), data)| {
            let mut file = unsafe { File::from_raw_fd(fd.into_fd()) };
            file.write_all(&data).is_ok()
        });
    let _ = proxy.method_call::<(), _, _, _>(
        CLIPBOARD,
        "SelectionWriteDone",
        (session.clone(), serial, written),
    );
}

impl Remote {
    fn open(approval: Duration) -> Result<Remote, String> {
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
            owner: Arc::new(Mutex::new(None)),
            serving: Arc::new(Mutex::new(Vec::new())),
            transfers: Arc::new(Mutex::new(Vec::new())),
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
        let owner = Arc::clone(&self.owner);
        self.portal
            .bus
            .add_match(
                MatchRule::new_signal(CLIPBOARD, "SelectionOwnerChanged"),
                move |(_, options): (Path<'static>, PropMap), _, _| {
                    let types = options
                        .get("mime_types")
                        .map(|types| strings(types.0.as_ref()));
                    let ours = flag(&options, "session_is_owner");
                    if let Ok(mut owner) = owner.lock()
                        && !ours
                    {
                        *owner = types;
                    }
                    true
                },
            )
            .map_err(|error| error.to_string())?;
        let (session, serving, transfers) = (
            self.session.clone(),
            Arc::clone(&self.serving),
            Arc::clone(&self.transfers),
        );
        self.portal
            .bus
            .add_match(
                MatchRule::new_signal(CLIPBOARD, "SelectionTransfer"),
                move |(_, mime, serial): (Path<'static>, String, u32), bus, _| {
                    serve(bus, &session, &serving, &mime, serial);
                    if let Ok(mut transfers) = transfers.lock() {
                        transfers.push(Instant::now());
                    }
                    true
                },
            )
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    fn wait(&self, duration: Duration, done: impl Fn(&Remote) -> bool) {
        let deadline = Instant::now() + duration;
        while !done(self) && Instant::now() < deadline {
            let _ = self.portal.bus.process(STEP);
        }
    }

    fn key(&self, keysym: i32, down: bool) {
        let _ = self.portal.proxy().method_call::<(), _, _, _>(
            REMOTE_DESKTOP,
            "NotifyKeyboardKeysym",
            (
                self.session.clone(),
                PropMap::new(),
                keysym,
                u32::from(down),
            ),
        );
    }

    fn chord(&self, modifiers: &[i32], keysym: i32) {
        self.key(SHIFT_L, true);
        self.key(SHIFT_L, false);
        self.wait(WARM_UP, |_| false);
        for modifier in modifiers {
            self.key(*modifier, true);
        }
        self.key(keysym, true);
        self.key(keysym, false);
        for modifier in modifiers.iter().rev() {
            self.key(*modifier, false);
        }
    }

    fn original(&self) -> Vec<(String, Vec<u8>)> {
        self.wait(OWNER_WAIT, |remote| {
            remote.owner.lock().is_ok_and(|owner| owner.is_some())
        });
        let types = self.owner.lock().ok().and_then(|owner| owner.clone());
        let mut contents = Vec::new();
        for kind in types.unwrap_or_default() {
            if contents.iter().any(|(seen, _)| *seen == kind) {
                continue;
            }

            let data = self
                .portal
                .proxy()
                .method_call::<(OwnedFd,), _, _, _>(
                    CLIPBOARD,
                    "SelectionRead",
                    (self.session.clone(), kind.as_str()),
                )
                .ok()
                .and_then(|(fd,)| read_fd(fd));
            if let Some(data) = data {
                contents.push((kind, data));
            }
        }
        contents
    }

    fn offer(&self, contents: Vec<(String, Vec<u8>)>) {
        let types = contents
            .iter()
            .map(|(kind, _)| kind.clone())
            .collect::<Vec<_>>();
        if let Ok(mut serving) = self.serving.lock() {
            *serving = contents;
        }
        let mut options = PropMap::new();
        options.insert("mime_types".to_owned(), option(types));
        let _ = self.portal.proxy().method_call::<(), _, _, _>(
            CLIPBOARD,
            "SetSelection",
            (self.session.clone(), options),
        );
    }

    fn read_since(&self, since: Instant) -> bool {
        self.transfers
            .lock()
            .is_ok_and(|transfers| transfers.iter().any(|at| *at > since))
    }
}

impl Drop for Remote {
    fn drop(&mut self) {
        self.portal.close(&self.session);
    }
}

pub fn approve() -> Result<(), String> {
    Remote::open(APPROVAL_TIMEOUT).map(drop)
}

fn approval_wait() -> Duration {
    if token_path().is_some_and(|path| path.exists()) {
        SESSION_TIMEOUT
    } else {
        APPROVAL_TIMEOUT
    }
}

pub fn paste(text: &str) -> PasteResult {
    let remote = match Remote::open(approval_wait()) {
        Ok(remote) => remote,
        Err(why) => {
            crate::logfile::write(&format!("paste: {why}"));
            return PasteResult::Failed;
        }
    };
    if !remote.clipboard {
        crate::logfile::write("paste: the desktop didn't allow clipboard access");
        return PasteResult::Failed;
    }

    let original = remote.original();
    crate::logfile::write(&format!(
        "paste: saved the clipboard ({} formats)",
        original.len()
    ));
    remote.offer(
        TEXT_TYPES
            .iter()
            .map(|kind| ((*kind).to_owned(), text.as_bytes().to_vec()))
            .collect(),
    );
    remote.wait(STEP, |_| false);
    let (modifiers, key): (&[i32], i32) = if super::field_watch::terminal_focused() {
        crate::logfile::write("paste: the focused field is a terminal; using Ctrl+Shift+V");
        (&[CONTROL_L, SHIFT_L], KEY_SHIFTED_V)
    } else {
        (&[CONTROL_L], KEY_V)
    };
    let sent = Instant::now();
    remote.chord(modifiers, key);
    remote.wait(PASTE_TIMEOUT, |remote| remote.read_since(sent));
    let pasted = remote.read_since(sent);
    remote.wait(PASTE_SETTLE, |_| false);
    if !original.is_empty() {
        remote.offer(original);
        remote.wait(RESTORE_SETTLE, |_| false);
    }

    if pasted {
        PasteResult::Pasted
    } else {
        crate::logfile::write("paste: the focused app didn't read the clipboard");
        PasteResult::Failed
    }
}

pub fn undo() -> bool {
    match Remote::open(approval_wait()) {
        Ok(remote) => {
            remote.chord(&[CONTROL_L], KEY_Z);
            remote.wait(PASTE_SETTLE, |_| false);
            true
        }
        Err(why) => {
            crate::logfile::write(&format!("undo: {why}"));
            false
        }
    }
}

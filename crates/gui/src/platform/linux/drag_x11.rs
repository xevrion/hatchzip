//! Serving files on the X11 clipboard and as the source side of XDND
//! (https://www.freedesktop.org/wiki/Specifications/XDND/), offering one
//! type, `text/uri-list`, which Nautilus, Dolphin, Thunar and Nemo all take.
//!
//! winit has no drag source, so this runs on an X connection of its own:
//! the window gives up the pointer grab its press started, this connection
//! grabs it, follows the pointer, and talks to the window under it. The
//! files are extracted when the button is released over a window that said
//! it takes them, before that window hears of the drop, so they exist by
//! the time it asks for the list; Qt gives a selection five seconds.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, KeyButMask, PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent,
    SelectionRequestEvent, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

x11rb::atom_manager! {
    pub(super) Atoms: AtomsCookie {
        XdndAware,
        XdndSelection,
        XdndEnter,
        XdndPosition,
        XdndStatus,
        XdndLeave,
        XdndDrop,
        XdndFinished,
        XdndActionCopy,
        TARGETS,
        CLIPBOARD,
        GNOME_FILES: b"x-special/gnome-copied-files",
        _NET_WM_PID,
        URI_LIST: b"text/uri-list",
    }
}

/// The XDND version spoken; a target that speaks an older one is answered
/// in its own, down to 3, the first with timestamps every toolkit sends.
const VERSION: u32 = 5;

/// The keysym of Escape, which cancels the drag as everywhere else.
const ESCAPE: u32 = 0xff1b;

/// How long a target has to answer a position once the button is up.
const STATUS_WAIT: Duration = Duration::from_secs(2);

/// How long after the drop, or its last request, a target has to ask for
/// the files or say it is done. GTK gives up on a selection after 30 s.
const DROP_WAIT: Duration = Duration::from_secs(60);

pub(super) enum Ended {
    /// The target took the drop.
    Dropped,
    /// Released over nothing that takes files, or Escape.
    Cancelled,
}

/// A drag on a connection of its own, ready to grab the pointer.
pub(super) struct Session {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    /// Owns `XdndSelection` and is the source in every message.
    source: Window,
    /// The app's own window, never a target: what it would do with the
    /// files is open them as an archive.
    exclude: Window,
    escape: Option<u8>,
    copy_cursor: u32,
    no_cursor: u32,
}

/// The window under the pointer that takes drops.
struct Target {
    window: Window,
    /// It said it takes the files at the last position it answered.
    accepted: bool,
    /// A position was sent that it has not answered; the next waits.
    waiting: bool,
    /// The position last sent, so an unmoved pointer sends nothing more.
    sent: Option<(i16, i16)>,
}

/// Both XDND and the clipboard need an owner on a dedicated connection.
fn selection_window() -> Result<(RustConnection, usize, Atoms, Window)> {
    let (conn, screen) = x11rb::connect(None).context("connecting to the X server")?;
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn)?
        .reply()
        .context("naming the selection atoms")?;
    let source = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        source,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )?;
    Ok((conn, screen, atoms, source))
}

pub(super) fn copy(data: super::Clipboard) -> Result<()> {
    let (conn, _, atoms, source) = selection_window()?;
    if data.uris.len().max(data.gnome.len()) + 64 >= conn.maximum_request_bytes() {
        bail!("the file list is too large for one X11 property");
    }
    conn.set_selection_owner(source, atoms.CLIPBOARD, CURRENT_TIME)?;
    if conn.get_selection_owner(atoms.CLIPBOARD)?.reply()?.owner != source {
        bail!("could not own the X11 clipboard");
    }
    // Each copy has its own window. When another owner takes over, even
    // another copy from this process, SelectionClear releases the old one.
    std::thread::spawn(move || {
        while let Ok(event) = conn.wait_for_event() {
            match event {
                Event::SelectionClear(_) => break,
                Event::SelectionRequest(e) => {
                    let formats = [
                        (atoms.URI_LIST, Some(data.uris.as_slice())),
                        (atoms.GNOME_FILES, Some(data.gnome.as_slice())),
                    ];
                    if answer(&conn, &atoms, atoms.CLIPBOARD, &e, &formats).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
    });
    Ok(())
}

impl Session {
    /// Connects to `$DISPLAY`, makes the source window and takes the
    /// selection the target reads the files from.
    pub(super) fn new(exclude: Window) -> Result<Self> {
        let (conn, screen, atoms, source) = selection_window()?;
        let root = conn.setup().roots[screen].root;
        // CURRENT_TIME is the server's now, earlier than any event this
        // drag will stamp its messages with, so a target converting the
        // selection at the drop's time finds this owner.
        conn.set_selection_owner(source, atoms.XdndSelection, CURRENT_TIME)?;
        let escape = escape_keycode(&conn);
        let (copy_cursor, no_cursor) = cursors(&conn, screen);
        conn.sync().context("setting up the drag")?;
        Ok(Self {
            conn,
            root,
            atoms,
            source,
            exclude,
            escape,
            copy_cursor,
            no_cursor,
        })
    }

    /// Takes the pointer, and the keyboard for Escape. The window's own
    /// grab must be gone first; the server may not have seen it go yet, so
    /// a refusal is tried again for a moment. Fails once the button is up.
    pub(super) fn grab(&self) -> Result<()> {
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let deadline = Instant::now() + Duration::from_millis(200);
        loop {
            let status = self
                .conn
                .grab_pointer(
                    false,
                    self.root,
                    mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    NONE,
                    self.no_cursor,
                    CURRENT_TIME,
                )?
                .reply()?
                .status;
            if status == GrabStatus::SUCCESS {
                break;
            }
            if Instant::now() > deadline {
                bail!("the pointer is held by another program ({status:?})");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Without the keyboard, Escape doesn't cancel; the drag still works.
        let _ = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply();
        let pointer = self.conn.query_pointer(self.root)?.reply()?;
        if !pointer.mask.contains(KeyButMask::BUTTON1) {
            self.ungrab();
            bail!("the button was released before the drag started");
        }
        Ok(())
    }

    fn ungrab(&self) {
        let _ = self.conn.ungrab_pointer(CURRENT_TIME);
        let _ = self.conn.ungrab_keyboard(CURRENT_TIME);
        let _ = self.conn.flush();
    }

    /// Follows the pointer until the button is released or Escape pressed.
    /// Released over a window that takes the files, `files` is called for
    /// the `text/uri-list` to give it, and its error ends the drag.
    pub(super) fn run(self, files: impl FnOnce() -> Result<Vec<u8>>) -> Result<Ended> {
        let result = self.follow(files);
        self.ungrab();
        let _ = self.conn.destroy_window(self.source);
        let _ = self.conn.flush();
        result
    }

    fn follow(&self, files: impl FnOnce() -> Result<Vec<u8>>) -> Result<Ended> {
        let mut target: Option<Target> = None;
        let mut at = (0, 0);
        let mut time = CURRENT_TIME;
        let released = loop {
            let mut moved = None;
            let mut released = None;
            let mut any = false;
            while let Some(event) = self.conn.poll_for_event()? {
                any = true;
                match event {
                    Event::MotionNotify(e) => moved = Some((e.root_x, e.root_y, e.time)),
                    Event::ButtonRelease(e) if e.detail == 1 => {
                        released = Some((e.root_x, e.root_y, e.time));
                        break;
                    }
                    Event::KeyPress(e) if Some(e.detail) == self.escape => {
                        self.leave(&mut target)?;
                        return Ok(Ended::Cancelled);
                    }
                    Event::ClientMessage(e) => self.status(&e, &mut target)?,
                    Event::SelectionRequest(e) => self.answer(&e, None)?,
                    _ => {}
                }
            }
            if let Some((x, y, t)) = released.or(moved) {
                at = (x, y);
                time = t;
                self.retarget(at, &mut target)?;
            }
            self.position(at, time, &mut target)?;
            if released.is_some() {
                break time;
            }
            if !any {
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // The answer to the last position says whether the drop is wanted.
        let deadline = Instant::now() + STATUS_WAIT;
        while target.as_ref().is_some_and(|t| t.waiting) && Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::ClientMessage(e)) => self.status(&e, &mut target)?,
                Some(Event::SelectionRequest(e)) => self.answer(&e, None)?,
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        if !target.as_ref().is_some_and(|t| t.accepted && !t.waiting) {
            self.leave(&mut target)?;
            return Ok(Ended::Cancelled);
        }
        // The pointer is the person's again while the files are extracted.
        self.ungrab();
        let list = match files() {
            Ok(list) => list,
            Err(e) => {
                self.leave(&mut target)?;
                return Err(e);
            }
        };
        let Some(target) = target else {
            return Ok(Ended::Cancelled);
        };
        self.send(
            target.window,
            self.atoms.XdndDrop,
            [self.source, 0, released, 0, 0],
        )?;
        let mut deadline = Instant::now() + DROP_WAIT;
        while Instant::now() < deadline {
            match self.conn.poll_for_event()? {
                Some(Event::SelectionRequest(e)) => {
                    self.answer(&e, Some(&list))?;
                    deadline = Instant::now() + DROP_WAIT;
                }
                Some(Event::ClientMessage(e))
                    if e.type_ == self.atoms.XdndFinished
                        && e.data.as_data32()[0] == target.window =>
                {
                    return Ok(Ended::Dropped);
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        // It had the drop and never said it was done; the files stay
        // until the app closes, in case it is still copying them.
        Ok(Ended::Dropped)
    }

    /// Makes the XDND window under `at` the target, leaving the last one.
    fn retarget(&self, at: (i16, i16), target: &mut Option<Target>) -> Result<()> {
        let found = self.window_at(at);
        if target.as_ref().map(|t| t.window) == found.map(|(w, _)| w) {
            return Ok(());
        }
        self.leave(target)?;
        if let Some((window, version)) = found {
            self.send(
                window,
                self.atoms.XdndEnter,
                [self.source, version << 24, self.atoms.URI_LIST, 0, 0],
            )?;
            *target = Some(Target {
                window,
                accepted: false,
                waiting: false,
                sent: None,
            });
        }
        self.cursor(false);
        Ok(())
    }

    /// Tells the target where the pointer is, unless it hasn't answered
    /// the last position or the pointer hasn't moved since.
    fn position(&self, at: (i16, i16), time: u32, target: &mut Option<Target>) -> Result<()> {
        let Some(t) = target else { return Ok(()) };
        if t.waiting || t.sent == Some(at) {
            return Ok(());
        }
        let xy = (u32::from(at.0 as u16) << 16) | u32::from(at.1 as u16);
        self.send(
            t.window,
            self.atoms.XdndPosition,
            [self.source, 0, xy, time, self.atoms.XdndActionCopy],
        )?;
        t.waiting = true;
        t.sent = Some(at);
        Ok(())
    }

    fn status(&self, e: &ClientMessageEvent, target: &mut Option<Target>) -> Result<()> {
        let data = e.data.as_data32();
        let Some(t) = target else { return Ok(()) };
        if e.type_ != self.atoms.XdndStatus || data[0] != t.window {
            return Ok(());
        }
        t.waiting = false;
        // Copy is the only action offered. A target that moves instead
        // takes the files out of this app's temporary folder, which is
        // fine too.
        t.accepted = data[1] & 1 == 1;
        self.cursor(t.accepted);
        Ok(())
    }

    fn leave(&self, target: &mut Option<Target>) -> Result<()> {
        if let Some(t) = target.take() {
            self.send(t.window, self.atoms.XdndLeave, [self.source, 0, 0, 0, 0])?;
        }
        Ok(())
    }

    fn cursor(&self, accepted: bool) {
        let cursor = if accepted {
            self.copy_cursor
        } else {
            self.no_cursor
        };
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        let _ = self
            .conn
            .change_active_pointer_grab(cursor, CURRENT_TIME, mask);
    }

    /// The window under `at` that takes drops, and the XDND version to
    /// speak with it. Window managers put each window in a frame of their
    /// own, so this goes down from the root until a window says it's aware.
    /// Windows can go away meanwhile; one that has is no target.
    fn window_at(&self, (x, y): (i16, i16)) -> Option<(Window, u32)> {
        let mut parent = self.root;
        for _ in 0..16 {
            let child = self
                .conn
                .translate_coordinates(self.root, parent, x, y)
                .ok()?
                .reply()
                .ok()?
                .child;
            if child == NONE || child == self.exclude || child == self.source {
                return None;
            }
            let aware = self
                .conn
                .get_property(false, child, self.atoms.XdndAware, AtomEnum::ATOM, 0, 1)
                .ok()?
                .reply()
                .ok()?;
            if let Some(version) = aware.value32().and_then(|mut v| v.next()) {
                return (version >= 3 && !self.ours(child))
                    .then_some((child, version.min(VERSION)));
            }
            parent = child;
        }
        None
    }

    /// Whether `window` is another window of this app, such as a task
    /// window: winit names the process on each. None of them takes files
    /// for anything but opening them as archives.
    fn ours(&self, window: Window) -> bool {
        self.conn
            .get_property(
                false,
                window,
                self.atoms._NET_WM_PID,
                AtomEnum::CARDINAL,
                0,
                1,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().and_then(|mut v| v.next()))
            .is_some_and(|pid| pid == std::process::id())
    }

    fn send(&self, window: Window, kind: u32, data: [u32; 5]) -> Result<()> {
        let event = ClientMessageEvent::new(32, window, kind, data);
        self.conn
            .send_event(false, window, EventMask::NO_EVENT, event)?;
        self.conn.flush()?;
        Ok(())
    }

    /// Answers a request for the selection: the list of types, or the files
    /// once `list` is there. Anything else is refused.
    fn answer(&self, e: &SelectionRequestEvent, list: Option<&[u8]>) -> Result<()> {
        answer(
            &self.conn,
            &self.atoms,
            self.atoms.XdndSelection,
            e,
            &[(self.atoms.URI_LIST, list)],
        )
    }
}

fn answer(
    conn: &RustConnection,
    atoms: &Atoms,
    selection: u32,
    e: &SelectionRequestEvent,
    formats: &[(u32, Option<&[u8]>)],
) -> Result<()> {
    let property = if e.property == NONE {
        e.target
    } else {
        e.property
    };
    let given = if e.selection != selection {
        false
    } else if e.target == atoms.TARGETS {
        let targets: Vec<_> = std::iter::once(atoms.TARGETS)
            .chain(formats.iter().map(|f| f.0))
            .collect();
        conn.change_property32(
            PropMode::REPLACE,
            e.requestor,
            property,
            AtomEnum::ATOM,
            &targets,
        )?;
        true
    } else if let Some((_, Some(list))) = formats.iter().find(|f| f.0 == e.target)
        && list.len() + 64 < conn.maximum_request_bytes()
    {
        conn.change_property8(PropMode::REPLACE, e.requestor, property, e.target, list)?;
        true
    } else {
        false
    };
    let notify = SelectionNotifyEvent {
        response_type: SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: e.time,
        requestor: e.requestor,
        selection: e.selection,
        target: e.target,
        property: if given { property } else { NONE },
    };
    conn.send_event(false, e.requestor, EventMask::NO_EVENT, notify)?;
    conn.flush()?;
    Ok(())
}

/// The key that sends Escape on this keyboard, if any does.
fn escape_keycode(conn: &RustConnection) -> Option<u8> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(min, max - min + 1)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    let index = map.keysyms.chunks(per).position(|k| k.contains(&ESCAPE))?;
    u8::try_from(index).ok().map(|i| min + i)
}

/// The theme's drag cursors, for a drop taken and one refused; the root
/// window's cursor (`NONE`) where the theme has none.
fn cursors(conn: &RustConnection, screen: usize) -> (u32, u32) {
    let load = || -> Option<(u32, u32)> {
        let db = x11rb::resource_manager::new_from_default(conn).ok()?;
        let handle = x11rb::cursor::Handle::new(conn, screen, &db)
            .ok()?
            .reply()
            .ok()?;
        let copy = handle.load_cursor(conn, "dnd-copy").ok()?;
        let no = handle.load_cursor(conn, "dnd-no-drop").ok()?;
        Some((copy, no))
    };
    load().unwrap_or((NONE, NONE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
    use x11rb::protocol::xtest::ConnectionExt as _;

    /// The X server the test runs on, or `None` to skip it. CI runs it
    /// under Xvfb with `HATCHZIP_EXPECT_X11` set, where skipping fails.
    fn display() -> Option<()> {
        if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
            return Some(());
        }
        assert!(
            std::env::var_os("HATCHZIP_EXPECT_X11").is_none(),
            "HATCHZIP_EXPECT_X11 is set but there is no DISPLAY"
        );
        eprintln!("no DISPLAY; skipping the X11 drag test");
        None
    }

    /// A window that takes drops as a file manager's does, driven by the
    /// test, and the pointer, moved with XTEST.
    struct Desk {
        conn: RustConnection,
        root: Window,
        atoms: Atoms,
        target: Window,
    }

    impl Desk {
        fn new() -> Self {
            let (conn, screen) = x11rb::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let atoms = Atoms::new(&conn).unwrap().reply().unwrap();
            let target = conn.generate_id().unwrap();
            conn.create_window(
                COPY_DEPTH_FROM_PARENT,
                target,
                root,
                100,
                100,
                200,
                200,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            )
            .unwrap();
            conn.change_property32(
                PropMode::REPLACE,
                target,
                atoms.XdndAware,
                AtomEnum::ATOM,
                &[5],
            )
            .unwrap();
            conn.map_window(target).unwrap();
            conn.sync().unwrap();
            Self {
                conn,
                root,
                atoms,
                target,
            }
        }

        fn pointer(&self, kind: u8, detail: u8, at: (i16, i16)) {
            self.conn
                .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, at.0, at.1, 0)
                .unwrap();
            self.conn.sync().unwrap();
        }

        fn send(&self, to: Window, kind: u32, data: [u32; 5]) {
            let event = ClientMessageEvent::new(32, to, kind, data);
            self.conn
                .send_event(false, to, EventMask::NO_EVENT, event)
                .unwrap();
            self.conn.flush().unwrap();
        }

        /// Presses the button outside the target, starts a drag from there,
        /// moves onto the target and answers as a target that `takes` the
        /// files, or not. Returns how the drag ended, whether it asked for
        /// the files, and the list the target received.
        fn drag(&self, takes: bool, list: &'static [u8]) -> (Result<Ended>, bool, Option<Vec<u8>>) {
            self.pointer(MOTION_NOTIFY_EVENT, 0, (20, 20));
            self.pointer(BUTTON_PRESS_EVENT, 1, (0, 0));
            let session = Session::new(NONE).unwrap();
            session.grab().unwrap();
            let asked = Arc::new(AtomicBool::new(false));
            let a = asked.clone();
            let drag = std::thread::spawn(move || {
                session.run(move || {
                    a.store(true, Ordering::SeqCst);
                    Ok(list.to_vec())
                })
            });
            self.pointer(MOTION_NOTIFY_EVENT, 0, (150, 150));
            let mut source = NONE;
            let mut received = None;
            let mut released = false;
            let deadline = Instant::now() + Duration::from_secs(20);
            let done = loop {
                assert!(Instant::now() < deadline, "the drag never finished");
                let Some(event) = self.conn.poll_for_event().unwrap() else {
                    if drag.is_finished() {
                        break drag.join().unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                match event {
                    Event::ClientMessage(e) if e.type_ == self.atoms.XdndEnter => {
                        let d = e.data.as_data32();
                        source = d[0];
                        assert_eq!(d[1] >> 24, 5, "the version");
                        assert_eq!(d[2], self.atoms.URI_LIST, "the one type offered");
                    }
                    Event::ClientMessage(e) if e.type_ == self.atoms.XdndPosition => {
                        let d = e.data.as_data32();
                        assert_eq!(d[0], source);
                        assert_eq!(d[2], (150 << 16) | 150, "root coordinates");
                        assert_eq!(d[4], self.atoms.XdndActionCopy);
                        let action = if takes {
                            self.atoms.XdndActionCopy
                        } else {
                            NONE
                        };
                        self.send(
                            source,
                            self.atoms.XdndStatus,
                            [self.target, u32::from(takes), 0, 0, action],
                        );
                        if !released {
                            released = true;
                            self.pointer(BUTTON_RELEASE_EVENT, 1, (0, 0));
                        }
                    }
                    Event::ClientMessage(e) if e.type_ == self.atoms.XdndDrop => {
                        let d = e.data.as_data32();
                        assert_eq!(d[0], source);
                        self.conn
                            .convert_selection(
                                self.target,
                                self.atoms.XdndSelection,
                                self.atoms.URI_LIST,
                                self.atoms.XdndSelection,
                                d[2],
                            )
                            .unwrap();
                        self.conn.flush().unwrap();
                    }
                    Event::SelectionNotify(e) => {
                        assert_eq!(e.property, self.atoms.XdndSelection, "the list was given");
                        let reply = self
                            .conn
                            .get_property(
                                true,
                                self.target,
                                e.property,
                                AtomEnum::ANY,
                                0,
                                u32::MAX / 4,
                            )
                            .unwrap()
                            .reply()
                            .unwrap();
                        assert_eq!(reply.type_, self.atoms.URI_LIST);
                        received = Some(reply.value);
                        self.send(
                            source,
                            self.atoms.XdndFinished,
                            [self.target, 1, self.atoms.XdndActionCopy, 0, 0],
                        );
                    }
                    _ => {}
                }
            };
            (done, asked.load(Ordering::SeqCst), received)
        }
    }

    #[test]
    fn x11_clipboard_serves_both_file_formats_until_replaced() {
        // Never replace the developer's clipboard on a live desktop.
        if std::env::var_os("HATCHZIP_EXPECT_X11").is_none() || display().is_none() {
            return;
        }
        let (conn, _, atoms, target) = selection_window().unwrap();
        let read = |kind| {
            conn.convert_selection(target, atoms.CLIPBOARD, kind, atoms.CLIPBOARD, CURRENT_TIME)
                .unwrap();
            conn.flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline, "clipboard did not answer");
                if let Some(Event::SelectionNotify(e)) = conn.poll_for_event().unwrap() {
                    assert_eq!(e.property, atoms.CLIPBOARD);
                    return conn
                        .get_property(true, target, e.property, AtomEnum::ANY, 0, 4096)
                        .unwrap()
                        .reply()
                        .unwrap();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        copy(super::super::Clipboard::new(&[
            "/tmp/a b".into(),
            "/tmp/d".into(),
        ]))
        .unwrap();
        let types = read(atoms.TARGETS).value32().unwrap().collect::<Vec<_>>();
        assert!(types.contains(&atoms.URI_LIST) && types.contains(&atoms.GNOME_FILES));
        assert_eq!(
            read(atoms.URI_LIST).value,
            b"file:///tmp/a%20b\r\nfile:///tmp/d\r\n"
        );
        assert_eq!(
            read(atoms.GNOME_FILES).value,
            b"copy\nfile:///tmp/a%20b\nfile:///tmp/d"
        );
        copy(super::super::Clipboard::new(&["/tmp/replacement".into()])).unwrap();
        assert_eq!(read(atoms.URI_LIST).value, b"file:///tmp/replacement\r\n");
    }

    #[test]
    fn x11_drag_gives_the_files_only_to_a_target_that_takes_them() {
        if display().is_none() {
            return;
        }
        let desk = Desk::new();
        let list: &'static [u8] = b"file:///tmp/hatchzip-drag-1/0/out/a%20b.txt\r\n";

        let (ended, asked, received) = desk.drag(true, list);
        assert!(matches!(ended.unwrap(), Ended::Dropped));
        assert!(asked, "the files were made for the drop");
        assert_eq!(received.as_deref(), Some(list));

        let (ended, asked, received) = desk.drag(false, list);
        assert!(matches!(ended.unwrap(), Ended::Cancelled));
        assert!(!asked, "nothing is extracted for a target that refuses");
        assert_eq!(received, None);
    }
}

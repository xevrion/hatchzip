//! Copying and dragging files on Wayland, through the core protocol's data device,
//! offering `text/uri-list`, which Nautilus, Dolphin, Thunar and Nemo take.
//!
//! winit has no drag source, and a compositor starts a drag only for the
//! client and the press that the window got, so this works on winit's own
//! connection, with an event queue of its own. Its pointer sees the same
//! presses as winit's, which gives the serial the drag needs. Everything is
//! dispatched on the UI thread, from a timer: nothing else ever reads
//! winit's connection, which winit closes when the app ends.
//!
//! The compositor tells the source nothing about the release; the target
//! asks for the list right after the drop and Qt waits only a second for
//! it. So the files are extracted from the moment the drag starts, and the
//! work is given up, and removed, when it ends without a drop.

use std::cell::{OnceCell, RefCell};
use std::ffi::c_void;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use slint::{Timer, TimerMode};
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::WlDataOffer;
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};

use crate::drag::Drag;

const URI_LIST: &str = "text/uri-list";
const GNOME_FILES: &str = "x-special/gnome-copied-files";

/// Answer requests well within Qt's second. When idle the queue is only
/// drained to prevent input events from piling up.
const DRAGGING: Duration = Duration::from_millis(15);
const COPYING: Duration = Duration::from_millis(50);
const IDLE: Duration = Duration::from_secs(1);

thread_local! {
    /// Never dropped: destroying the queue touches the connection, which
    /// winit may already have closed when the app ends.
    static WAYLAND: RefCell<Option<ManuallyDrop<Wayland>>> = const { RefCell::new(None) };
}

struct Wayland {
    conn: Connection,
    queue: EventQueue<Listener>,
    listener: Listener,
    timer: Timer,
}

/// What the queue's events have told so far.
#[derive(Default)]
struct Listener {
    seat: Option<WlSeat>,
    manager: Option<WlDataDeviceManager>,
    device: OnceCell<WlDataDevice>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    /// Only valid while the seat has keyboard focus on this client.
    serial: Option<u32>,
    clipboard: Option<WlDataSource>,
    /// The serial of the button press held on the window, if one is: a
    /// drag started with an older one is ignored by the compositor, which
    /// then never ends it either.
    pressed: Option<u32>,
    /// The drag this app started and the compositor has not ended yet.
    dragging: Option<(WlDataSource, Arc<Dropping>)>,
    /// The drag over this app's window. Nothing here takes it.
    offer: Option<WlDataOffer>,
}

impl Listener {
    /// A compositor can send a separate drag offer to every device for
    /// the same seat. Replacing one offer with another can cancel the drag.
    fn device(&self, qh: &QueueHandle<Self>) -> Option<(&WlDataDeviceManager, &WlDataDevice)> {
        let manager = self.manager.as_ref()?;
        let seat = self.seat.as_ref()?;
        let device = self
            .device
            .get_or_init(|| manager.get_data_device(seat, qh, ()));
        Some((manager, device))
    }

    fn input(&mut self, serial: u32) {
        // A pointer button can arrive even after keyboard focus moved away.
        if self.serial.is_some() {
            self.serial = Some(serial);
        }
    }
}

/// Sets up the queue on winit's connection, once, for the first window.
/// Called for every event of every window, so most calls return at once.
pub(super) fn prepare(display: NonNull<c_void>) {
    if WAYLAND.with(|w| w.borrow().is_some()) {
        // Bind the seat and its input devices as soon as winit has read
        // their events, even if Copy comes before the first idle tick.
        if WAYLAND.with(|w| {
            w.borrow()
                .as_ref()
                .is_some_and(|w| w.listener.serial.is_none())
        }) {
            poll();
        }
        return;
    }
    // SAFETY: winit's wl_display, open until the event loop ends; this
    // connection never closes it, and every use of it is on this thread,
    // the event loop's, while that runs.
    let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
    let conn = Connection::from_backend(backend);
    let queue = conn.new_event_queue::<Listener>();
    conn.display().get_registry(&queue.handle(), ());
    let _ = conn.flush();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, IDLE, poll);
    let wayland = Wayland {
        conn,
        queue,
        listener: Listener::default(),
        timer,
    };
    WAYLAND.with(|w| *w.borrow_mut() = Some(ManuallyDrop::new(wayland)));
}

/// Handles what winit has read for this queue since the last time.
fn poll() {
    WAYLAND.with(|w| {
        if let Some(w) = w.borrow_mut().as_mut() {
            let Wayland {
                conn,
                queue,
                listener,
                ..
            } = &mut **w;
            let _ = queue.dispatch_pending(listener);
            let _ = conn.flush();
        }
    });
}

fn update_interval() {
    WAYLAND.with(|w| {
        if let Some(w) = w.borrow().as_ref() {
            let interval = if w.listener.dragging.is_some() {
                DRAGGING
            } else if w.listener.clipboard.is_some() {
                COPYING
            } else {
                IDLE
            };
            w.timer.start(TimerMode::Repeated, interval, poll);
        }
    });
}

/// Use the focused client's seat. A separate Wayland connection cannot
/// set the selection on compositors that require a recent input serial.
pub(super) fn copy(data: super::Clipboard) -> Result<()> {
    poll();
    WAYLAND.with(|w| -> Result<()> {
        let mut w = w.borrow_mut();
        let w = w.as_mut().context("no Wayland connection")?;
        let qh = w.queue.handle();
        let l = &mut w.listener;
        // set_selection has no reply. Without focus the compositor can
        // silently ignore it, for example after switching to the file manager.
        let serial = l.serial.context(crate::platform::ClipboardFocusLost)?;
        let (manager, device) = l.device(&qh).context("no Wayland data device")?;
        let source = manager.create_data_source(&qh, Arc::new(data));
        source.offer(URI_LIST.to_owned());
        source.offer(GNOME_FILES.to_owned());
        device.set_selection(Some(&source), serial);
        if let Some(old) = l.clipboard.replace(source) {
            old.destroy();
        }
        w.conn.flush()?;
        Ok(())
    })?;
    update_interval();
    Ok(())
}

/// Starts dragging `drag` from `surface`, winit's surface of the window
/// whose press this is. False when the compositor can't be asked.
pub(super) fn start(surface: NonNull<c_void>, drag: Drag) -> bool {
    poll();
    let started = WAYLAND.with(|w| {
        let mut w = w.borrow_mut();
        let w = w.as_mut()?;
        let l = &w.listener;
        let serial = l.pressed?;
        if l.dragging.is_some() {
            return None;
        }
        let qh = w.queue.handle();
        let (manager, device) = l.device(&qh)?;
        // SAFETY: winit's wl_surface for the window, alive while the window
        // is, which outlasts this call made from one of its events.
        let id =
            unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.as_ptr().cast()) }.ok()?;
        let surface = WlSurface::from_id(&w.conn, id).ok()?;
        let work = match crate::drag::new_work() {
            Ok(work) => work,
            Err(e) => {
                crate::main_window::drag_failed(e);
                return None;
            }
        };
        let list = super::uri_list(drag.paths(&work));
        let dropping = Dropping::start(drag, work, list);
        let source = manager.create_data_source(&qh, dropping.clone());
        source.offer(URI_LIST.to_owned());
        source.set_actions(DndAction::Copy);
        device.start_drag(Some(&source), &surface, None, serial);
        let _ = w.conn.flush();
        w.listener.dragging = Some((source, dropping));
        Some(())
    });
    if started.is_some() {
        update_interval();
    }
    started.is_some()
}

/// One drag, from its start to the end the compositor reports.
struct Dropping {
    work: PathBuf,
    /// The `text/uri-list` of where the entries are once extracted.
    list: Vec<u8>,
    /// The extraction's result, once it is done.
    extracted: Arc<(Mutex<Option<Result<()>>>, Condvar)>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// A target took the drop; the compositor no longer has the pointer.
    performed: AtomicBool,
    ended: AtomicBool,
}

impl Dropping {
    fn start(drag: Drag, work: PathBuf, list: Vec<u8>) -> Arc<Self> {
        let extracted = Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = {
            let (extracted, stop, work) = (extracted.clone(), stop.clone(), work.clone());
            // Held from now, not from when the thread gets going, so no run
            // that changes the archive starts in between.
            let busy = crate::drag::Busy::start();
            std::thread::spawn(move || {
                let _busy = busy;
                let result = crate::drag::extract_all_until(&drag, &work, &stop);
                let (done, ready) = &*extracted;
                *lock(done) = Some(result);
                ready.notify_all();
            })
        };
        Arc::new(Self {
            work,
            list,
            extracted,
            stop,
            worker: Mutex::new(Some(worker)),
            performed: AtomicBool::new(false),
            ended: AtomicBool::new(false),
        })
    }

    /// The target asks for the files: they are given once extracted, off
    /// the UI thread. If the extraction failed it gets nothing, and the
    /// error is shown when the drag ends.
    fn send(self: &Arc<Self>, mime: &str, fd: OwnedFd) {
        if mime != URI_LIST {
            return;
        }
        let this = self.clone();
        std::thread::spawn(move || {
            let (done, ready) = &*this.extracted;
            let mut result = lock(done);
            while result.is_none() {
                result = ready.wait(result).unwrap_or_else(|p| p.into_inner());
            }
            if matches!(*result, Some(Ok(()))) {
                drop(result);
                let _ = std::fs::File::from(fd).write_all(&this.list);
            }
        });
    }

    /// The compositor says the drag is over: `dropped` when a target took
    /// it. Without a drop, the extraction is stopped and its folder
    /// removed; with one, the folder stays until the app closes, as the
    /// target may still be copying from it.
    fn end(self: &Arc<Self>, source: &WlDataSource, dropped: bool) {
        if self.ended.swap(true, Ordering::SeqCst) {
            return;
        }
        source.destroy();
        // Called from inside `poll`, which holds the queue.
        Timer::single_shot(Duration::ZERO, update_interval);
        let this = self.clone();
        std::thread::spawn(move || {
            // Read before any stop, so only a failure of its own counts.
            // An error is left in its place, so a request for the files
            // that comes in late still finds the extraction over.
            let failed = match lock(&this.extracted.0).as_mut() {
                Some(result @ Err(_)) => {
                    std::mem::replace(result, Err(anyhow::anyhow!("the extraction failed"))).err()
                }
                _ => None,
            };
            if !dropped {
                this.stop.store(true, Ordering::SeqCst);
                if let Some(worker) = lock(&this.worker).take() {
                    let _ = worker.join();
                }
                let _ = std::fs::remove_dir_all(&this.work);
            }
            if let Some(e) = failed {
                crate::main_window::drag_failed(e);
            }
            crate::main_window::drag_ended();
        });
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Dispatch<WlRegistry, ()> for Listener {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_seat" if state.seat.is_none() => {
                state.seat = Some(registry.bind(name, version.min(5), qh, ()));
            }
            // Version 3 has the drag actions and the end of a drop.
            "wl_data_device_manager" if state.manager.is_none() && version >= 3 => {
                state.manager = Some(registry.bind(name, 3, qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Listener {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Asking a seat without a pointer for one is a protocol error,
        // which would end winit's connection too.
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
            if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Listener {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { serial, .. } => state.serial = Some(serial),
            wl_keyboard::Event::Leave { .. } => state.serial = None,
            wl_keyboard::Event::Key { serial, .. } => state.input(serial),
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for Listener {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let wl_pointer::Event::Button {
            serial,
            state: WEnum::Value(pressed),
            ..
        } = event
        else {
            return;
        };
        state.input(serial);
        if pressed == wl_pointer::ButtonState::Pressed {
            state.pressed = Some(serial);
            return;
        }
        state.pressed = None;
        // A drag the compositor took holds the pointer until it ends, so a
        // release that still reaches the window means it never started.
        if let Some((source, dropping)) = state.dragging.take() {
            if dropping.performed.load(Ordering::SeqCst) {
                state.dragging = Some((source, dropping));
            } else {
                dropping.end(&source, false);
            }
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Listener {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter { id, .. } => {
                if let Some(old) = std::mem::replace(&mut state.offer, id) {
                    old.destroy();
                }
            }
            wl_data_device::Event::Leave | wl_data_device::Event::Drop => {
                if let Some(offer) = state.offer.take() {
                    offer.destroy();
                }
            }
            wl_data_device::Event::Selection { id: Some(offer) } => offer.destroy(),
            _ => {}
        }
    }

    event_created_child!(Listener, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataSource, Arc<super::Clipboard>> for Listener {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        data: &Arc<super::Clipboard>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                // A slow reader must never stall the window's event loop.
                let data = data.clone();
                std::thread::spawn(move || {
                    let bytes = match mime_type.as_str() {
                        URI_LIST => &data.uris,
                        GNOME_FILES => &data.gnome,
                        _ => return,
                    };
                    let _ = std::fs::File::from(fd).write_all(bytes);
                });
            }
            wl_data_source::Event::Cancelled => {
                if let Some(source) = state.clipboard.take_if(|s| s == source) {
                    source.destroy();
                    Timer::single_shot(Duration::ZERO, update_interval);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataSource, Arc<Dropping>> for Listener {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        dropping: &Arc<Dropping>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let dropped = match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                dropping.send(&mime_type, fd);
                return;
            }
            wl_data_source::Event::DndDropPerformed => {
                dropping.performed.store(true, Ordering::SeqCst);
                return;
            }
            wl_data_source::Event::DndFinished => true,
            wl_data_source::Event::Cancelled => false,
            _ => return,
        };
        if state
            .dragging
            .as_ref()
            .is_some_and(|(_, d)| Arc::ptr_eq(d, dropping))
        {
            state.dragging = None;
        }
        dropping.end(source, dropped);
    }
}

delegate_noop!(Listener: WlDataDeviceManager);
delegate_noop!(Listener: ignore WlDataOffer);

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn clipboard_and_drag_share_one_device_and_focus_controls_the_serial() {
        // Creating proxies sends requests without needing a reply. Keep
        // the peer open so this can run without a desktop or compositor.
        let (client, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<Listener>();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut listener = Listener {
            seat: Some(registry.bind(1, 5, &qh, ())),
            manager: Some(registry.bind(2, 3, &qh, ())),
            ..Listener::default()
        };
        let clipboard = listener.device(&qh).unwrap().1.clone();
        let drag = listener.device(&qh).unwrap().1;
        assert_eq!(&clipboard, drag);

        let keyboard = listener.seat.as_ref().unwrap().get_keyboard(&qh, ());
        let surface = WlSurface::inert(conn.backend().downgrade());
        let enter = wl_keyboard::Event::Enter {
            serial: 10,
            surface: surface.clone(),
            keys: Vec::new(),
        };
        Listener::event(&mut listener, &keyboard, enter, &(), &conn, &qh);
        listener.input(11);
        assert_eq!(listener.serial, Some(11));
        let leave = wl_keyboard::Event::Leave {
            serial: 12,
            surface,
        };
        Listener::event(&mut listener, &keyboard, leave, &(), &conn, &qh);
        listener.input(13);
        assert_eq!(listener.serial, None);
    }
}

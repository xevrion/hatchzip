use std::cell::RefCell;
use std::path::{Path, PathBuf};

use block2::DynBlock;
use objc2::ffi;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession,
    NSDraggingSource, NSEventType, NSFilePromiseProvider, NSFilePromiseProviderDelegate,
    NSPasteboard, NSPasteboardWriting, NSView, NSWorkspace,
};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSCocoaErrorDomain, NSError, NSOperationQueue, NSPoint, NSRect,
    NSSize, NSString, NSURL,
};
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::drag::{Drag, Source};

fn folder_command(path: &Path) -> std::process::Command {
    let mut open = std::process::Command::new("/usr/bin/open");
    // Opening a package can run it. If AppKit cannot be given the exact
    // path, reveal it too rather than classifying a lossy conversion.
    if path
        .to_str()
        .is_none_or(|s| NSWorkspace::sharedWorkspace().isFilePackageAtPath(&NSString::from_str(s)))
    {
        open.arg("-R");
    }
    open.arg(path);
    open
}

pub(crate) fn open_folder(path: &Path) -> std::io::Result<()> {
    if folder_command(path).status()?.success() {
        Ok(())
    } else {
        Err(std::io::Error::other("Finder could not show the folder"))
    }
}

pub(super) fn system_motion(apply: impl FnOnce(bool)) {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    apply(
        *REDUCED.get_or_init(|| {
            NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
        }),
    );
}

/// The preview directory belongs to this user and the file is read-only.
pub(crate) fn new_preview_dir() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    tempfile::Builder::new()
        .prefix(crate::open_entry::PREVIEW_PREFIX)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

pub(crate) fn mark_preview_readonly(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
}

pub(crate) fn remove_preview_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub(crate) fn remove_preview_dir(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

pub(crate) fn open_preview(path: &Path) -> anyhow::Result<()> {
    use anyhow::Context;

    open::that_detached(path).context("opening the preview in its default app")
}

pub(crate) fn copy_download_mark(_archive: &Path, _entry: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Renames `from` to `to`, failing with `AlreadyExists` if anything is at
/// `to` when the rename happens, where a plain rename would replace it.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (f, t) = (c(from)?, c(to)?);
    // SAFETY: both strings are NUL-terminated and outlive the call, which
    // keeps neither.
    if unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        // A volume with no exclusive rename, such as some network and FAT
        // volumes.
        Some(libc::ENOTSUP | libc::EINVAL) => super::rename_checked(from, to),
        _ => Err(e),
    }
}

/// Characters an entry name can't hold here. Only `/` and NUL are special,
/// and the path is already split on `/`, so `notes: 2024.txt` is a plain name.
pub(crate) const NAME_REFUSED_CHARS: &[char] = &[];

/// The settings switch, named after this system's file manager.
pub const SHELL_MENU_NAME: super::ShellMenuName = super::ShellMenuName::Finder;

/// Finder's Quick Actions.
pub fn shell_menu() -> bool {
    true
}

/// Nothing registers the Quick Actions again when the app is updated, so
/// the app adds the ones a newer version has when it starts.
pub const REPAIRS_SHELL_MENU: bool = true;

/// Whether stderr reaches the user, or at least a terminal or log.
pub const HAS_CONSOLE: bool = true;

/// The menu bar is the system's, at the top of the screen.
pub const IN_WINDOW_MENU: bool = false;

/// The windows follow the Mac's layout, type sizes and colors, as the
/// Cupertino style they are built with does.
pub const MAC_LOOK: bool = true;

/// Let Slint pick its default renderer (FemtoVG) when SLINT_BACKEND is unset.
pub const DEFAULT_RENDERER: Option<&str> = None;

/// The dmg for the architecture of this build. The releases ship one per
/// Mac architecture, and the newer app must match the one being replaced.
fn dmg_for(aarch64: bool) -> &'static str {
    if aarch64 {
        "HatchZip-aarch64.dmg"
    } else {
        "HatchZip-x86_64.dmg"
    }
}

/// Help > Check for updates opens the dmg for this Mac. The app itself
/// never connects to the network.
pub fn update_url() -> String {
    super::download_url(dmg_for(cfg!(target_arch = "aarch64")))
}

/// A Homebrew cask keeps a folder for each installed cask in its Caskroom,
/// under `/opt/homebrew` on Apple silicon and `/usr/local` on Intel. The app
/// itself is copied to /Applications like a dmg install, so that folder is
/// the cheap tell. `brew upgrade` updates it only when the person runs it.
pub fn update_channel() -> super::Channel {
    let cask = [
        "/opt/homebrew/Caskroom/hatchzip",
        "/usr/local/Caskroom/hatchzip",
    ]
    .iter()
    .any(|dir| Path::new(dir).is_dir());
    if cask {
        super::Channel::Manager {
            name: "Homebrew",
            command: "brew upgrade --cask xevrion/tap/hatchzip",
            updates_itself: false,
        }
    } else {
        super::Channel::Download
    }
}

/// AppImages exist only on Linux.
pub fn appimage() -> Option<PathBuf> {
    None
}

/// The faces with real bold weights for these scripts. `""` keeps the
/// system font.
///
/// Chinese: fontique cannot draw the outlines PingFang ships in on macOS,
/// so asking for it falls through to Heiti SC, whose Light and Medium are
/// weights 300 and 400: text and headings both drew at 400. Hiragino Sans
/// GB is in every macOS and has W3 (300) and W6 (600), so text gets W3 and
/// a 600 heading gets W6. Devanagari: the fallback has tight line metrics.
pub fn font_family(language: &str) -> &'static str {
    match language {
        "zh_CN" => "Hiragino Sans GB",
        "hi" => "Kohinoor Devanagari",
        _ => "",
    }
}

/// A path as the Finder's path bar spells it, which here is the path
/// itself.
pub fn shown_path(path: &Path) -> String {
    path.display().to_string()
}

/// The Quick Actions hand over the whole selection at once (`"$@"`), so the
/// queue only has to take right-clicks made while a window is running.
pub const ONE_PROCESS_PER_FILE: bool = false;

/// The right-click queue's lock and job files, next to the settings, which
/// only this user can write.
pub fn queue_dir() -> Option<PathBuf> {
    Some(config_dir()?.join("queue"))
}

/// `~/Library/Application Support/HatchZip`.
pub fn config_dir() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join("Library/Application Support/HatchZip"))
}

type OnOpen = Box<dyn Fn(PathBuf)>;

thread_local! {
    static ON_OPEN: RefCell<Option<OnOpen>> = const { RefCell::new(None) };
}

/// Finder hands the files of "Open With" and double-click to the app as an
/// Apple event, never as arguments. winit's application delegate doesn't
/// answer `application:openURLs:`, so AppKit falls back to its document
/// system, which refuses with "HatchZip cannot open files in the Archive
/// format". This teaches the delegate that method, passing each file to
/// `on_open`. Call it once the event loop exists, which is when winit sets
/// its delegate, and before it runs, when the event arrives.
pub fn forward_opened_files(on_open: impl Fn(PathBuf) + 'static) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(delegate) = app.delegate() else {
        return;
    };
    ON_OPEN.with(|f| *f.borrow_mut() = Some(Box::new(on_open)));
    let object: &AnyObject = delegate.as_ref();
    let class: *const AnyClass = object.class();
    type OpenUrls = extern "C-unwind" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>);
    // SAFETY: the function takes the receiver, the selector and two objects
    // and returns nothing, as the type encoding says. A delegate that has the
    // method already, such as from a later winit, keeps its own.
    unsafe {
        let imp = std::mem::transmute::<OpenUrls, Imp>(open_urls);
        let _ = ffi::class_addMethod(
            class.cast_mut(),
            sel!(application:openURLs:),
            imp,
            c"v@:@@".as_ptr(),
        );
    }
}

extern "C-unwind" fn open_urls(
    _this: &AnyObject,
    _cmd: Sel,
    _app: &NSApplication,
    urls: &NSArray<NSURL>,
) {
    for url in urls.iter() {
        if let Some(path) = url.to_file_path() {
            ON_OPEN.with(|f| {
                if let Some(f) = &*f.borrow() {
                    f(path);
                }
            });
        }
    }
}

pub fn copy_files(_window: &slint::Window, paths: &[PathBuf]) -> anyhow::Result<()> {
    write_files(&NSPasteboard::generalPasteboard(), paths)
}

fn write_files(board: &NSPasteboard, paths: &[PathBuf]) -> anyhow::Result<()> {
    use anyhow::Context;
    let urls = paths
        .iter()
        .map(|path| {
            NSURL::from_path(path, path.is_dir(), None)
                .map(ProtocolObject::<dyn NSPasteboardWriting>::from_retained)
                .context("creating the file URL")
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let objects = NSArray::from_retained_slice(&urls);
    board.clearContents();
    anyhow::ensure!(
        board.writeObjects(&objects),
        "writing file URLs to the pasteboard"
    );
    Ok(())
}

/// Rows dragged out go to the Finder as file promises.
pub const DRAG_OUT: bool = true;

/// Dragged entries go under the system's temporary folder, which the file
/// manager can read.
pub fn drag_temp_dir() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// Nothing to set up before a drag here: the system starts one from the
/// event the window is handling.
pub fn prepare_drag_out(_window: &slint::winit_030::winit::window::Window) {}

/// The Finder asks for each entry on a thread of its own once it knows the
/// folder, and the window keeps working meanwhile, so any size goes.
pub const DRAG_LIMIT: Option<u64> = None;

/// One entry the Finder is promised.
struct PromiseIvars {
    source: Source,
    entry: PathBuf,
    name: String,
    /// Where the Finder's request to write it is served: not the main
    /// thread, which would hang the window for as long as it takes.
    queue: Retained<NSOperationQueue>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and Promise
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[name = "HatchZipFilePromise"]
    #[ivars = PromiseIvars]
    struct Promise;

    unsafe impl NSObjectProtocol for Promise {}

    unsafe impl NSFilePromiseProviderDelegate for Promise {
        #[unsafe(method_id(filePromiseProvider:fileNameForType:))]
        fn file_name(
            &self,
            _provider: &NSFilePromiseProvider,
            _file_type: &NSString,
        ) -> Retained<NSString> {
            NSString::from_str(&self.ivars().name)
        }

        #[unsafe(method(filePromiseProvider:writePromiseToURL:completionHandler:))]
        fn write_promise(
            &self,
            _provider: &NSFilePromiseProvider,
            url: &NSURL,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let promise = self.ivars();
            let written = match url.to_file_path() {
                Some(dest) => crate::drag::write_promise(&promise.source, &promise.entry, &dest),
                None => Err(anyhow::anyhow!(
                    "{} was dropped somewhere that is not a folder",
                    promise.name
                )),
            };
            match written {
                Ok(()) => done.call((std::ptr::null_mut(),)),
                Err(e) => {
                    crate::main_window::drag_failed(e);
                    // SAFETY: a constant of Foundation's, there for the
                    // life of the process. 512 is NSFileWriteUnknownError.
                    let error = NSError::new(512, unsafe { NSCocoaErrorDomain });
                    done.call((Retained::as_ptr(&error).cast_mut(),));
                }
            }
        }

        #[unsafe(method_id(operationQueueForFilePromiseProvider:))]
        fn operation_queue(&self, _provider: &NSFilePromiseProvider) -> Retained<NSOperationQueue> {
            self.ivars().queue.clone()
        }
    }
);

impl Promise {
    fn new(ivars: PromiseIvars) -> Retained<Self> {
        let this = Self::alloc().set_ivars(ivars);
        // SAFETY: NSObject's init, on an object just allocated.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and DragSource
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "HatchZipDragSource"]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(
            &self,
            _session: &NSDraggingSession,
            _point: NSPoint,
            _operation: NSDragOperation,
        ) {
            crate::main_window::drag_ended();
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's init, on an object just allocated.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// The source of the last drag, until the next one replaces it.
    static SOURCE: RefCell<Option<Retained<DragSource>>> = const { RefCell::new(None) };
    /// A file promise holds its delegate weakly, and the Finder may ask for
    /// the file after the drag is over, so they are kept for the process.
    /// Each is a few words.
    static PROMISES: RefCell<Vec<Retained<Promise>>> = const { RefCell::new(Vec::new()) };
}

/// Starts dragging `drag` out of `window`. AppKit only starts a drag from
/// the mouse event that moves it, which is the one being handled: Slint
/// calls this from inside winit's handling of it.
pub fn drag_out(window: &slint::Window, drag: Drag) -> bool {
    window
        .with_winit_window(|w| start_drag(w, &drag))
        .unwrap_or(false)
}

fn start_drag(window: &slint::winit_030::winit::window::Window, drag: &Drag) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    let Some(event) = NSApplication::sharedApplication(mtm).currentEvent() else {
        return false;
    };
    if event.r#type() != NSEventType::LeftMouseDragged {
        return false;
    }
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    // SAFETY: winit's NSView for this window, alive as long as the window,
    // borrowed here on the main thread while the window handles an event.
    let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    let at = view.convertPoint_fromView(event.locationInWindow(), None);
    let queue = NSOperationQueue::new();
    let workspace = NSWorkspace::sharedWorkspace();
    let mut items = Vec::new();
    for (i, entry) in drag.entries.iter().enumerate() {
        let Some(name) = entry.path.file_name() else {
            continue;
        };
        let promise = Promise::new(PromiseIvars {
            source: drag.source.clone(),
            entry: entry.path.clone(),
            name: name.to_string_lossy().into_owned(),
            queue: queue.clone(),
        });
        let kind = NSString::from_str(if entry.dir {
            "public.folder"
        } else {
            "public.data"
        });
        let provider = NSFilePromiseProvider::initWithFileType_delegate(
            NSFilePromiseProvider::alloc(),
            &kind,
            ProtocolObject::from_ref(&*promise),
        );
        let item = NSDraggingItem::initWithPasteboardWriter(
            NSDraggingItem::alloc(),
            ProtocolObject::from_ref(&*provider),
        );
        let icon_type = match entry.path.extension() {
            _ if entry.dir => "public.folder".to_string(),
            Some(ext) => ext.to_string_lossy().into_owned(),
            None => "public.data".to_string(),
        };
        // The replacement, iconForContentType:, takes a UTType, from
        // bindings this app has no other use for; this one takes an
        // extension or a type identifier and still works.
        #[allow(deprecated)]
        let icon = workspace.iconForFileType(&NSString::from_str(&icon_type));
        let contents: &AnyObject = &icon;
        // A few entries fan out a little, as the Finder's own drags do.
        let step = i.min(4) as f64 * 4.0;
        let frame = NSRect::new(
            NSPoint::new(at.x - 16.0 + step, at.y - 16.0 - step),
            NSSize::new(32.0, 32.0),
        );
        // SAFETY: a dragging frame's contents are an image, as this is.
        unsafe { item.setDraggingFrame_contents(frame, Some(contents)) };
        PROMISES.with(|p| p.borrow_mut().push(promise));
        items.push(item);
    }
    if items.is_empty() {
        return false;
    }
    let source = DragSource::new(mtm);
    let items = NSArray::from_retained_slice(&items);
    let _session = view.beginDraggingSessionWithItems_event_source(
        &items,
        &event,
        ProtocolObject::from_ref(&*source),
    );
    SOURCE.with(|s| *s.borrow_mut() = Some(source));
    true
}

/// "45%" on the Dock icon while a run works, nothing otherwise. The Dock
/// tile belongs to the app, not the window, and the app runs one task at a
/// time.
pub fn show_progress(_window: &slint::Window, shown: crate::progress::Indicator) {
    use crate::progress::Indicator;

    // Off the main thread there is no app to badge, as in the tests.
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let label = match shown {
        Indicator::Normal(p) | Indicator::Paused(p) => Some(NSString::from_str(&format!("{p}%"))),
        Indicator::None | Indicator::Busy | Indicator::Failed => None,
    };
    NSApplication::sharedApplication(mtm)
        .dockTile()
        .setBadgeLabel(label.as_deref());
}

/// Only Windows opens a console window for a program the app starts.
pub fn hide_console(_command: &mut std::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_has_one_file_url_per_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [dir.path().join("a #1.txt"), dir.path().join("日本")];
        std::fs::write(&paths[0], b"hello").unwrap();
        std::fs::create_dir(&paths[1]).unwrap();
        let board = NSPasteboard::pasteboardWithUniqueName();
        write_files(&board, &paths).unwrap();
        let items = board.pasteboardItems().unwrap();
        assert_eq!(items.len(), paths.len());
        for (item, path) in items.iter().zip(paths) {
            // SAFETY: AppKit's constant names the file URL representation.
            let kind = unsafe { objc2_app_kit::NSPasteboardTypeFileURL };
            let value = item.stringForType(kind).unwrap();
            let url = NSURL::URLWithString(&value).unwrap();
            assert_eq!(url.to_file_path().unwrap(), path);
        }
        board.clearContents();
    }

    #[test]
    fn finder_opens_folders_but_only_reveals_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("Downloads");
        let bundle = tmp.path().join("My Tool.app");
        std::fs::create_dir(&folder).unwrap();
        std::fs::create_dir(&bundle).unwrap();
        let open = folder_command(&folder);
        assert_eq!(open.get_program(), "/usr/bin/open");
        assert_eq!(open.get_args().collect::<Vec<_>>(), [folder.as_os_str()]);
        let reveal = folder_command(&bundle);
        assert_eq!(reveal.get_program(), "/usr/bin/open");
        assert_eq!(
            reveal.get_args().collect::<Vec<_>>(),
            [std::ffi::OsStr::new("-R"), bundle.as_os_str()]
        );
    }

    #[test]
    fn apple_silicon_downloads_the_aarch64_dmg() {
        assert_eq!(dmg_for(true), "HatchZip-aarch64.dmg");
    }

    #[test]
    fn intel_downloads_the_x86_64_dmg() {
        assert_eq!(dmg_for(false), "HatchZip-x86_64.dmg");
    }

    #[test]
    fn the_menu_opens_the_dmg_for_this_mac() {
        let asset = if cfg!(target_arch = "aarch64") {
            "HatchZip-aarch64.dmg"
        } else {
            "HatchZip-x86_64.dmg"
        };
        assert_eq!(
            update_url(),
            format!("https://github.com/xevrion/hatchzip/releases/latest/download/{asset}")
        );
    }
}

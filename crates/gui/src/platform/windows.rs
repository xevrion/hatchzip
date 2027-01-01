use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    APPMODEL_ERROR_NO_PACKAGE, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
    GlobalFree, HGLOBAL, HWND, S_OK,
};
use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
    IDropSource_Impl, OleInitialize, OleUninitialize,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    DROPFILES, SEE_MASK_NOASYNC, SHCreateDataObject, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SW_SHOWNORMAL, SetTimer};
use windows_core::{BOOL, HRESULT, PCWSTR, implement};

use crate::drag::Drag;

pub(super) fn system_motion(apply: impl FnOnce(bool)) {
    static REDUCED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    apply(*REDUCED.get_or_init(reduce_motion));
}

fn reduce_motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled = 1i32;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to pvParam.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(std::ptr::addr_of_mut!(enabled).cast()),
            Default::default(),
        )
        .is_ok()
            && enabled == 0
    }
}

pub(crate) fn new_preview_dir() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(crate::open_entry::PREVIEW_PREFIX)
        .tempdir()
}

pub(crate) fn mark_preview_readonly(path: &Path) -> io::Result<()> {
    let mut permissions = path.metadata()?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions)
}

pub(crate) fn remove_preview_file(path: &Path) {
    if let Ok(meta) = path.metadata() {
        let readonly = meta.permissions();
        let mut writable = readonly.clone();
        #[expect(
            clippy::permissions_set_readonly_false,
            reason = "on Windows this only clears FILE_ATTRIBUTE_READONLY for deletion"
        )]
        writable.set_readonly(false);
        if fs::set_permissions(path, writable).is_ok() && fs::remove_file(path).is_err() {
            let _ = fs::set_permissions(path, readonly);
        }
    }
}

pub(crate) fn remove_preview_dir(path: &Path) {
    if fs::remove_dir_all(path).is_ok() {
        return;
    }
    remove_readonly_tree(path);
    let _ = fs::remove_dir_all(path);
}

fn remove_readonly_tree(dir: &Path) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            remove_readonly_tree(&path);
            let _ = fs::remove_dir(&path);
        } else if kind.is_file() {
            remove_preview_file(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Hand the staged document to its registered Windows viewer.
pub(crate) fn open_preview(entry: &Path) -> Result<()> {
    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain([0]).collect()
    }

    let file = wide(entry.as_os_str());
    let verb = wide(OsStr::new("open"));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the strings outlive ShellExecuteExW, and this worker
    // balances a successful COM initialization.
    unsafe { OleInitialize(None) }.context("starting the Windows shell")?;
    let started = unsafe { ShellExecuteExW(&mut info) };
    unsafe { OleUninitialize() };
    started.context("opening the preview in its default app")
}

/// Extraction makes a new file. Copy the archive's download mark so the
/// shell still knows where the document came from.
pub(crate) fn copy_download_mark(archive: &Path, entry: &Path) -> Result<()> {
    fn mark_of_web(path: &Path) -> PathBuf {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        stream.into()
    }
    copy_download_mark_to(fs::File::open(mark_of_web(archive)), |bytes| {
        fs::write(mark_of_web(entry), bytes)
    })
}

/// Characters an entry name can't hold here. `:` would name an alternate data
/// stream of the file before it (the same trick `mark_of_web` uses on
/// purpose), and the rest are refused by the file system.
pub(crate) const NAME_REFUSED_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

fn copy_download_mark_to(
    mark: io::Result<impl Read>,
    write_mark: impl FnOnce(Vec<u8>) -> io::Result<()>,
) -> Result<()> {
    let mark = match mark {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound || streams_unsupported(&err) => {
            return Ok(());
        }
        Err(err) => return Err(err).context("reading the archive's download mark"),
    };
    let mut bytes = Vec::new();
    mark.take(16_385)
        .read_to_end(&mut bytes)
        .context("reading the archive's download mark")?;
    if bytes.len() > 16_384 {
        bail!("the archive's download mark is too large to copy");
    }
    // Once we have a mark, opening the preview without it would discard its provenance.
    write_mark(bytes).context("preserving the archive's download mark")
}

fn streams_unsupported(error: &io::Error) -> bool {
    use windows::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_NAME, ERROR_NOT_SUPPORTED,
    };

    error.raw_os_error().is_some_and(|code| {
        [
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_NAME,
            ERROR_NOT_SUPPORTED,
        ]
        .iter()
        .any(|error| error.0 == code as u32)
    })
}

/// The settings switch, named after this system's file manager.
pub const SHELL_MENU_NAME: super::ShellMenuName = super::ShellMenuName::Explorer;

/// Explorer, through the per-user registry hive. The Store package declares
/// its own right-click entries, and Windows redirects a packaged app's
/// writes to `HKCU\Software\Classes` into a private copy Explorer never
/// reads, so the switch is left out there.
pub fn shell_menu() -> bool {
    !packaged()
}

/// The installer registers the menu entries again on every update, so the
/// app never does it on its own. Doing it from any window that opens would
/// also point Explorer at whatever program opened it, such as a test.
pub const REPAIRS_SHELL_MENU: bool = false;

/// The Microsoft Store's page for HatchZip, opened in the Store app.
const STORE_PAGE: &str = "ms-windows-store://pdp/?ProductId=9N7B59N6WPKC";

/// Whether this process runs from an MSIX package, which only the Store
/// build is. Without a package identity Windows answers
/// APPMODEL_ERROR_NO_PACKAGE; with one, a zero-length buffer is too small.
pub fn packaged() -> bool {
    let mut len = 0u32;
    // SAFETY: a zero length and no buffer only asks for the length.
    let status = unsafe { GetCurrentPackageFullName(&mut len, None) };
    status != APPMODEL_ERROR_NO_PACKAGE
}

/// Release builds have no console (`windows_subsystem` in `main.rs`), so
/// stderr goes nowhere there.
pub const HAS_CONSOLE: bool = cfg!(debug_assertions);

/// The menu bar is a native Win32 menu, with its own edge.
pub const IN_WINDOW_MENU: bool = false;

/// The windows follow Windows' Fluent layout, type sizes and colors.
pub const MAC_LOOK: bool = false;

/// Winit asks DWM for Mica when it creates the HWND. Older Windows
/// versions ignore the attribute. Keep the software surface opaque so the
/// content stays readable with or without composition.
pub(crate) fn window_attributes(
    attrs: slint::winit_030::winit::window::WindowAttributes,
) -> slint::winit_030::winit::window::WindowAttributes {
    use slint::winit_030::winit::platform::windows::{BackdropType, WindowAttributesExtWindows};
    attrs.with_system_backdrop(BackdropType::MainWindow)
}

/// The Slint renderer name to select when SLINT_BACKEND is unset. FemtoVG
/// (OpenGL) leaves an empty black window on machines where the driver cannot
/// present the swapchain, so Windows defaults to the software renderer.
pub const DEFAULT_RENDERER: Option<&str> = Some("software");

/// How this copy of the app was installed, as far as its folder can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// The Inno setup, run by hand or by winget or Chocolatey.
    Setup,
    /// The MSI, which installs into the same folder without an uninstaller.
    Msi,
    /// The portable zip, unzipped anywhere.
    Portable,
}

/// The setup and the MSI both install into `%LOCALAPPDATA%\Programs\HatchZip`;
/// only the setup leaves Inno's uninstaller next to the app. Two layouts
/// mislead it: a portable copy unzipped into that folder reads as the MSI,
/// and a copy placed next to another Inno app's `unins000.exe` reads as the
/// setup. Checking that one name keeps the second rare.
pub fn install_kind(exe_dir: &Path, local_appdata: Option<&Path>) -> InstallKind {
    if exe_dir.join("unins000.exe").is_file() {
        return InstallKind::Setup;
    }
    let Some(default) = local_appdata.map(|base| base.join("Programs").join("HatchZip")) else {
        return InstallKind::Portable;
    };
    if same_path(exe_dir, &default) {
        InstallKind::Msi
    } else {
        InstallKind::Portable
    }
}

/// Windows paths are case-insensitive, and the folder may be spelled with
/// either separator.
fn same_path(a: &Path, b: &Path) -> bool {
    let a = a.to_string_lossy();
    let b = b.to_string_lossy();
    let a = a.trim_end_matches(['\\', '/']);
    let b = b.trim_end_matches(['\\', '/']);
    a.eq_ignore_ascii_case(b)
}

/// Help > Check for updates opens the file that installs the newer build
/// the same way as this one, or the release page when the folder cannot
/// tell. The Store build opens its Store page instead: the Store updates
/// it, and its policy forbids updates from anywhere else. The app itself
/// never connects to the network.
pub fn update_url() -> String {
    // The portable zip is the only ARM64 download.
    if cfg!(target_arch = "aarch64") {
        return super::download_url("HatchZip-arm64-portable.zip");
    }
    let exe = std::env::current_exe().ok();
    let dir = exe.as_deref().and_then(Path::parent);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    update_url_for(packaged(), dir, local.as_deref())
}

/// The Store build updates itself. Chocolatey runs the same setup as a
/// manual install, but keeps the package's folder under its own `lib`, so a
/// setup install with that folder came from it. winget leaves nothing of the
/// kind next to the app, so a winget install opens the setup like a manual
/// one.
pub fn update_channel() -> super::Channel {
    if packaged() {
        return super::Channel::Store;
    }
    let exe = std::env::current_exe().ok();
    let Some(dir) = exe.as_deref().and_then(Path::parent) else {
        return super::Channel::Download;
    };
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let setup = install_kind(dir, local.as_deref()) == InstallKind::Setup;
    let choco = std::env::var_os("ChocolateyInstall")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("ProgramData").map(|d| PathBuf::from(d).join("chocolatey")))
        .is_some_and(|root| root.join("lib").join("hatchzip").is_dir());
    if setup && choco {
        super::Channel::Manager {
            name: "Chocolatey",
            command: "choco upgrade hatchzip",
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

fn update_url_for(packaged: bool, exe_dir: Option<&Path>, local_appdata: Option<&Path>) -> String {
    if packaged {
        return STORE_PAGE.to_owned();
    }
    let Some(dir) = exe_dir else {
        return super::RELEASES.to_owned();
    };
    match install_kind(dir, local_appdata) {
        InstallKind::Setup => super::download_url("HatchZip-x64-setup.exe"),
        InstallKind::Msi => super::download_url("HatchZip-x64.msi"),
        InstallKind::Portable => super::download_url("HatchZip-x64-portable.zip"),
    }
}

/// The system's UI face for each script. Left to itself, the software
/// renderer drew Latin text in Arial, and Simplified Chinese in a Japanese
/// face that lacks most of its characters.
pub fn font_family(language: &str) -> &'static str {
    match language {
        "zh_CN" => "Microsoft YaHei UI",
        "hi" => "Nirmala UI",
        "ko" => "Malgun Gothic",
        _ => super::installed_family(&["Segoe UI Variable Text", "Segoe UI Variable"])
            .unwrap_or("Segoe UI"),
    }
}

/// A path as Explorer shows it. Canonical paths here come back verbatim,
/// `\\?\C:\...` or `\\?\UNC\server\share\...`, which nobody types and
/// other programs refuse; the prefix only tells Windows not to parse the
/// rest, so the plain form names the same file.
pub fn shown_path(path: &Path) -> String {
    let text = path.display().to_string();
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => text,
    }
}

fn folder_command(path: &Path) -> io::Result<std::process::Command> {
    use std::os::windows::process::CommandExt;

    let root = std::env::var_os("SystemRoot").ok_or(io::ErrorKind::NotFound)?;
    let mut explorer = std::process::Command::new(PathBuf::from(root).join("explorer.exe"));
    // Explorer splits even a single argument on commas. Pass an absolute
    // folder directly to Explorer and quote it even if it has no spaces.
    let folder = shown_path(path);
    if !path.is_absolute() || folder.contains('"') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    explorer.raw_arg(format!(r#""{folder}""#));
    Ok(explorer)
}

pub(crate) fn open_folder(path: &Path) -> io::Result<()> {
    folder_command(path)?.spawn().map(|_| ())
}

/// Explorer starts a classic menu verb once per selected file, so the first
/// process waits for the others before its window starts.
pub const ONE_PROCESS_PER_FILE: bool = true;

/// The right-click queue's lock and job files, in `%LOCALAPPDATA%\HatchZip`:
/// this machine's own, never synced with a roaming or redirected profile,
/// whose share's clock could make a new job look a minute old.
pub fn queue_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(local).join("HatchZip").join("queue"))
}

/// `%APPDATA%\HatchZip`, which roams with the user's profile.
pub fn config_dir() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(appdata).join("HatchZip"))
}

/// Explorer passes the files as arguments here, so there is nothing to
/// listen for.
pub fn forward_opened_files(_on_open: impl Fn(PathBuf) + 'static) {}

/// Renames `from` to `to` unless something is at `to`. Only the Finder's
/// file promises need it, so the check before the move is enough here.
#[allow(dead_code)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    super::rename_checked(from, to)
}

/// Rows dragged out go to Explorer through OLE, as files.
pub const DRAG_OUT: bool = true;

/// Dragged entries go under the system's temporary folder, which the file
/// manager can read.
pub fn drag_temp_dir() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// Nothing to set up before a drag here: the system starts one from the
/// event the window is handling.
pub fn prepare_drag_out(_window: &slint::winit_030::winit::window::Window) {}

/// Explorer is handed files that exist, so the entries are extracted when
/// the button is released over a folder that takes them, and the window
/// waits for that. Beyond this much, "Extract selected…", which shows its
/// progress, is the way.
pub const DRAG_LIMIT: Option<u64> = Some(1_000_000_000);

thread_local! {
    static PENDING: RefCell<Option<Drag>> = const { RefCell::new(None) };
}

/// Starts dragging `drag` out once the current event is handled. DoDragDrop
/// runs a message loop of its own until the drop. Called from inside winit's
/// event handler, as Slint's callbacks are, that loop would hand winit a
/// repaint while the handler is busy, which winit refuses with a panic. A
/// thread timer's callback is called by the message loop itself, between
/// events, so the window keeps drawing while the drag is on.
pub fn drag_out(_window: &slint::Window, drag: Drag) -> bool {
    PENDING.with(|p| *p.borrow_mut() = Some(drag));
    // SAFETY: a thread timer, owned by no window, whose callback has the
    // signature TIMERPROC requires.
    let id = unsafe { SetTimer(None, 0, 0, Some(start_pending)) };
    if id == 0 {
        PENDING.with(|p| p.borrow_mut().take());
        return false;
    }
    true
}

unsafe extern "system" fn start_pending(_window: HWND, _message: u32, id: usize, _time: u32) {
    // SAFETY: the thread timer this call is for; it fires once.
    let _ = unsafe { KillTimer(None, id) };
    let Some(drag) = PENDING.with(|p| p.borrow_mut().take()) else {
        return;
    };
    if let Err(e) = drag_files(drag) {
        crate::main_window::drag_failed(e);
    }
    crate::main_window::drag_ended();
}

fn drag_files(drag: Drag) -> Result<()> {
    let work = crate::drag::new_work()?;
    let files = drag.paths(&work);
    // SAFETY: on the UI thread, where winit already initialized OLE for its
    // own drop target, in the same apartment; this only counts up, and is
    // matched below.
    unsafe { OleInitialize(None) }.context("starting OLE to drag the entries")?;
    let result = drag_with_ole(drag, work, &files);
    // SAFETY: matches the OleInitialize above, which succeeded.
    unsafe { OleUninitialize() };
    result
}

/// What the drag shares with the drop source's callbacks. `implement`
/// wants the source to be Send and Sync, hence the atomic and the lock, but
/// OLE only calls it on the UI thread inside DoDragDrop, so nothing ever
/// waits on them.
struct State {
    drag: Drag,
    work: PathBuf,
    /// What the window under the pointer said it would do with the files.
    effect: AtomicU32,
    error: Mutex<Option<anyhow::Error>>,
}

#[implement(IDropSource)]
struct DropSource(Arc<State>);

impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if keys.0 & MK_LBUTTON.0 != 0 {
            return S_OK;
        }
        // Released. Over somewhere that refuses the files, nothing is
        // extracted; otherwise they are, before the target hears of the drop.
        if DROPEFFECT(self.0.effect.load(Ordering::Relaxed)) == DROPEFFECT_NONE {
            return DRAGDROP_S_CANCEL;
        }
        match crate::drag::extract_all(&self.0.drag, &self.0.work) {
            Ok(()) => DRAGDROP_S_DROP,
            Err(e) => {
                *self.0.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
                DRAGDROP_S_CANCEL
            }
        }
    }

    fn GiveFeedback(&self, effect: DROPEFFECT) -> HRESULT {
        self.0.effect.store(effect.0, Ordering::Relaxed);
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

fn drag_with_ole(drag: Drag, work: PathBuf, files: &[PathBuf]) -> Result<()> {
    // SAFETY: no folder, no items and no inner object: an empty data object
    // of the shell's, which takes any format set on it and answers the ones
    // Explorer sets on it during the drag.
    let data: IDataObject = unsafe { SHCreateDataObject(None, None, None::<&IDataObject>) }
        .context("creating the data to drag")?;
    let names = file_list(files)?;
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    let medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 { hGlobal: names },
        pUnkForRelease: ManuallyDrop::new(None),
    };
    // SAFETY: the format and the medium describe the same block; with
    // `release` set the data object owns it once this succeeds.
    if let Err(e) = unsafe { data.SetData(&format, &medium, true) } {
        // SAFETY: refused, so the block is still ours to free.
        let _ = unsafe { GlobalFree(Some(names)) };
        return Err(e).context("setting the files to drag");
    }
    let state = Arc::new(State {
        drag,
        work,
        effect: AtomicU32::new(DROPEFFECT_NONE.0),
        error: Mutex::new(None),
    });
    let source: IDropSource = DropSource(state.clone()).into();
    let mut effect = DROPEFFECT_NONE;
    // Copy only: Explorer would otherwise move the files out of the
    // temporary folder on the same disk, which is fine, but a target that
    // moves by deleting after its copy would race the cleanup.
    // SAFETY: both objects outlive the call, which runs on this thread,
    // where OLE is initialized.
    let hr = unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) };
    if let Some(e) = state.error.lock().unwrap_or_else(|p| p.into_inner()).take() {
        return Err(e);
    }
    hr.ok().context("dragging the entries")?;
    Ok(())
}

fn hwnd(window: &slint::Window) -> Option<HWND> {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    window.with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    })?
}

pub fn copy_files(window: &slint::Window, files: &[PathBuf]) -> Result<()> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };

    // The clipboard takes ownership of each movable block only on success.
    struct Block(HGLOBAL);
    impl Drop for Block {
        fn drop(&mut self) {
            // SAFETY: only blocks still owned by this process reach Drop.
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }
    let owner = hwnd(window).context("finding the clipboard owner window")?;
    let names = Block(file_list(files)?);
    let effect = Block(global_bytes(&DROPEFFECT_COPY.0.to_le_bytes())?);
    // SAFETY: a static, nul-terminated format name and the live window on
    // its UI thread. A null owner would prevent SetClipboardData.
    let preferred =
        unsafe { RegisterClipboardFormatW(windows_sys::core::w!("Preferred DropEffect")) };
    if preferred == 0 {
        return Err(io::Error::last_os_error()).context("registering the clipboard format");
    }
    // A clipboard monitor can hold it briefly while reading the last copy.
    for attempt in 0..=5 {
        // SAFETY: the window is live on its UI thread.
        if unsafe { OpenClipboard(owner.0) } != 0 {
            break;
        }
        if attempt == 5 {
            return Err(io::Error::last_os_error()).context("opening the clipboard");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let publish = || -> Result<()> {
        // SAFETY: the clipboard is open here, until CloseClipboard below.
        if unsafe { EmptyClipboard() } == 0 {
            return Err(io::Error::last_os_error()).context("emptying the clipboard");
        }
        for (format, block) in [(preferred, effect), (u32::from(CF_HDROP.0), names)] {
            // SAFETY: each block is unlocked and contains its format's data.
            if unsafe { SetClipboardData(format, block.0.0) }.is_null() {
                return Err(io::Error::last_os_error()).context("copying files to the clipboard");
            }
            std::mem::forget(block);
        }
        Ok(())
    };
    let result = publish();
    // SAFETY: matches the successful OpenClipboard on this thread.
    unsafe { CloseClipboard() };
    result
}

/// The paths as CF_HDROP has them: a DROPFILES header, then each path in
/// UTF-16 ending in a zero, then one more zero.
fn file_list(files: &[PathBuf]) -> Result<HGLOBAL> {
    global_bytes(&drop_files(files))
}

fn drop_files(files: &[PathBuf]) -> Vec<u8> {
    let header = std::mem::size_of::<DROPFILES>();
    let mut bytes = vec![0; header];
    let head = DROPFILES {
        pFiles: header as u32,
        fWide: true.into(),
        ..Default::default()
    };
    // SAFETY: the first header bytes are reserved for this packed struct.
    unsafe { std::ptr::write_unaligned(bytes.as_mut_ptr().cast::<DROPFILES>(), head) };
    for f in files {
        bytes.extend(
            f.as_os_str()
                .encode_wide()
                .chain([0])
                .flat_map(u16::to_le_bytes),
        );
    }
    bytes.extend([0, 0]);
    bytes
}

#[test]
fn clipboard_drop_files_has_a_wide_header_and_double_terminator() {
    let bytes = drop_files(&[r"C:\one two".into(), r"D:\日本".into()]);
    assert_eq!(&bytes[..4], &20u32.to_le_bytes());
    assert_eq!(&bytes[4..16], &[0; 12]);
    assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
    let expected: Vec<_> = "C:\\one two\0D:\\日本\0\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(&bytes[20..], expected);
}

fn global_bytes(bytes: &[u8]) -> Result<HGLOBAL> {
    // SAFETY: a plain allocation, zeroed by GHND.
    let block = unsafe { GlobalAlloc(GHND, bytes.len()) }.context("allocating clipboard data")?;
    // SAFETY: `block` is the movable block just allocated.
    let p = unsafe { GlobalLock(block) }.cast::<u8>();
    if p.is_null() {
        // SAFETY: ours, and given to nobody yet.
        let _ = unsafe { GlobalFree(Some(block)) };
        bail!("locking the file list");
    }
    // SAFETY: the locked block holds exactly the bytes being copied.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(block);
    }
    Ok(block)
}

thread_local! {
    // Created on first use and kept: the taskbar is asked again on every
    // percent, and the window and the COM apartment last as long as the app.
    static TASKBAR: RefCell<Option<windows::Win32::UI::Shell::ITaskbarList3>> =
        const { RefCell::new(None) };
}

/// The run's percent on the taskbar button: green while it works, yellow
/// while it pauses or waits for space, a moving bar while it checks, red
/// once it fails, and nothing once it stops otherwise.
pub fn show_progress(window: &slint::Window, shown: crate::progress::Indicator) {
    let Some(hwnd) = hwnd(window) else {
        return;
    };
    TASKBAR.with(|t| {
        let mut t = t.borrow_mut();
        if t.is_none() {
            *t = taskbar();
        }
        if let Some(taskbar) = t.as_ref() {
            // Failing here only leaves the button as it was.
            let _ = set_progress(taskbar, hwnd, shown);
        }
    });
}

fn taskbar() -> Option<windows::Win32::UI::Shell::ITaskbarList3> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};

    // SAFETY: plain COM calls on the UI thread. winit has usually set up the
    // apartment already, which makes this a counted no-op; it is never
    // undone, as the taskbar object is kept for the life of the app.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let taskbar: ITaskbarList3 =
            CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
        taskbar.HrInit().ok()?;
        Some(taskbar)
    }
}

fn set_progress(
    taskbar: &windows::Win32::UI::Shell::ITaskbarList3,
    hwnd: HWND,
    shown: crate::progress::Indicator,
) -> windows_core::Result<()> {
    use crate::progress::Indicator;
    use windows::Win32::UI::Shell::{
        TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED,
    };

    // SAFETY: `hwnd` is this app's live window, read from winit just now.
    unsafe {
        match shown {
            Indicator::None => taskbar.SetProgressState(hwnd, TBPF_NOPROGRESS),
            Indicator::Busy => taskbar.SetProgressState(hwnd, TBPF_INDETERMINATE),
            Indicator::Normal(p) => {
                taskbar.SetProgressState(hwnd, TBPF_NORMAL)?;
                taskbar.SetProgressValue(hwnd, u64::from(p), 100)
            }
            Indicator::Paused(p) => {
                taskbar.SetProgressState(hwnd, TBPF_PAUSED)?;
                taskbar.SetProgressValue(hwnd, u64::from(p), 100)
            }
            // A full red bar: the percent it stopped at says nothing useful.
            Indicator::Failed => {
                taskbar.SetProgressState(hwnd, TBPF_ERROR)?;
                taskbar.SetProgressValue(hwnd, 100, 100)
            }
        }
    }
}

/// A console program started from the app opens no console window.
pub fn hide_console(command: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW
    command.creation_flags(0x0800_0000);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn explorer_opens_the_folder_with_a_single_quoted_path() {
        for (path, expected) in [
            (r"C:\a,b", r#""C:\a,b""#),
            (r"\\?\C:\My Downloads", r#""C:\My Downloads""#),
        ] {
            let cmd = folder_command(Path::new(path)).unwrap();
            assert!(Path::new(cmd.get_program()).ends_with("explorer.exe"));
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), [expected]);
        }
    }

    #[test]
    fn a_marked_preview_requires_a_writable_download_mark() {
        use windows::Win32::Foundation::ERROR_NOT_SUPPORTED;

        let mark = b"[ZoneTransfer]\r\nZoneId=3\r\n";
        let code = ERROR_NOT_SUPPORTED.0 as i32;
        let error = copy_download_mark_to(Ok(mark.as_slice()), |bytes| {
            assert_eq!(bytes.as_slice(), mark);
            Err(io::Error::from_raw_os_error(code))
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(code)
        );
    }

    #[test]
    fn an_unmarked_archive_needs_no_destination_stream() {
        use windows::Win32::Foundation::ERROR_NOT_SUPPORTED;

        for error in [
            io::Error::from(io::ErrorKind::NotFound),
            io::Error::from_raw_os_error(ERROR_NOT_SUPPORTED.0 as i32),
        ] {
            copy_download_mark_to(Err::<&[u8], _>(error), |_| {
                panic!("an unmarked archive should not write a download mark")
            })
            .unwrap();
        }
    }

    fn local_appdata(root: &Path) -> PathBuf {
        root.join("AppData").join("Local")
    }

    #[test]
    fn paths_are_shown_without_the_verbatim_prefix() {
        assert_eq!(
            shown_path(Path::new(r"\\?\C:\Users\me\Photos.zip")),
            r"C:\Users\me\Photos.zip"
        );
        assert_eq!(
            shown_path(Path::new(r"\\?\UNC\nas\share\Photos.zip")),
            r"\\nas\share\Photos.zip"
        );
        assert_eq!(shown_path(Path::new(r"D:\Photos.zip")), r"D:\Photos.zip");
        // Only a drive or a share is safe to show plainly.
        assert_eq!(
            shown_path(Path::new(r"\\?\Volume{1}\Photos.zip")),
            r"\\?\Volume{1}\Photos.zip"
        );
    }

    fn default_folder(root: &Path) -> PathBuf {
        local_appdata(root).join("Programs").join("HatchZip")
    }

    fn setup_folder(root: &Path) -> PathBuf {
        let app = default_folder(root);
        fs::create_dir_all(&app).unwrap();
        fs::write(app.join("unins000.exe"), b"MZ").unwrap();
        app
    }

    fn msi_folder(root: &Path) -> PathBuf {
        let app = default_folder(root);
        fs::create_dir_all(&app).unwrap();
        app
    }

    #[test]
    fn a_setup_install_opens_the_setup_download() {
        let tmp = tempfile::tempdir().unwrap();
        let app = setup_folder(tmp.path());
        let local = local_appdata(tmp.path());
        assert_eq!(
            update_url_for(false, Some(app.as_path()), Some(local.as_path())),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64-setup.exe"
        );
    }

    #[test]
    fn an_msi_install_opens_the_msi_download() {
        let tmp = tempfile::tempdir().unwrap();
        let app = msi_folder(tmp.path());
        let local = local_appdata(tmp.path());
        assert_eq!(
            update_url_for(false, Some(app.as_path()), Some(local.as_path())),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi"
        );
    }

    #[test]
    fn the_portable_zip_opens_the_portable_download() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Downloads").join("HatchZip");
        fs::create_dir_all(&app).unwrap();
        let local = local_appdata(tmp.path());
        assert_eq!(
            update_url_for(false, Some(app.as_path()), Some(local.as_path())),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64-portable.zip"
        );
    }

    #[test]
    fn an_arm64_app_opens_the_arm64_download() {
        let asset = update_url().rsplit('/').next().unwrap().to_owned();
        assert_eq!(asset.contains("arm64"), cfg!(target_arch = "aarch64"));
    }

    #[test]
    fn the_default_folder_matches_in_any_case() {
        let tmp = tempfile::tempdir().unwrap();
        let app = msi_folder(tmp.path());
        let other_case = tmp.path().join("appdata").join("local");
        assert_eq!(
            update_url_for(false, Some(app.as_path()), Some(other_case.as_path())),
            "https://github.com/xevrion/hatchzip/releases/latest/download/HatchZip-x64.msi"
        );
    }

    #[test]
    fn a_missing_executable_path_opens_the_release_page() {
        let tmp = tempfile::tempdir().unwrap();
        let local = local_appdata(tmp.path());
        assert_eq!(
            update_url_for(false, None, Some(local.as_path())),
            "https://github.com/xevrion/hatchzip/releases/latest"
        );
    }

    #[test]
    fn the_store_build_opens_its_store_page() {
        let tmp = tempfile::tempdir().unwrap();
        let app = setup_folder(tmp.path());
        let local = local_appdata(tmp.path());
        assert_eq!(
            update_url_for(true, Some(app.as_path()), Some(local.as_path())),
            "ms-windows-store://pdp/?ProductId=9N7B59N6WPKC"
        );
        assert_eq!(
            update_url_for(true, None, None),
            "ms-windows-store://pdp/?ProductId=9N7B59N6WPKC"
        );
    }

    #[test]
    fn an_unpackaged_process_keeps_the_explorer_switch() {
        // The tests run from target\, outside any package.
        assert!(!packaged());
        assert!(shell_menu());
    }
}

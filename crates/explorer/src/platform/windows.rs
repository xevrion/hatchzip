//! Explorer activates the DLL in a COM surrogate. The GUI lives beside the
//! DLL, not beside the host process (dllhost.exe).
#![allow(non_snake_case)]

use std::cell::{Cell, RefCell};
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

use hatchzip_shell::{ACTIONS, Action, EXTENSIONS, PACK};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::UI::Shell::*;
use windows_core::{
    BOOL, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement,
};

const E_PENDING: HRESULT = HRESULT(0x8000000a_u32 as i32);
const ARCHIVES: GUID = GUID::from_u128(0x427385eb_6b8f_4595_a871_98bda7d6386e);
const FOLDERS: GUID = GUID::from_u128(0x60b9858f_3836_40ab_9d79_a5c0bf45fe65);

// Factories, enumerators and individual children can all outlive their parent.
static LIVE: AtomicUsize = AtomicUsize::new(0);
struct Lifetime;
impl Lifetime {
    fn new() -> Self {
        LIVE.fetch_add(1, SeqCst);
        Self
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, SeqCst);
    }
}

#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    if LIVE.load(SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() || class.is_null() || iid.is_null() {
        return E_POINTER;
    }
    unsafe { out.write(std::ptr::null_mut()) };
    let action = match unsafe { *class } {
        ARCHIVES => None,
        FOLDERS => Some(&PACK),
        _ => return CLASS_E_CLASSNOTAVAILABLE,
    };
    let factory: IClassFactory = Factory {
        action,
        _life: Lifetime::new(),
    }
    .into();
    unsafe { factory.query(iid, out) }
}

#[implement(IClassFactory)]
struct Factory {
    action: Option<&'static Action>,
    _life: Lifetime,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { out.write(std::ptr::null_mut()) };
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        unsafe { Verb::create(self.action).query(iid, out).ok() }
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LIVE.fetch_add(1, SeqCst);
        } else {
            LIVE.fetch_sub(1, SeqCst);
        }
        Ok(())
    }
}

fn gui() -> Result<PathBuf> {
    let mut module = HMODULE::default();
    let mut path = vec![0; 32768];
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(DllGetClassObject as *const () as _),
            &mut module,
        )?;
        let n = GetModuleFileNameW(Some(module), &mut path) as usize;
        if n == 0 || n >= path.len() {
            return Err(E_FAIL.into());
        }
        Ok(PathBuf::from(OsString::from_wide(&path[..n])).with_file_name("hatchzip-gui.exe"))
    }
}

fn path(item: &IShellItem) -> Result<PathBuf> {
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = PathBuf::from(OsString::from_wide(name.as_wide()));
        CoTaskMemFree(Some(name.0.cast()));
        Ok(path)
    }
}

#[implement(IExplorerCommand, IObjectWithSite)]
struct Verb {
    action: Option<&'static Action>,
    site: RefCell<Option<IUnknown>>,
    _life: Lifetime,
}

impl Verb {
    fn create(action: Option<&'static Action>) -> IExplorerCommand {
        Self {
            action,
            site: RefCell::default(),
            _life: Lifetime::new(),
        }
        .into()
    }

    fn selection(&self, items: Ref<IShellItemArray>, limit: u32) -> Result<Vec<PathBuf>> {
        let pack = self.action.is_some_and(|a| a.id == PACK.id);
        let mut paths = Vec::new();
        if let Some(items) = items.as_ref() {
            for i in 0..unsafe { items.GetCount()? }.min(limit) {
                let p = path(&unsafe { items.GetItemAt(i)? })?;
                if !pack
                    && !p
                        .extension()
                        .is_some_and(|ext| EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
                {
                    return Err(E_INVALIDARG.into());
                }
                paths.push(p);
            }
        }
        // Directory\Background supplies the folder view instead of a selection.
        if paths.is_empty() && pack {
            let site = self.site.borrow().clone().ok_or(E_FAIL)?;
            let view: IFolderView = unsafe { IUnknown_QueryService(&site, &IFolderView::IID)? };
            let folder: IShellFolder = unsafe { view.GetFolder()? };
            paths.push(path(&unsafe { SHGetItemFromObject(&folder)? })?);
        }
        if paths.is_empty() {
            return Err(E_INVALIDARG.into());
        }
        Ok(paths)
    }
}

impl IObjectWithSite_Impl for Verb_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        self.site.replace(site.cloned());
        Ok(())
    }
    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { out.write(std::ptr::null_mut()) };
        let site = self.site.borrow().clone().ok_or(E_FAIL)?;
        unsafe { site.query(iid, out).ok() }
    }
}

fn launch(action: &Action, paths: &[PathBuf]) -> Result<()> {
    let exe = gui()?;
    let batches = super::batches::batches(
        exe.as_os_str().encode_wide().count(),
        action.flag,
        paths.iter().map(|p| p.as_os_str().encode_wide().count()),
    )
    .ok_or(HRESULT::from_win32(ERROR_FILENAME_EXCED_RANGE.0))?;
    // The GUI joins archive tasks with the same flags into one queue.
    for batch in batches {
        Command::new(&exe)
            .args(action.flag.split_ascii_whitespace())
            .args(&paths[batch])
            .spawn()
            .map_err(|e| HRESULT::from_win32(e.raw_os_error().unwrap_or(1) as u32))?;
    }
    Ok(())
}

impl IExplorerCommand_Impl for Verb_Impl {
    fn GetTitle(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        let title = self.action.map_or("HatchZip", |a| a.explorer_label());
        unsafe { SHStrDupW(&HSTRING::from(title)) }
    }
    fn GetIcon(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        let mut icon = gui()?.into_os_string();
        icon.push(",0");
        unsafe { SHStrDupW(&HSTRING::from(icon.as_os_str())) }
    }
    fn GetToolTip(&self, _: Ref<IShellItemArray>) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(GUID::zeroed())
    }
    fn GetState(&self, items: Ref<IShellItemArray>, slow: BOOL) -> Result<u32> {
        // Only the parent needs to filter the selection. Every child accepts
        // exactly the same archives and Invoke revalidates before launch.
        if self.action.is_some_and(|a| a.id != PACK.id) {
            return Ok(ECS_ENABLED.0 as u32);
        }
        // Even one path may need a network round trip. Let Explorer retry
        // on its worker thread before asking for filesystem names.
        if !slow.as_bool() {
            return Err(E_PENDING.into());
        }
        // Preview only the first item. Invoke rejects mixed selections in
        // full before any process can start.
        let state = if self.selection(items, 1).is_ok() {
            ECS_ENABLED
        } else {
            ECS_HIDDEN
        };
        Ok(state.0 as u32)
    }
    fn Invoke(&self, items: Ref<IShellItemArray>, _: Ref<IBindCtx>) -> Result<()> {
        launch(
            self.action.ok_or(E_NOTIMPL)?,
            &self.selection(items, u32::MAX)?,
        )
    }
    fn GetFlags(&self) -> Result<u32> {
        Ok(if self.action.is_none() {
            ECF_HASSUBCOMMANDS
        } else {
            ECF_DEFAULT
        }
        .0 as u32)
    }
    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        if self.action.is_some() {
            return Err(E_NOTIMPL.into());
        }
        Ok(Children::at(0))
    }
}

#[implement(IEnumExplorerCommand)]
struct Children {
    cursor: Cell<usize>,
    _life: Lifetime,
}

impl Children {
    fn at(index: usize) -> IEnumExplorerCommand {
        Self {
            cursor: Cell::new(index),
            _life: Lifetime::new(),
        }
        .into()
    }
}

impl IEnumExplorerCommand_Impl for Children_Impl {
    fn Next(&self, count: u32, out: *mut Option<IExplorerCommand>, fetched: *mut u32) -> HRESULT {
        if out.is_null() || (count != 1 && fetched.is_null()) {
            return E_POINTER;
        }
        let start = self.cursor.get();
        let n = (count as usize).min(ACTIONS.len() - start);
        for (i, action) in ACTIONS[start..start + n].iter().enumerate() {
            unsafe { out.add(i).write(Some(Verb::create(Some(action)))) };
        }
        self.cursor.set(start + n);
        if !fetched.is_null() {
            unsafe { fetched.write(n as u32) };
        }
        if n == count as usize { S_OK } else { S_FALSE }
    }
    fn Skip(&self, count: u32) -> Result<()> {
        let next = self.cursor.get() + count as usize;
        self.cursor.set(next.min(ACTIONS.len()));
        if next > ACTIONS.len() {
            return Err(S_FALSE.into());
        }
        Ok(())
    }
    fn Reset(&self) -> Result<()> {
        self.cursor.set(0);
        Ok(())
    }
    fn Clone(&self) -> Result<IEnumExplorerCommand> {
        Ok(Children::at(self.cursor.get()))
    }
}

#[cfg(test)]
mod tests;

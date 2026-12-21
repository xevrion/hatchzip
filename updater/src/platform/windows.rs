//! Windows: Authenticode, waiting for the app to quit, and finding the
//! HatchZip programs still running from the install folder.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{NonNull, null_mut};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, TRUST_E_NOSIGNATURE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WinVerifyTrust,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};

use super::Trust;
use crate::install::Kind;

pub fn supports(kind: Kind) -> bool {
    matches!(kind, Kind::Setup | Kind::Msi)
}

/// Nothing to refuse up front: both installers install for this user.
pub fn preflight(_kind: Kind, _relaunch: &Path) -> Result<(), String> {
    Ok(())
}

/// The download was checked against the release key already. Once
/// HatchZip's programs carry an Authenticode signature (this helper's own
/// tells), an installer without a valid one is refused too. The installer
/// itself is what `apply` runs.
pub fn stage(_kind: Kind, download: &Path, _work: &Path) -> Result<(PathBuf, String), String> {
    let got = authenticode(download);
    let own = std::env::current_exe()
        .map(|exe| authenticode(&exe))
        .unwrap_or(Trust::Unsigned);
    if own == Trust::Valid && got != Trust::Valid {
        let _ = std::fs::remove_file(download);
        return Err(format!(
            "{} has no valid Authenticode signature ({got:?}), though this HatchZip has one",
            download.display()
        ));
    }
    let word = match got {
        Trust::Valid => "valid",
        Trust::Unsigned => "unsigned",
        Trust::Invalid(_) => "invalid",
    };
    Ok((download.to_owned(), word.into()))
}

/// Only the installers run on Windows; nothing is copied into place.
pub fn prepare(
    kind: Kind,
    _staged: &Path,
    _relaunch: &Path,
    _sha256: Option<&str>,
) -> Result<PathBuf, String> {
    Err(format!("a {} is run, not copied into place", kind.name()))
}

pub fn discard(_prepared: &Path) {}

pub fn put_in_place(
    kind: Kind,
    _prepared: &Path,
    _relaunch: &Path,
) -> Result<Option<String>, String> {
    Err(format!("a {} is run, not copied into place", kind.name()))
}

pub fn relaunch(program: &Path) {
    let mut app = Command::new(program);
    if let Some(dir) = program.parent() {
        app.current_dir(dir);
    }
    let _ = app.spawn();
}

/// Closes the handle when dropped. Only ever holds a handle that is not
/// null and not `INVALID_HANDLE_VALUE`.
struct Owned(NonNull<core::ffi::c_void>);

impl Owned {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
        NonNull::new(handle).map(Self)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is open and owned by this value.
        unsafe { CloseHandle(self.0.as_ptr()) };
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The file's embedded Authenticode signature, checked by Windows against
/// its trusted roots. Revocation is not checked: that would make Windows
/// fetch revocation lists, and the release key's signature, checked
/// before this, is what decides whether a download is ours.
pub fn authenticode(path: &Path) -> Trust {
    let name = wide(path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: name.as_ptr(),
        hFile: null_mut(),
        pgKnownSubject: null_mut(),
    };
    // SAFETY: all-zero is a valid WINTRUST_DATA; the fields that matter are
    // set below.
    let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = WTD_UI_NONE;
    data.fdwRevocationChecks = WTD_REVOKE_NONE;
    data.dwUnionChoice = WTD_CHOICE_FILE;
    data.Anonymous.pFile = &mut file;
    data.dwStateAction = WTD_STATEACTION_VERIFY;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` points at `file`, which points at `name`; all three
    // outlive both calls. INVALID_HANDLE_VALUE as the window means no UI.
    let status =
        unsafe { WinVerifyTrust(INVALID_HANDLE_VALUE, &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; this frees the state the first call kept.
    unsafe { WinVerifyTrust(INVALID_HANDLE_VALUE, &mut action, (&raw mut data).cast()) };
    match status {
        0 => Trust::Valid,
        TRUST_E_NOSIGNATURE => Trust::Unsigned,
        other => Trust::Invalid(other),
    }
}

/// Whether the process is gone within `timeout`. A process that can't be
/// opened is taken as gone: the app only passes its own id.
pub fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    // SAFETY: plain call; the handle, if any, is owned below.
    let Some(process) = Owned::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }) else {
        return true;
    };
    let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: the handle is open.
    unsafe { WaitForSingleObject(process.0.as_ptr(), ms) == WAIT_OBJECT_0 }
}

/// The running programs whose file is directly in `dir`, other than the
/// processes in `except`. A process whose path can't be read (another
/// user's, or a protected one) can't be a HatchZip of this install, which
/// runs as this user.
pub fn running_from(dir: &Path, except: &[u32]) -> Vec<PathBuf> {
    let want = fold(dir.as_os_str().to_owned());
    let mut found = Vec::new();
    // SAFETY: plain call; the handle, if any, is owned below.
    let Some(snapshot) = Owned::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })
    else {
        return found;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: the snapshot is open and `entry.dwSize` is set.
    let mut more = unsafe { Process32FirstW(snapshot.0.as_ptr(), &mut entry) } != 0;
    while more {
        let pid = entry.th32ProcessID;
        if pid != 0
            && !except.contains(&pid)
            && let Some(path) = image_path(pid)
            && path
                .parent()
                .is_some_and(|p| fold(p.as_os_str().to_owned()) == want)
        {
            found.push(path);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0.as_ptr(), &mut entry) } != 0;
    }
    found
}

/// The HatchZip programs running from the install `program` belongs to:
/// everything in its folder.
pub fn running_from_install(program: &Path, except: &[u32]) -> Vec<PathBuf> {
    program
        .parent()
        .map(|dir| running_from(dir, except))
        .unwrap_or_default()
}

fn image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: plain call; the handle, if any, is owned below.
    let process = Owned::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` u16s and outlives the call.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process.0.as_ptr(),
            PROCESS_NAME_WIN32,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    (ok != 0).then(|| PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

/// Windows paths compare without case. Lowercasing is enough for the
/// install folder, which the app passes as Windows reports it.
fn fold(path: OsString) -> String {
    path.to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_lowercase()
}

/// Starts `command` with no console window, outside the app's process
/// group, and out of the app's job object where the job allows it, so
/// neither the app quitting nor whatever started the app (a launcher
/// whose job kills its children when it closes) ends it. A job that
/// forbids breaking away refuses the first try; the second starts it
/// inside that job.
pub fn spawn_detached(command: &mut Command) -> std::io::Result<std::process::Child> {
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match command
        .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
    {
        Ok(child) => Ok(child),
        Err(_) => command.creation_flags(flags).spawn(),
    }
}

/// Where the work folders go: this user's own temporary folder.
pub fn work_parent() -> PathBuf {
    std::env::temp_dir()
}

/// This user's own app data folder for the updater, not shared with other
/// users the way a name in the temporary folder can be.
pub fn state_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("HatchZip")
        .join("updater")
}

/// Opens the file for reading so that, while the handle is open, others may
/// read it (the installer, Windows mapping it to run it) but not write to,
/// rename or delete it.
pub fn open_unwritable(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    std::fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

/// msiexec from System32, not whatever `msiexec` the search path finds.
pub fn msiexec() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join("msiexec.exe")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn finds_a_program_running_from_a_folder() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        let me = std::process::id();
        assert!(super::running_from(dir, &[me]).iter().all(|p| p != &exe));

        // A copy of a system program in its own folder, started, is found
        // until it exits.
        let tmp = tempfile::tempdir().unwrap();
        let ping = tmp.path().join("hz-test-ping.exe");
        std::fs::copy(
            std::path::Path::new(&std::env::var("SystemRoot").unwrap()).join("System32\\PING.EXE"),
            &ping,
        )
        .unwrap();
        let mut child = std::process::Command::new(&ping)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let found = super::running_from(tmp.path(), &[me]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(!super::wait_for_exit(
            child.id(),
            Duration::from_millis(200)
        ));
        child.kill().unwrap();
        assert!(super::wait_for_exit(child.id(), Duration::from_secs(10)));
        let _ = child.wait();
        assert!(super::running_from(tmp.path(), &[me]).is_empty());
    }

    #[test]
    fn an_unsigned_file_is_unsigned() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("x.exe");
        std::fs::write(&file, b"MZ not really a program").unwrap();
        assert!(!matches!(super::authenticode(&file), super::Trust::Valid));
    }
}

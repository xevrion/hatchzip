use super::*;
use windows_core::s;

type GetClass = unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type CanUnload = unsafe extern "system" fn() -> HRESULT;

fn selection(path: &std::path::Path) -> IShellItemArray {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None).unwrap();
        SHCreateShellItemArrayFromShellItem(&item).unwrap()
    }
}

fn title(command: &IExplorerCommand, items: &IShellItemArray) -> String {
    unsafe {
        let name = command.GetTitle(items).unwrap();
        let text = name.to_string().unwrap();
        CoTaskMemFree(Some(name.0.cast()));
        text
    }
}

// CI builds the cdylib first. A normal cargo test only builds the test harness.
#[test]
#[ignore = "requires HATCHZIP_EXPLORER_DLL pointing at the built DLL"]
fn load_explorer_dll() {
    let dll = std::env::var_os("HATCHZIP_EXPLORER_DLL").unwrap();
    let temp = tempfile::tempdir().unwrap();
    // Only ever invoke a recording stub in a fresh directory. The real
    // GUI treats Explorer's extraction commands as already confirmed.
    let copy = temp.path().join("hatchzip_explorer.dll");
    std::fs::copy(dll, &copy).unwrap();
    let stub = temp.path().join("hatchzip-gui.exe");
    assert!(
        Command::new("rustc")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/platform/windows/record_args.rs"
            ))
            .arg("-o")
            .arg(&stub)
            .status()
            .unwrap()
            .success()
    );
    let archive = temp.path().join("空 & 100%.ZIP");
    std::fs::write(&archive, []).unwrap();
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        let module = LoadLibraryW(&HSTRING::from(copy.as_os_str())).unwrap();
        let get: GetClass =
            std::mem::transmute(GetProcAddress(module, s!("DllGetClassObject")).unwrap());
        let unload: CanUnload =
            std::mem::transmute(GetProcAddress(module, s!("DllCanUnloadNow")).unwrap());
        let create = |class: GUID| {
            let mut raw = std::ptr::null_mut();
            get(&class, &IClassFactory::IID, &mut raw).ok().unwrap();
            let factory = IClassFactory::from_raw(raw);
            factory.CreateInstance::<_, IExplorerCommand>(None).unwrap()
        };
        assert_eq!(unload(), S_OK);
        {
            let zip = selection(&archive);
            let folder = selection(temp.path());
            let root = create(ARCHIVES);
            assert_eq!(unload(), S_FALSE);
            assert_eq!(title(&root, &zip), "HatchZip");
            assert_eq!(root.GetFlags().unwrap(), ECF_HASSUBCOMMANDS.0 as u32);
            assert_eq!(root.GetState(&zip, true).unwrap(), ECS_ENABLED.0 as u32);
            assert_eq!(root.GetState(&folder, true).unwrap(), ECS_HIDDEN.0 as u32);
            let many = long_selection(temp.path());
            assert_eq!(root.GetState(&many, false).unwrap_err().code(), E_PENDING);
            assert_eq!(root.GetState(&many, true).unwrap(), ECS_ENABLED.0 as u32);
            let children = root.EnumSubCommands().unwrap();
            drop(root);
            assert_eq!(unload(), S_FALSE);
            for action in ACTIONS {
                let mut slot = [None];
                assert_eq!(children.Next(&mut slot, None), S_OK);
                let child = slot[0].take().unwrap();
                assert_eq!(title(&child, &zip), action.explorer_label());
                if action.id == "extract-here-keep" {
                    child.Invoke(&many, None).unwrap();
                    check_records(temp.path());
                }
                assert_eq!(child.GetState(&zip, false).unwrap(), ECS_ENABLED.0 as u32);
            }
            assert_eq!(children.Next(&mut [None], None), S_FALSE);
            let pack = create(FOLDERS);
            assert_eq!(title(&pack, &folder), PACK.explorer_label());
            assert_eq!(pack.GetState(&folder, true).unwrap(), ECS_ENABLED.0 as u32);
        }
        assert_eq!(unload(), S_OK);
        FreeLibrary(module).unwrap();
        CoUninitialize();
    }
}

const COUNT: usize = 2000;

fn name(i: usize) -> String {
    format!("{i:04} 空 & 100% {}.ZIP", "🦀".repeat(50))
}

fn long_selection(dir: &std::path::Path) -> IShellItemArray {
    let mut ids = Vec::new();
    for i in 0..COUNT {
        let file = dir.join(name(i));
        std::fs::write(&file, []).unwrap();
        let id = unsafe { ILCreateFromPathW(&HSTRING::from(file.as_path())) };
        assert!(!id.is_null());
        ids.push(id.cast_const());
    }
    let items = unsafe { SHCreateShellItemArrayFromIDLists(&ids) }.unwrap();
    for id in ids {
        unsafe { CoTaskMemFree(Some(id.cast())) };
    }
    items
}

fn check_records(dir: &std::path::Path) {
    let mut received = Vec::new();
    let mut records = std::collections::HashSet::new();
    for _ in 0..200 {
        for entry in std::fs::read_dir(dir).unwrap() {
            let record = entry.unwrap().path();
            if record.extension().is_none_or(|e| e != "txt") || !records.insert(record.clone()) {
                continue;
            }
            let args = std::fs::read_to_string(record).unwrap();
            let paths = args
                .strip_prefix("--keep-archive\n--extract-here\n")
                .unwrap();
            for path in paths.lines() {
                let path = std::path::Path::new(path);
                assert!(path.is_file());
                received.push(path.file_name().unwrap().to_str().unwrap().to_owned());
            }
        }
        if received.len() >= COUNT {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(records.len() > 1);
    received.sort();
    assert_eq!(received.len(), COUNT);
    for (i, file) in received.iter().enumerate() {
        assert_eq!(file, &name(i));
    }
}

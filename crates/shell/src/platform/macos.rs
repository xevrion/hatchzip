//! Finder's right-click menu, through Quick Actions: one Automator workflow
//! bundle per action in `~/Library/Services`, each running a one line shell
//! script. Their titles all start with "HatchZip:", so they sit together in
//! Finder's Quick Actions submenu. The one for folders, [`PACK`], keeps its
//! own label, "Pack with HatchZip".

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow};

use crate::{ACTIONS, Action, Dirs, NotInstalled, PACK};

const MARK: &str = "Added by HatchZip; `hatchzip-gui --unregister-shell` removes it.";

/// What Automator writes for a Quick Action that takes files in Finder and
/// runs one "Run Shell Script" action with them as arguments.
const WORKFLOW: &str = include_str!("macos-quick-action.wflow");

/// The types the actions are offered on. A file matches a type it conforms
/// to, so `org.gnu.gnu-zip-archive` also covers `.tgz`. macOS itself declares
/// neither zstd type, older versions may lack the xz ones, and nothing
/// declares `.001`, so HatchZip.app's Info.plist declares all of them;
/// otherwise whether the entries show would depend on which other apps are
/// installed. The dynamic type is what `.001` gets when no installed app
/// declares it, as with a development build.
const FILE_TYPES: &[&str] = &[
    "public.zip-archive",
    "org.7-zip.7-zip-archive",
    "public.tar-archive",
    "org.gnu.gnu-zip-archive",
    "org.gnu.gnu-zip-tar-archive",
    "public.bzip2-archive",
    "public.tar-bzip2-archive",
    "org.tukaani.xz-archive",
    "org.tukaani.tar-xz-archive",
    "com.facebook.zstandard-archive",
    "com.facebook.zstandard-tar-archive",
    "io.github.xevrion.hatchzip.split-part",
    "dyn.ah62d4rv4ge8xaqbv",
];
/// `.r00` has the same type; HatchZip.app declares both extensions.
#[cfg(feature = "rar")]
const RAR_TYPES: &[&str] = &["com.rarlab.rar-archive"];
#[cfg(not(feature = "rar"))]
const RAR_TYPES: &[&str] = &[];

/// What the folder entry is offered on. Not `public.directory`, which also
/// covers app bundles and other packages Finder shows as files.
const FOLDER_TYPES: &[&str] = &["public.folder"];

/// Every Quick Action HatchZip writes.
fn all_actions() -> impl Iterator<Item = &'static Action> {
    ACTIONS.iter().chain([&PACK])
}

pub fn current_dirs() -> Result<Dirs> {
    let home = std::env::home_dir().ok_or_else(|| anyhow!("no home folder"))?;
    Ok(Dirs {
        data: home.join("Library/Services"),
        config: PathBuf::new(),
        system_config: Vec::new(),
    })
}

fn bundle(dirs: &Dirs, id: &str) -> PathBuf {
    dirs.data.join(format!("hatchzip-{id}.workflow"))
}

/// Where a bundle is put together before it replaces the old one. The
/// leading dot and missing `.workflow` keep the services scan away from it.
fn staging(dirs: &Dirs, id: &str) -> PathBuf {
    dirs.data.join(format!(".hatchzip-{id}.tmp"))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The script goes into an XML plist, which holds only Unicode text, so a
/// path that isn't UTF-8 is refused instead of quoted with its bytes replaced,
/// which would point the entry at a file that doesn't exist.
fn sh_quote(path: &Path) -> Result<String> {
    let s = path.to_str().ok_or_else(|| {
        anyhow!(
            "{} is not valid UTF-8; move it to a folder whose path is",
            path.display()
        )
    })?;
    Ok(format!("'{}'", s.replace('\'', "'\\''")))
}

/// HatchZip.app's `CFBundleIdentifier`, from `packaging/macos/Info.plist`.
const BUNDLE_ID: &str = "io.github.xevrion.hatchzip";

/// `HatchZip.app` when `gui` is the executable inside it.
fn app_bundle(gui: &Path) -> Option<&Path> {
    let macos = gui.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app")
        .then_some(app)
}

/// The script a Quick Action runs, with the selected files as its
/// arguments.
fn script(gui: &Path, action: &Action) -> Result<String> {
    let run = match app_bundle(gui) {
        // Launched through Launch Services, the app runs on its own instead
        // of as a child the Quick Action waits for. By bundle id, so the
        // entries keep working after the app is moved or updated. `-n`
        // because `open` passes `--args` only to an app it starts, and would
        // just bring an open HatchZip forward.
        Some(_) => format!(
            "exec /usr/bin/open -n -b {BUNDLE_ID} --args {}",
            action.flag
        ),
        // A build run from outside an app bundle.
        None => format!("exec {} {}", sh_quote(gui)?, action.flag),
    };
    Ok(format!(
        "# {MARK}\n[ \"$#\" -gt 0 ] || exit 0\n{run} \"$@\"\n"
    ))
}

fn info_plist(action: &Action) -> String {
    let (title, types) = if action.id == PACK.id {
        (action.label.to_owned(), FOLDER_TYPES)
    } else {
        (format!("HatchZip: {}", action.label), FILE_TYPES)
    };
    let rar = if action.id == PACK.id {
        &[][..]
    } else {
        RAR_TYPES
    };
    let types: String = types
        .iter()
        .chain(rar)
        .map(|t| format!("\t\t\t\t<string>{t}</string>\n"))
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <!-- {MARK} -->\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>NSServices</key>\n\
         \t<array>\n\
         \t\t<dict>\n\
         \t\t\t<key>NSIconName</key>\n\
         \t\t\t<string>NSActionTemplate</string>\n\
         \t\t\t<key>NSMenuItem</key>\n\
         \t\t\t<dict>\n\
         \t\t\t\t<key>default</key>\n\
         \t\t\t\t<string>{}</string>\n\
         \t\t\t</dict>\n\
         \t\t\t<key>NSMessage</key>\n\
         \t\t\t<string>runWorkflowAsService</string>\n\
         \t\t\t<key>NSRequiredContext</key>\n\
         \t\t\t<dict>\n\
         \t\t\t\t<key>NSApplicationIdentifier</key>\n\
         \t\t\t\t<string>com.apple.finder</string>\n\
         \t\t\t</dict>\n\
         \t\t\t<key>NSSendFileTypes</key>\n\
         \t\t\t<array>\n\
         {types}\
         \t\t\t</array>\n\
         \t\t</dict>\n\
         \t</array>\n\
         </dict>\n\
         </plist>\n",
        xml_escape(&title)
    )
}

fn remove_dir(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Builds the bundle next to its final place and renames it in, so the
/// services scan never reads a half written one.
fn write_bundle(dirs: &Dirs, gui: &Path, action: &Action) -> Result<()> {
    let tmp = staging(dirs, action.id);
    remove_dir(&tmp)?;
    let contents = tmp.join("Contents");
    fs::create_dir_all(&contents).with_context(|| format!("creating {}", contents.display()))?;
    let workflow = WORKFLOW.replace("@COMMAND@", &xml_escape(&script(gui, action)?));
    for (name, text) in [
        ("Info.plist", info_plist(action)),
        ("document.wflow", workflow),
    ] {
        let path = contents.join(name);
        fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
    }
    let dest = bundle(dirs, action.id);
    remove_dir(&dest)?;
    fs::rename(&tmp, &dest).with_context(|| format!("creating {}", dest.display()))
}

/// A mounted disk image goes away when it is ejected, and Gatekeeper runs a
/// quarantined app that was never moved from a temporary copy that goes away
/// at logout, so entries registered from either would stop working.
fn temporary_copy(app: &Path) -> bool {
    app.starts_with("/Volumes")
        || app
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
}

/// Whether `dirs` is the real `~/Library/Services`, so that tests writing to
/// a temporary folder leave the user's services cache alone.
fn is_current(dirs: &Dirs) -> bool {
    current_dirs().is_ok_and(|d| d.data == dirs.data)
}

/// Finder reads Quick Actions from a cache. Best effort: when this fails,
/// the change shows once macOS rebuilds the cache by itself.
fn refresh_services() {
    for arg in ["-flush", "-update"] {
        let _ = Command::new("/System/Library/CoreServices/pbs")
            .arg(arg)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

pub fn register(dirs: &Dirs, gui: &Path) -> Result<Vec<String>> {
    if app_bundle(gui).is_some_and(temporary_copy) {
        return Err(NotInstalled.into());
    }
    for a in all_actions() {
        write_bundle(dirs, gui, a)?;
    }
    if is_current(dirs) {
        refresh_services();
    }
    Ok(vec![format!(
        "Finder Quick Actions: {}",
        dirs.data.display()
    )])
}

pub fn unregister(dirs: &Dirs) -> Result<Vec<String>> {
    for a in all_actions() {
        remove_dir(&staging(dirs, a.id))?;
        remove_dir(&bundle(dirs, a.id))?;
    }
    if is_current(dirs) {
        refresh_services();
    }
    Ok(Vec::new())
}

fn has_bundle(dirs: &Dirs, a: &Action) -> bool {
    bundle(dirs, a.id).join("Contents/document.wflow").exists()
}

pub fn is_registered(dirs: &Dirs) -> bool {
    all_actions().all(|a| has_bundle(dirs, a))
}

/// Whether an earlier version's Quick Actions are there. The first action
/// is checked alone, as on Linux: requiring all of them would miss an
/// install from before an action was added, which is the one that needs
/// registering again.
pub fn has_archive_entries(dirs: &Dirs) -> bool {
    has_bundle(dirs, &ACTIONS[0])
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;

    use super::*;

    const IN_APP: &str = "/Applications/HatchZip.app/Contents/MacOS/hatchzip-gui";

    /// Runs `printf %s <quoted>` in `/bin/sh`, the shell the Quick Action
    /// uses, and returns what the shell made of the quoted word.
    fn sh_word(quoted: &str) -> Vec<u8> {
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf %s {quoted}"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{quoted}");
        out.stdout
    }

    /// `plutil -lint` on `text`, and the value at `key` as plutil reads it.
    fn plist(text: &str, key: &str) -> String {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("Info.plist");
        fs::write(&file, text).unwrap();
        let lint = Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&file)
            .output()
            .unwrap();
        assert!(lint.status.success(), "{lint:?}\n{text}");
        let out = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(&file)
            .output()
            .unwrap();
        assert!(out.status.success(), "{key}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn send_types(text: &str) -> Vec<String> {
        let n: usize = plist(text, "NSServices.0.NSSendFileTypes").parse().unwrap();
        (0..n)
            .map(|i| plist(text, &format!("NSServices.0.NSSendFileTypes.{i}")))
            .collect()
    }

    #[test]
    fn xml_escape_leaves_text_a_plist_reads_back() {
        assert_eq!(xml_escape("a & b"), "a &amp; b");
        assert_eq!(xml_escape("<x>"), "&lt;x&gt;");
        // Quotes need no escaping in element text, which is the only place
        // this is used.
        assert_eq!(xml_escape(r#"say "hi" it's"#), r#"say "hi" it's"#);
        assert_eq!(xml_escape("Extract files… 解压 ü"), "Extract files… 解压 ü");
        // Already escaped text is escaped again, not passed through.
        assert_eq!(xml_escape("&amp;"), "&amp;amp;");

        let raw = "& < > \" ' … 解压 &amp; ]]>";
        let doc = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\
             <dict><key>k</key><string>{}</string></dict></plist>\n",
            xml_escape(raw)
        );
        assert_eq!(plist(&doc, "k"), raw);
    }

    #[test]
    fn sh_quote_survives_the_shell() {
        for p in [
            "/plain/hatchzip-gui",
            "/with space/hatchzip-gui",
            "/it's/a'b''c/'",
            "/$HOME/$(echo no)/${x}",
            "/`echo no`/x",
            "/new\nline/x",
            "/tab\tand \\ backslash/x",
            "/glob/*?[a]/x",
            "/semi;colon|pipe&amp>gt<lt/x",
            "/-dash/x",
            "/ünïcödé/解压/x",
        ] {
            let q = sh_quote(Path::new(p)).unwrap();
            assert_eq!(sh_word(&q), p.as_bytes(), "{p} quoted as {q}");
        }
    }

    #[test]
    fn sh_quote_refuses_a_path_that_is_not_utf8() {
        // 0xff never appears in UTF-8. Quoting it lossily would point the
        // entry at a path with U+FFFD in it, which doesn't exist.
        let p = Path::new(OsStr::from_bytes(b"/odd\xff/hatchzip-gui"));
        let e = sh_quote(p).unwrap_err();
        assert!(format!("{e:#}").contains("not valid UTF-8"), "{e:#}");
        assert!(script(p, &ACTIONS[0]).is_err());
        // Inside an app bundle the path isn't in the script at all.
        let p = Path::new(OsStr::from_bytes(
            b"/odd\xff/HatchZip.app/Contents/MacOS/hatchzip-gui",
        ));
        assert!(script(p, &ACTIONS[0]).is_ok());
    }

    #[test]
    fn app_bundle_only_for_an_executable_in_contents_macos() {
        assert_eq!(
            app_bundle(Path::new(IN_APP)),
            Some(Path::new("/Applications/HatchZip.app"))
        );
        assert_eq!(
            app_bundle(Path::new(
                "/Users/me/Apps/Renamed Copy.app/Contents/MacOS/x"
            )),
            Some(Path::new("/Users/me/Apps/Renamed Copy.app"))
        );
        assert_eq!(
            app_bundle(Path::new("HatchZip.app/Contents/MacOS/hatchzip-gui")),
            Some(Path::new("HatchZip.app"))
        );
        for p in [
            "/usr/local/bin/hatchzip-gui",
            "/repo/target/debug/hatchzip-gui",
            "hatchzip-gui",
            "/",
            "",
            "/Applications/HatchZip/Contents/MacOS/hatchzip-gui",
            "/Applications/HatchZip.app/Contents/Resources/hatchzip-gui",
            "/Applications/HatchZip.app/Other/MacOS/hatchzip-gui",
            "/Applications/HatchZip.app/Contents/MacOS",
            "/Applications/HatchZip.app/hatchzip-gui",
            "Contents/MacOS/hatchzip-gui",
            "/x.app.bak/Contents/MacOS/hatchzip-gui",
        ] {
            assert_eq!(app_bundle(Path::new(p)), None, "{p}");
        }
    }

    #[test]
    fn script_opens_the_app_by_bundle_id() {
        for a in all_actions() {
            let s = script(Path::new(IN_APP), a).unwrap();
            assert_eq!(
                s,
                format!(
                    "# {MARK}\n[ \"$#\" -gt 0 ] || exit 0\n\
                     exec /usr/bin/open -n -b {BUNDLE_ID} --args {} \"$@\"\n",
                    a.flag
                )
            );
            assert!(!s.contains("/Applications"), "{s}");
        }
    }

    /// Outside an app bundle the script runs the GUI itself. Run for real,
    /// with a stand-in that prints its arguments, it gets the flags and
    /// every selected path intact, and does nothing with none selected.
    #[test]
    fn script_outside_an_app_runs_the_gui_with_every_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("it's a $dir `x`");
        fs::create_dir(&dir).unwrap();
        let gui = dir.join("hatchzip gui");
        fs::write(&gui, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
        let mut perm = fs::metadata(&gui).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perm, 0o755);
        fs::set_permissions(&gui, perm).unwrap();

        for a in all_actions() {
            let s = script(&gui, a).unwrap();
            assert!(s.starts_with(&format!("# {MARK}\n")), "{s}");
            let files = ["/a b.zip", "/c'd.7z", "/$e.tar"];
            let out = Command::new("/bin/sh")
                .args(["-c", &s, "sh"])
                .args(files)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let mut want: Vec<&str> = a.flag.split(' ').collect();
            want.extend(files);
            let got = String::from_utf8(out.stdout).unwrap();
            assert_eq!(got.lines().collect::<Vec<_>>(), want, "{}", a.id);

            let none = Command::new("/bin/sh")
                .args(["-c", &s, "sh"])
                .output()
                .unwrap();
            assert!(none.status.success() && none.stdout.is_empty(), "{none:?}");

            // The same script survives the XML it is stored in.
            let wflow = WORKFLOW.replace("@COMMAND@", &xml_escape(&s));
            assert_eq!(
                plist(&wflow, "actions.0.action.ActionParameters.COMMAND_STRING"),
                s.trim_end()
            );
        }
    }

    #[test]
    fn archive_entries_take_archives_only() {
        for a in ACTIONS {
            let text = info_plist(a);
            assert!(text.contains(&format!("<!-- {MARK} -->")));
            assert_eq!(
                plist(&text, "NSServices.0.NSMenuItem.default"),
                format!("HatchZip: {}", a.label)
            );
            assert_eq!(
                plist(&text, "NSServices.0.NSMessage"),
                "runWorkflowAsService"
            );
            assert_eq!(
                plist(
                    &text,
                    "NSServices.0.NSRequiredContext.NSApplicationIdentifier"
                ),
                "com.apple.finder"
            );
            let want: Vec<&str> = FILE_TYPES.iter().chain(RAR_TYPES).copied().collect();
            assert_eq!(send_types(&text), want, "{}", a.id);
            for t in [
                "public.folder",
                "public.directory",
                "public.item",
                "public.data",
            ] {
                assert!(!want.contains(&t), "{t}");
            }
        }
        assert_eq!(RAR_TYPES.is_empty(), !cfg!(feature = "rar"));
    }

    #[test]
    fn pack_entry_takes_folders_only() {
        let text = info_plist(&PACK);
        assert_eq!(
            plist(&text, "NSServices.0.NSMenuItem.default"),
            "Pack with HatchZip"
        );
        assert_eq!(
            plist(&text, "NSServices.0.NSMessage"),
            "runWorkflowAsService"
        );
        assert_eq!(
            plist(
                &text,
                "NSServices.0.NSRequiredContext.NSApplicationIdentifier"
            ),
            "com.apple.finder"
        );
        assert_eq!(send_types(&text), ["public.folder"]);
        assert!(!text.contains("archive"), "{text}");
    }

    /// A label with characters XML treats specially still reads back as is.
    #[test]
    fn info_plist_escapes_the_title() {
        let a = Action {
            id: "x",
            label: "Tom & Jerry <\"'>",
            flag: "--x",
        };
        assert_eq!(
            plist(&info_plist(&a), "NSServices.0.NSMenuItem.default"),
            "HatchZip: Tom & Jerry <\"'>"
        );
    }

    /// An install from before an archive action was added lacks that
    /// action's bundle, and counts as outdated so the app registers again.
    #[test]
    fn a_missing_newer_action_counts_as_outdated() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dirs = Dirs {
            data: tmp.path().join("Library/Services"),
            config: PathBuf::new(),
            system_config: Vec::new(),
        };
        register(&dirs, Path::new(IN_APP)).unwrap();
        assert!(!crate::is_outdated(&dirs));
        let newest = ACTIONS.last().unwrap();
        assert_ne!(newest.id, ACTIONS[0].id);
        remove_dir(&bundle(&dirs, newest.id)).unwrap();
        assert!(!is_registered(&dirs) && crate::is_outdated(&dirs));
        register(&dirs, Path::new(IN_APP)).unwrap();
        assert!(is_registered(&dirs) && !crate::is_outdated(&dirs));
        // Nothing of HatchZip's is nothing to bring up to date.
        unregister(&dirs).unwrap();
        assert!(!crate::is_outdated(&dirs));
    }
}

//! The extension's entry point and its Quick Look class. `main` registers
//! the class Info.plist names as `NSExtensionPrincipalClass`, then hands the
//! process to `NSExtensionMain`, which connects to Quick Look and creates
//! the class for each preview asked of it.

use std::ffi::{CString, c_char, c_int};
use std::fs::File;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol};
use objc2::{AnyThread, ClassType, define_class};
use objc2_core_foundation::CGSize;
use objc2_foundation::{NSData, NSError, NSString};
use objc2_quick_look_ui::{
    QLFilePreviewRequest, QLPreviewProvider, QLPreviewReply, QLPreviewingController,
};
use objc2_uniform_type_identifiers::UTType;

use crate::page;
use crate::preview;
use crate::tr::Tr;

/// The size Quick Look first gives the page; the person can resize it.
const SIZE: CGSize = CGSize {
    width: 760.0,
    height: 560.0,
};

define_class!(
    // The name Info.plist gives as the principal class.
    #[unsafe(super(QLPreviewProvider, NSObject))]
    #[name = "HatchZipPreviewProvider"]
    struct Provider;

    unsafe impl NSObjectProtocol for Provider {}

    unsafe impl QLPreviewingController for Provider {
        #[unsafe(method(providePreviewForFileRequest:completionHandler:))]
        fn provide_preview(
            &self,
            request: &QLFilePreviewRequest,
            handler: &DynBlock<dyn Fn(*mut QLPreviewReply, *mut NSError)>,
        ) {
            let url = unsafe { request.fileURL() };
            // A URL with no path gets the page for an unreadable archive,
            // so Quick Look always has a reply.
            let path = url
                .path()
                .map(|p| PathBuf::from(p.to_string()))
                .unwrap_or_default();
            match reply(path) {
                Some(reply) => {
                    handler.call((Retained::as_ptr(&reply).cast_mut(), std::ptr::null_mut()));
                }
                None => {
                    let domain = NSString::from_str("io.github.xevrion.hatchzip.preview");
                    // SAFETY: no user info, so no dictionary of the wrong type.
                    let error = unsafe { NSError::errorWithDomain_code_userInfo(&domain, 1, None) };
                    handler.call((std::ptr::null_mut(), Retained::as_ptr(&error).cast_mut()));
                }
            }
        }
    }
);

/// How long building one page may take before the extension ends itself.
/// The core gives up on a compressed tar well before this (see
/// [`preview::BUDGET_TIME`]); this is for anything else that hangs. Quick
/// Look starts the extension again for the next preview.
const WATCHDOG: Duration = Duration::from_secs(30);

/// A reply whose page is built when Quick Look asks for it, which Apple
/// asks of the heavy work, rather than here. `None` only if the system has
/// no HTML type.
fn reply(path: PathBuf) -> Option<Retained<QLPreviewReply>> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = NSString::from_str(&name);
    let build = RcBlock::new(
        move |_: NonNull<QLPreviewReply>, _: *mut *mut NSError| -> *mut NSData {
            let done = Arc::new(AtomicBool::new(false));
            let watched = done.clone();
            std::thread::spawn(move || {
                std::thread::sleep(WATCHDOG);
                if !watched.load(Ordering::Relaxed) {
                    std::process::exit(1);
                }
            });
            // A panic must not unwind into Quick Look's frames.
            let html = std::panic::catch_unwind(|| html(&path, &name)).unwrap_or_else(|_| {
                page::render(&name, &preview::Preview::Unreadable, &Tr::english())
            });
            done.store(true, Ordering::Relaxed);
            Retained::autorelease_return(NSData::with_bytes(html.as_bytes()))
        },
    );
    let html_type = UTType::typeWithIdentifier(&NSString::from_str("public.html"))?;
    let reply = unsafe {
        QLPreviewReply::initWithDataOfContentType_contentSize_dataCreationBlock(
            QLPreviewReply::alloc(),
            &html_type,
            SIZE,
            &build,
        )
    };
    unsafe { reply.setTitle(&title) };
    Some(reply)
}

fn html(path: &std::path::Path, name: &str) -> String {
    let tr = Tr::system();
    let preview = match File::open(path) {
        Ok(file) => preview::preview(&file, path),
        Err(_) => preview::Preview::Unreadable,
    };
    page::render(name, &preview, &tr)
}

unsafe extern "C" {
    // Foundation's entry point for an app extension.
    fn NSExtensionMain(argc: c_int, argv: *const *const c_char) -> c_int;
}

pub fn main() {
    // Registered before NSExtensionMain looks it up by name.
    let _ = Provider::class();
    let args: Vec<CString> = std::env::args_os()
        .filter_map(|a| CString::new(a.into_encoded_bytes()).ok())
        .collect();
    let argv: Vec<*const c_char> = args
        .iter()
        .map(|a| a.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    // SAFETY: argv is a null-terminated array of C strings that outlives
    // the call, which never returns while the extension runs.
    let code = unsafe { NSExtensionMain(args.len() as c_int, argv.as_ptr()) };
    std::process::exit(code);
}

//! The archive's download mark: on Windows, the `Zone.Identifier` stream a
//! browser gives a file it downloads, which SmartScreen and Office look at
//! before opening it. Explorer and 7-Zip copy it to every file they extract,
//! and so does this. Other systems have no such stream, and there is never
//! a mark to copy.
//!
//! The mark is a courtesy to the person, not part of the output: a mark
//! that cannot be read or written never stops an extraction. The run says
//! so once, in its warning, and the files go on without it.

use std::fs::File;
use std::sync::OnceLock;

use crate::archive::storage::Storage;
use crate::platform;

/// The mark read from an archive when it was opened, before any run cut
/// it, and the first thing that went wrong with it. Shared by the threads
/// that write the files of one extraction.
#[derive(Debug, Default)]
pub(crate) struct Mark {
    bytes: Option<Box<[u8]>>,
    problem: OnceLock<String>,
}

impl Mark {
    /// The mark of `storage`'s first volume, which a split set's browser
    /// download would have. An archive handed over open is only called by
    /// its name, which may open another file, so it has none.
    pub(crate) fn of(storage: &Storage) -> Self {
        let mark = Self::default();
        if storage.is_held() {
            return mark;
        }
        let read = match knob("read") {
            Some(e) => Err(e),
            None => platform::download_mark(storage.primary()),
        };
        match read {
            Ok(bytes) => Self {
                bytes: bytes.map(Vec::into_boxed_slice),
                ..mark
            },
            Err(e) => {
                let _ = mark.problem.set(format!(
                    "the archive's download mark (its Zone.Identifier stream) could not be read \
                     ({e}), so the extracted files do not carry it"
                ));
                mark
            }
        }
    }

    /// Gives `file`, a finished part file not yet named, the mark. Called
    /// before its modified time is set, since writing the mark changes it,
    /// and before any journal claims the file. A failure is kept for the
    /// warning and the file goes on without the mark.
    pub(crate) fn give(&self, file: &File, shown: &std::path::Path) {
        let Some(bytes) = &self.bytes else {
            return;
        };
        let written = match knob("write") {
            Some(e) => Err(e),
            None => platform::mark_download(file, bytes),
        };
        if let Err(e) = written {
            let _ = self.problem.set(format!(
                "the archive's download mark (its Zone.Identifier stream) could not be given to \
                 {} ({e}); it and any other file this happened to do not carry it",
                platform::shown_path(shown)
            ));
        }
    }

    /// What went wrong with the mark during this run, if anything.
    pub(crate) fn warning(&self) -> Option<String> {
        self.problem.get().cloned()
    }
}

/// `HATCHZIP_MARK_FAIL=read` or `write` fails that step as a file system
/// without room for the stream would, for the test suite. Debug builds only.
fn knob(step: &str) -> Option<std::io::Error> {
    if !cfg!(debug_assertions) {
        return None;
    }
    (std::env::var("HATCHZIP_MARK_FAIL").ok()? == step)
        .then(|| std::io::Error::other("the test suite refused it"))
}

/// `warning` with the mark's, if there is one, after it.
pub(crate) fn join(warning: Option<String>, mark: Option<String>) -> Option<String> {
    match (warning, mark) {
        (Some(a), Some(b)) => Some(format!("{a}. Also, {b}")),
        (a, b) => a.or(b),
    }
}

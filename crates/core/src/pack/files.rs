//! Adding the files of a pack to its ZIP, compressed on several threads.
//!
//! The calling thread opens, reads and checks every file, one after the
//! other in the order of the entries, and writes every byte of the archive.
//! The other threads get a file's bytes and give back what goes into the
//! archive for them (see `threads.rs`). A file up to [`PIECE`] is one job.
//! A longer one is a job for each piece, so one large file is compressed on
//! every thread too.
//!
//! When [`add`] returns, no thread is left and every entry is in the
//! writer, as if one thread had done it all. A pack that removes its
//! sources flushes, compares and journals the batch only after that.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};

use super::threads::{self, Queue, Work};
use super::writer::{Meta, Method, Open, PIECE, Packed, Stopped, Writer};
use super::{Entry, Kind, Password};
use crate::engine::crash_point;
use crate::platform::{self, Identity};

/// How much of a piece the next one is compressed with: deflate's window.
const WINDOW: usize = 32 * 1024;

/// What a file is read with at a time.
const READ: usize = 256 * 1024;

/// A source, open, and what it has to still be once it is read. That is not
/// always what the folder's listing says (see `platform::settled_identity`).
pub(super) struct Opened {
    pub src: File,
    pub id: Option<Identity>,
}

/// A file is in the archive, and what it was while it was read, or why it
/// is left out.
pub(super) type How = Result<Option<Identity>, String>;

/// What the two kinds of pack do differently with a file. Everything here
/// runs on the calling thread. An `Err(String)` is why the file is left out
/// of the archive.
pub(super) trait Files {
    /// Entry number `n` of the run is next into the archive.
    fn begins(&mut self, _n: usize) {}

    /// Opens a file, unless it is not what it was when the folder was
    /// listed.
    fn open(&mut self, e: &Entry) -> Result<Opened, String>;

    /// Says so if a file changed since it was opened. Asked once all of it
    /// was read.
    fn unchanged(&mut self, e: &Entry, file: &Opened) -> Result<(), String>;

    /// Writes the entry of a folder or a link.
    fn add_other(&mut self, w: &mut Writer, e: &Entry) -> Result<()>;

    /// The file is in the archive, or nothing of it is.
    fn added(&mut self, w: &mut Writer, e: &Entry, how: How) -> Result<()>;
}

/// Adds `entries` to `w` in their order. `read` hears how many bytes each
/// read took, and `stop` is checked between reads.
pub(super) fn add(
    w: &mut Writer,
    entries: &[Entry],
    method: Method,
    files: &mut impl Files,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<()> {
    add_on(threads::threads(), w, entries, method, files, stop, read)
}

/// Adds one file that is already open, for a caller that writes a ZIP of
/// its own. It has to still be `id` once all of it is read. An error leaves
/// the writer unfit to go on with.
pub(crate) fn add_open(
    w: &mut Writer,
    meta: &Meta,
    path: &Path,
    src: File,
    id: Identity,
    method: Method,
    stop: &AtomicBool,
) -> Result<()> {
    let entry = Entry {
        name: meta.name.to_owned(),
        path: path.to_owned(),
        kind: Kind::File(id.size),
        mode: meta.mode,
        mtime: meta.mtime,
        id: Some(id),
        keep: None,
    };
    let mut one = One(Some(src));
    add(w, &[entry], method, &mut one, stop, &mut |_| {})
}

/// The file of [`add_open`]. Leaving it out is an error.
struct One(Option<File>);

impl Files for One {
    fn open(&mut self, e: &Entry) -> Result<Opened, String> {
        let src = self.0.take().ok_or("it was already added")?;
        Ok(Opened { src, id: e.id })
    }

    fn unchanged(&mut self, _: &Entry, file: &Opened) -> Result<(), String> {
        match platform::file_identity(&file.src) {
            Ok(now) if Some(now) == file.id => Ok(()),
            Ok(_) => Err("it changed while being added".into()),
            Err(err) => Err(format!("it could not be checked again: {err}")),
        }
    }

    fn add_other(&mut self, _: &mut Writer, _: &Entry) -> Result<()> {
        bail!("it is not a file")
    }

    fn added(&mut self, _: &mut Writer, _: &Entry, how: How) -> Result<()> {
        how.map(|_| ()).map_err(anyhow::Error::msg)
    }
}

fn add_on(
    threads: usize,
    w: &mut Writer,
    entries: &[Entry],
    method: Method,
    files: &mut impl Files,
    stop: &AtomicBool,
    read: &mut dyn FnMut(u64),
) -> Result<()> {
    // Every thread has a piece in hand and the next one waiting.
    let room = 2 * threads as u64 * PIECE;
    let password = w.password().cloned().map(Arc::new);
    let mut adding = Adding {
        w,
        entries: entries.iter(),
        method,
        password,
        files,
        reader: Reader {
            stop,
            read,
            again: false,
            buf: vec![0; READ],
        },
        reading: None,
        writing: None,
        begun: 0,
    };
    threads::in_order(threads, room, &mut adding)
}

fn meta(e: &Entry) -> Meta<'_> {
    Meta {
        name: &e.name,
        mode: e.mode,
        mtime: e.mtime,
    }
}

/// What reaches the archive, in its order.
enum Step<'a> {
    /// A folder or a link.
    Other(&'a Entry),
    /// A file that is left out, before anything of it was written.
    Left(&'a Entry, String),
    Whole(&'a Entry, Option<Identity>, io::Result<Packed>),
    /// A file in pieces, and its size.
    Begin(&'a Entry, u64),
    Piece(&'a Entry, io::Result<Packed>),
    /// All of it was read, or why it is left out.
    End(&'a Entry, Result<Reading<'a>, String>),
}

struct Adding<'a, 'r, F> {
    w: &'r mut Writer,
    entries: std::slice::Iter<'a, Entry>,
    method: Method,
    password: Option<Arc<Password>>,
    files: &'r mut F,
    reader: Reader<'r>,
    /// The file whose pieces are being given out.
    reading: Option<Reading<'a>>,
    /// The file whose pieces are being written, and where it began.
    writing: Option<((u64, usize), Open)>,
    begun: usize,
}

impl<'a, F: Files> Work<'a, Step<'a>> for Adding<'a, '_, F> {
    fn give(&mut self, queue: &mut Queue<'a, Step<'a>>) -> Result<bool> {
        self.reader.go_on()?;
        let method = self.method;
        if let Some(mut file) = self.reading.take() {
            let e = file.e;
            match self.reader.piece(&mut file)? {
                Err(why) => queue.ready(Step::End(e, Err(why))),
                Ok(data) => {
                    let last = file.done == file.size;
                    let window = data[data.len().saturating_sub(WINDOW)..].to_vec();
                    let before = std::mem::replace(&mut file.window, window);
                    queue.run(data.len() as u64, move || {
                        #[cfg(debug_assertions)]
                        if !before.is_empty() && super::knob("HATCHZIP_PACK_PANIC").is_some() {
                            panic!("test panic after the first piece");
                        }
                        Step::Piece(e, Packed::piece(data, &before, last, method))
                    });
                    if last {
                        let read = self.files.unchanged(e, &file.opened).map(|()| file);
                        queue.ready(Step::End(e, read));
                    } else {
                        self.reading = Some(file);
                    }
                }
            }
            return Ok(true);
        }
        let Some(e) = self.entries.next() else {
            return Ok(false);
        };
        let Kind::File(size) = e.kind else {
            queue.ready(Step::Other(e));
            return Ok(true);
        };
        let mut file = match self.files.open(e) {
            Ok(opened) => Reading::new(e, opened, size),
            Err(why) => {
                queue.ready(Step::Left(e, why));
                return Ok(true);
            }
        };
        if size > PIECE {
            queue.ready(Step::Begin(e, size));
            self.reading = Some(file);
            return Ok(true);
        }
        let read = match self.reader.piece(&mut file)? {
            Ok(data) => self.files.unchanged(e, &file.opened).map(|()| data),
            Err(why) => Err(why),
        };
        match read {
            Err(why) => queue.ready(Step::Left(e, why)),
            Ok(data) => {
                let (id, password) = (file.opened.id, self.password.clone());
                queue.run(data.len() as u64, move || {
                    Step::Whole(e, id, Packed::file(data, method, password.as_deref()))
                });
            }
        }
        Ok(true)
    }

    fn take(&mut self, step: Step<'a>) -> Result<()> {
        // A stop may come once everything is read.
        self.reader.go_on()?;
        let (Step::Other(e)
        | Step::Left(e, _)
        | Step::Whole(e, ..)
        | Step::Begin(e, _)
        | Step::Piece(e, _)
        | Step::End(e, _)) = step;
        if !matches!(step, Step::Piece(..) | Step::End(..)) {
            self.files.begins(self.begun);
            self.begun += 1;
        }
        self.write(step).or_else(|err| {
            if err.is::<Stopped>() {
                return Err(err);
            }
            Err(err).with_context(|| format!("adding {}", platform::shown_path(&e.path)))
        })
    }
}

impl<'a, F: Files> Adding<'a, '_, F> {
    fn write(&mut self, step: Step<'a>) -> Result<()> {
        match step {
            Step::Other(e) => self.files.add_other(self.w, e),
            Step::Left(e, why) => self.files.added(self.w, e, Err(why)),
            Step::Whole(e, id, file) => {
                self.w.add_file(&meta(e), &file?)?;
                self.files.added(self.w, e, Ok(id))
            }
            Step::Begin(e, size) => {
                let mark = self.w.mark();
                self.writing = Some((mark, self.w.begin(&meta(e), size, self.method)?));
                Ok(())
            }
            Step::Piece(_, piece) => {
                let (_, open) = self.writing.as_mut().expect("the file was begun");
                self.w.append(open, &piece?)?;
                crash_point("pack-after-piece");
                Ok(())
            }
            Step::End(e, read) => {
                let (mark, open) = self.writing.take().expect("the file was begun");
                let how = match read {
                    // Deflate made it larger, so it is written again as it
                    // is, over what was written.
                    Ok(file) if open.compressed > file.size => {
                        self.w.rewind(mark)?;
                        self.store(file)?
                    }
                    Ok(file) => {
                        self.w.end(open)?;
                        Ok(file.opened.id)
                    }
                    Err(why) => Err(why),
                };
                if how.is_err() {
                    self.w.rewind(mark)?;
                }
                self.files.added(self.w, e, how)
            }
        }
    }

    /// Writes a file stored, from its beginning.
    fn store(&mut self, mut file: Reading<'a>) -> Result<How> {
        let e = file.e;
        if let Err(err) = file.opened.src.seek(SeekFrom::Start(0)) {
            return Ok(Err(unreadable(&err)));
        }
        file.done = 0;
        let mut open = self.w.begin(&meta(e), file.size, Method::Store)?;
        while file.done < file.size {
            self.reader.again = true;
            let piece = self.reader.piece(&mut file);
            self.reader.again = false;
            match piece? {
                Ok(data) => {
                    let piece = Packed::piece(data, &[], false, Method::Store)?;
                    self.w.append(&mut open, &piece)?;
                }
                Err(why) => return Ok(Err(why)),
            }
        }
        if let Err(why) = self.files.unchanged(e, &file.opened) {
            return Ok(Err(why));
        }
        self.w.end(open)?;
        Ok(Ok(file.opened.id))
    }
}

/// A file part of the way through.
struct Reading<'a> {
    e: &'a Entry,
    opened: Opened,
    /// What it held when it was listed, and [`Files::open`] found.
    size: u64,
    done: u64,
    /// The end of the last piece read.
    window: Vec<u8>,
}

impl<'a> Reading<'a> {
    fn new(e: &'a Entry, opened: Opened, size: u64) -> Self {
        Self {
            e,
            opened,
            size,
            done: 0,
            window: Vec::new(),
        }
    }
}

struct Reader<'r> {
    stop: &'r AtomicBool,
    read: &'r mut dyn FnMut(u64),
    /// This file was read before, so its bytes are counted already.
    again: bool,
    buf: Vec<u8>,
}

fn unreadable(err: &io::Error) -> String {
    format!("it could not be read: {err}")
}

impl Reader<'_> {
    fn go_on(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(Stopped.into());
        }
        Ok(())
    }

    /// Reads up to [`PIECE`] bytes more of a file, all of them unless the
    /// file ends there. A file that ends early or goes on past its size
    /// changed since it was opened.
    fn piece(&mut self, file: &mut Reading) -> Result<Result<Vec<u8>, String>> {
        let changed = || Ok(Err("it changed while it was read".to_owned()));
        let want = (file.size - file.done).min(PIECE) as usize;
        let last = file.done + want as u64 == file.size;
        let mut data = Vec::with_capacity(want);
        while data.len() < want || last {
            self.go_on()?;
            let left = want - data.len();
            // The last piece is read on until nothing comes, which is how a
            // file that grew shows.
            let room = if last { READ } else { left.min(READ) };
            let n = match file.opened.src.read(&mut self.buf[..room]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Ok(Err(unreadable(&e))),
            };
            if n == 0 {
                break;
            }
            if !self.again {
                (self.read)(n as u64);
            }
            if n > left {
                return changed();
            }
            data.extend_from_slice(&self.buf[..n]);
        }
        if data.len() < want {
            return changed();
        }
        file.done += want as u64;
        Ok(Ok(data))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    type OnRead = Box<dyn FnMut(&Entry)>;

    /// Takes every file as it is and notes what became of it.
    #[derive(Default)]
    struct Plain {
        order: Vec<String>,
        left: BTreeMap<String, String>,
        /// What each file was opened as. Not what the disk says, as on
        /// Android, where reading can move a change time: this one has to
        /// come back with the file at every step.
        opened: BTreeMap<String, Identity>,
        /// Called when a file is asked about after it was read.
        read: Option<OnRead>,
    }

    impl Files for Plain {
        fn open(&mut self, e: &Entry) -> Result<Opened, String> {
            let src = File::open(&e.path).map_err(|e| e.to_string())?;
            let mut id = platform::file_identity(&src).map_err(|e| e.to_string())?;
            id.ctime.0 += 1 + self.opened.len() as i64;
            self.opened.insert(e.name.clone(), id);
            Ok(Opened { src, id: Some(id) })
        }

        fn unchanged(&mut self, e: &Entry, file: &Opened) -> Result<(), String> {
            assert_eq!(file.id.as_ref(), self.opened.get(&e.name), "{}", e.name);
            if let Some(read) = &mut self.read {
                read(e);
            }
            match file.src.metadata() {
                Ok(m) if m.len() == e.size() => Ok(()),
                _ => Err("another size".into()),
            }
        }

        fn add_other(&mut self, w: &mut Writer, e: &Entry) -> Result<()> {
            let name = format!("{}/", e.name);
            w.add_dir(&Meta {
                name: &name,
                ..meta(e)
            })?;
            self.order.push(name);
            Ok(())
        }

        fn added(&mut self, _: &mut Writer, e: &Entry, how: How) -> Result<()> {
            match how {
                Ok(id) => {
                    assert_eq!(id.as_ref(), self.opened.get(&e.name), "{}", e.name);
                    self.order.push(e.name.clone());
                }
                Err(why) => {
                    self.left.insert(e.name.clone(), why);
                }
            }
            Ok(())
        }
    }

    fn entry(name: &str, path: &Path) -> Entry {
        let kind = match std::fs::metadata(path).unwrap() {
            m if m.is_dir() => Kind::Dir,
            m => Kind::File(m.len()),
        };
        Entry {
            name: name.into(),
            path: path.into(),
            kind,
            mode: 0o100644,
            mtime: None,
            id: None,
            keep: None,
        }
    }

    /// Adds the file at `path` under what `meta` says.
    pub fn add_one(w: &mut Writer, meta: &Meta, path: &Path, method: Method) {
        let e = Entry {
            mode: meta.mode,
            mtime: meta.mtime,
            ..entry(meta.name, path)
        };
        let mut files = Plain::default();
        let stop = AtomicBool::new(false);
        add(w, &[e], method, &mut files, &stop, &mut |_| {}).unwrap();
        assert!(files.left.is_empty(), "{:?}", files.left);
    }

    fn text(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        let mut out = Vec::with_capacity(len + 16);
        while out.len() < len {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            out.extend_from_slice(
                ["the ", "zip ", "archive ", "of ", "a ", "folder\n"][x as usize % 6].as_bytes(),
            );
            if x.is_multiple_of(11) {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        out.truncate(len);
        out
    }

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    const P: usize = PIECE as usize;

    /// Files around every size where something changes, folders between
    /// them, and some that deflate makes larger.
    fn sample(dir: &Path) -> Vec<(Entry, Vec<u8>)> {
        let files = [
            ("empty", Vec::new()),
            ("one", b"x".to_vec()),
            ("small", text(9_000, 1)),
            ("piece", text(P, 2)),
            ("piece-and-one", text(P + 1, 3)),
            ("small-noise", noise(5_000, 4)),
            ("two-pieces", text(2 * P, 5)),
            ("noise", noise(2 * P + 77, 6)),
            ("large", text(3 * P + 12_345, 7)),
            ("last", text(300, 8)),
        ];
        let mut out = Vec::new();
        for (i, (name, data)) in files.into_iter().enumerate() {
            if i % 3 == 0 {
                let folder = dir.join(format!("d{i}"));
                std::fs::create_dir(&folder).unwrap();
                out.push((entry(&format!("d{i}"), &folder), Vec::new()));
            }
            let path = dir.join(name);
            std::fs::write(&path, &data).unwrap();
            out.push((entry(name, &path), data));
        }
        out
    }

    fn written(
        threads: usize,
        entries: &[Entry],
        method: Method,
        password: Option<&str>,
    ) -> Vec<u8> {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("a.zip");
        let mut w = Writer::new(File::create(&archive).unwrap(), false);
        w.protect(password.map(|p| Password::new(p).unwrap()));
        let mut files = Plain::default();
        let (stop, mut read) = (AtomicBool::new(false), 0);
        add_on(
            threads,
            &mut w,
            entries,
            method,
            &mut files,
            &stop,
            &mut |n| {
                read += n;
            },
        )
        .unwrap();
        w.finish().unwrap();
        assert!(files.left.is_empty(), "{:?}", files.left);
        assert_eq!(read, entries.iter().map(Entry::size).sum::<u64>());
        let names: Vec<_> = entries
            .iter()
            .map(|e| match e.kind {
                Kind::Dir => format!("{}/", e.name),
                _ => e.name.clone(),
            })
            .collect();
        assert_eq!(files.order, names);
        std::fs::read(&archive).unwrap()
    }

    /// The number of threads never shows in the archive, and every entry
    /// comes back through the zip crate, whose CRC-32 check covers the one
    /// put together from the pieces.
    #[test]
    fn every_number_of_threads_writes_the_same_archive() {
        let tmp = tempfile::tempdir().unwrap();
        let (entries, data): (Vec<_>, Vec<_>) = sample(tmp.path()).into_iter().unzip();
        // One level of each of the encoder's strategies.
        let levels = [1, 2, 6, 7, 9].map(Method::Deflate);
        for method in std::iter::once(Method::Store).chain(levels) {
            let one = written(1, &entries, method, None);
            for threads in [2, 5] {
                let many = written(threads, &entries, method, None);
                assert!(one == many, "{method:?} differs on {threads} threads");
            }
            let mut zip = zip::ZipArchive::new(io::Cursor::new(&one)).unwrap();
            for (i, (e, data)) in entries.iter().zip(&data).enumerate() {
                let mut got = Vec::new();
                let mut file = zip.by_index(i).unwrap();
                let grows = matches!(e.name.as_str(), "empty" | "one" | "small-noise" | "noise");
                if e.size() > 0 {
                    assert_eq!(
                        file.compression() == zip::CompressionMethod::Stored,
                        grows || method == Method::Store,
                        "{method:?}: {}",
                        e.name
                    );
                }
                file.read_to_end(&mut got).unwrap();
                assert!(got == *data, "{method:?}: {} differs", e.name);
            }
        }
    }

    /// Encryption is random, so the archives differ, but not in length, and
    /// each entry opens with the password, in one piece or in many.
    #[test]
    fn encrypted_files_come_back_from_any_number_of_threads() {
        let tmp = tempfile::tempdir().unwrap();
        let (entries, data): (Vec<_>, Vec<_>) = sample(tmp.path()).into_iter().unzip();
        for method in [Method::Store, Method::Deflate(6)] {
            let lens = [1, 4].map(|threads| {
                let archive = written(threads, &entries, method, Some("a password"));
                let mut zip = zip::ZipArchive::new(io::Cursor::new(&archive)).unwrap();
                for (i, (e, data)) in entries.iter().zip(&data).enumerate() {
                    if e.size() == 0 {
                        continue;
                    }
                    let mut got = Vec::new();
                    let mut file = zip.by_index_decrypt(i, b"a password").unwrap();
                    file.read_to_end(&mut got).unwrap();
                    assert!(got == *data, "{method:?}: {} differs", e.name);
                }
                archive.len()
            });
            assert_eq!(lens[0], lens[1], "{method:?}");
        }
    }

    /// A file found changed after some of its pieces are in the archive
    /// leaves nothing of itself there, and the ones after it are whole. So
    /// does one that changes while it is written again stored.
    #[test]
    fn a_large_file_that_changes_is_taken_back_out() {
        for threads in [1, 4] {
            for (name, asked) in [("large", 1), ("noise", 1), ("noise", 2)] {
                let tmp = tempfile::tempdir().unwrap();
                let (entries, data): (Vec<_>, Vec<_>) = sample(tmp.path()).into_iter().unzip();
                let mut seen = 0;
                let mut files = Plain {
                    read: Some(Box::new(move |e| {
                        if e.name == name {
                            seen += 1;
                            if seen == asked {
                                let f = File::options().write(true).open(&e.path).unwrap();
                                f.set_len(e.size() + 1).unwrap();
                            }
                        }
                    })),
                    ..Plain::default()
                };
                let archive = tmp.path().join("a.zip");
                let mut w = Writer::new(File::create(&archive).unwrap(), false);
                let stop = AtomicBool::new(false);
                let method = Method::Deflate(6);
                add_on(
                    threads,
                    &mut w,
                    &entries,
                    method,
                    &mut files,
                    &stop,
                    &mut |_| {},
                )
                .unwrap();
                w.finish().unwrap();
                let left: Vec<_> = files.left.keys().collect();
                assert_eq!(left, [name], "{threads} threads, asked {asked}");
                let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
                assert_eq!(zip.len(), entries.len() - 1);
                assert!(zip.by_name(name).is_err());
                for (e, data) in entries.iter().zip(&data) {
                    if e.name != name && e.size() > 0 {
                        let mut got = Vec::new();
                        zip.by_name(&e.name).unwrap().read_to_end(&mut got).unwrap();
                        assert!(got == *data, "{} differs", e.name);
                    }
                }
            }
        }
    }

    /// A file added on its own is refused when it is not what the caller saw,
    /// whether it is one job, several, or read again to be stored.
    #[test]
    fn an_open_file_that_changed_is_not_added() {
        let tmp = tempfile::tempdir().unwrap();
        let sizes = [
            ("small", text(5_000, 1)),
            ("large", text(2 * P + 9, 2)),
            ("noise", noise(P + 9, 3)),
        ];
        for (name, data) in sizes {
            let path = tmp.path().join(name);
            std::fs::write(&path, &data).unwrap();
            let id = platform::path_identity(&path).unwrap();
            let mut before = id;
            before.mtime.0 -= 1;
            for (id, taken) in [(id, true), (before, false)] {
                let archive = tmp.path().join("a.zip");
                let mut w = Writer::new(File::create(&archive).unwrap(), false);
                let meta = Meta {
                    name,
                    mode: 0o100644,
                    mtime: None,
                };
                let stop = AtomicBool::new(false);
                let src = File::open(&path).unwrap();
                let method = Method::Deflate(6);
                let added = add_open(&mut w, &meta, &path, src, id, method, &stop);
                if !taken {
                    let err = format!("{:#}", added.unwrap_err());
                    assert!(err.contains("changed while being added"), "{name}: {err}");
                    continue;
                }
                added.unwrap();
                w.finish().unwrap();
                let mut zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
                let mut got = Vec::new();
                zip.by_name(name).unwrap().read_to_end(&mut got).unwrap();
                assert!(got == data, "{name} differs");
            }
        }
    }

    /// A stop in the middle of a large file ends the run without reading
    /// the rest of it.
    #[test]
    fn a_stop_inside_a_large_file_is_heard() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("large");
        std::fs::write(&path, text(40 * P, 9)).unwrap();
        for threads in [1, 3] {
            let mut w = Writer::new(tempfile::tempfile().unwrap(), false);
            let (stop, mut read) = (AtomicBool::new(false), 0);
            let err = add_on(
                threads,
                &mut w,
                &[entry("large", &path)],
                Method::Deflate(6),
                &mut Plain::default(),
                &stop,
                &mut |n| {
                    read += n;
                    stop.store(read >= 2 * PIECE, Ordering::Relaxed);
                },
            )
            .unwrap_err();
            assert!(err.is::<Stopped>(), "{err:#}");
            assert_eq!(read, 2 * PIECE);
        }
    }
}

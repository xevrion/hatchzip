//! UnRAR's decoder saved between two files of a solid RAR 5 archive and
//! restored into a fresh one, with the patched UnRAR
//! (`vendor/unrar-ng-sys/HATCHZIP.md`). `solid` extracts with it, and
//! `docs/design/solid-rar.md` has the design.

use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;

use anyhow::{Context, Result};

use super::super::storage::Storage;
use super::{Msg, Session, failure, native};

/// What a snapshot holds in front of the window's bytes.
const FIXED: usize = 499;
/// Where it says how much of the window follows.
const HELD_AT: usize = 24;

/// What the callback of one save or load works on, and the error it ended
/// with, which UnRAR only passes on as a failed write or read.
struct Transfer<T> {
    with: T,
    error: Option<io::Error>,
}

impl<T> Transfer<T> {
    /// Runs `step` over one piece, as the callback's answer to UnRAR.
    fn piece(&mut self, step: impl FnOnce(&mut T) -> io::Result<()>) -> i32 {
        match step(&mut self.with) {
            Ok(()) => 1,
            Err(e) => {
                self.error = Some(e);
                0
            }
        }
    }

    fn outcome(self, status: i32) -> Result<()> {
        match (self.error, status) {
            (Some(e), _) => Err(e.into()),
            (None, native::ERAR_SUCCESS) => Ok(()),
            (None, s) => Err(failure(s, false)),
        }
    }
}

extern "C" fn write_piece(user: native::LPARAM, at: *mut u8, len: usize) -> i32 {
    // SAFETY: `user` is the `Transfer` `save_state` holds for the whole call,
    // and nothing else uses it meanwhile. UnRAR passes `len` bytes of its own
    // at `at`, never null, valid until this returns.
    let (t, piece) = unsafe {
        (
            &mut *(user as *mut Transfer<&mut dyn Write>),
            std::slice::from_raw_parts(at, len),
        )
    };
    t.piece(|to| to.write_all(piece))
}

extern "C" fn read_piece(user: native::LPARAM, at: *mut u8, len: usize) -> i32 {
    // SAFETY: as in `write_piece`. The bytes may be uninitialized, since the
    // window is filled for the first time, so they are zeroed before a
    // reference to them is made.
    let (t, piece) = unsafe {
        std::ptr::write_bytes(at, 0, len);
        (
            &mut *(user as *mut Transfer<&mut dyn Read>),
            std::slice::from_raw_parts_mut(at, len),
        )
    };
    t.piece(|from| from.read_exact(piece))
}

impl Session {
    /// Writes the decoder's state to `to`, in pieces of 1 MiB at most. Only
    /// between two files, after the last one decoded without an error.
    pub(super) fn save_state(&mut self, to: &mut dyn Write) -> Result<()> {
        let mut t = Transfer {
            with: to,
            error: None,
        };
        let user = std::ptr::addr_of_mut!(t) as native::LPARAM;
        // SAFETY: the handle is open, and `t` outlives the call.
        let status = unsafe { native::RARSaveState(self.handle, write_piece, user) };
        t.outcome(status).context("saving the RAR decoder")
    }

    /// Restores a decoder that has decoded nothing yet from the `len` bytes
    /// of a saved one. They are not trusted: what does not describe a decoder
    /// UnRAR could have saved, or one with a window over `max_window`, is
    /// refused. After an error the session must not decode.
    pub(super) fn load_state(
        &mut self,
        len: u64,
        max_window: u64,
        from: &mut dyn Read,
    ) -> Result<()> {
        let mut t = Transfer {
            with: from,
            error: None,
        };
        let user = std::ptr::addr_of_mut!(t) as native::LPARAM;
        // SAFETY: as in `save_state`.
        let status =
            unsafe { native::RARLoadState(self.handle, len, max_window, read_piece, user) };
        t.outcome(status).context("restoring the RAR decoder")
    }

    /// Makes the header at `offset` of the open volume the next one read.
    /// What lies before it may be a hole.
    pub(super) fn seek_header(&mut self, offset: u64) -> Result<()> {
        let offset = i64::try_from(offset).context("an offset in a RAR volume")?;
        // SAFETY: the handle is open.
        match unsafe { native::RARSeekHeader(self.handle, offset) } {
            native::ERAR_SUCCESS => Ok(()),
            s => Err(failure(s, false)).context("moving to a header in a RAR volume"),
        }
    }

    /// Decodes the file whose header was read last: its bytes, and UnRAR's
    /// status.
    fn decode_all(&mut self) -> (Vec<u8>, i32) {
        let (tx, rx) = sync_channel(16);
        thread::scope(|s| {
            let bytes = s.spawn(move || {
                let mut all = Vec::new();
                while let Ok(Msg::Data(d)) = rx.recv() {
                    all.extend_from_slice(&d);
                }
                all
            });
            let data = |to| *self.shared.data.lock().unwrap_or_else(|e| e.into_inner()) = to;
            data(Some(tx));
            // SAFETY: the handle is open.
            let status = unsafe {
                native::RARProcessFileW(
                    self.handle,
                    native::RAR_TEST,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            data(None);
            (bytes.join().expect("collecting a file's bytes"), status)
        })
    }
}

/// The largest window the fuzz target loads.
const FUZZ_WINDOW: u64 = 1 << 20;
/// What each file of the fuzz target's archive says it decodes to.
const FUZZ_OUTPUT: u64 = 256 * 1024;

/// What the `rar_restore` fuzz target drives: a 4-byte little-endian length,
/// a snapshot of that length, then the packed data of a file. The snapshot
/// is loaded in front of a solid archive, written to `path`, whose two files
/// both hold that data. Loading may refuse and decoding may fail. If the
/// first file decodes, the decoder's own snapshot must load, save again to
/// the same bytes, and decode the second file as the decoder that went on.
///
/// A window is 256 KiB at least, more than an input may hold, so the bytes
/// of it the input leaves out repeat those it has.
///
/// Data in which a later block has no Huffman tables is passed over
/// ([`later_block_without_tables`]).
///
/// Not an API: a broken invariant panics so the fuzzer sees it. The answer
/// is whether the input got as far as comparing two decoders.
#[doc(hidden)]
pub fn fuzz_restore(path: &Path, data: &[u8]) -> bool {
    let Some((len, rest)) = data.split_first_chunk::<4>() else {
        return false;
    };
    let Some((snapshot, packed)) = usize::try_from(u32::from_le_bytes(*len))
        .ok()
        .and_then(|n| rest.split_at_checked(n))
    else {
        return false;
    };
    if later_block_without_tables(packed) {
        return false;
    }
    let snapshot = whole_window(snapshot);
    let (archive, second) = solid_pair(packed, 0);
    std::fs::write(path, archive).expect("writing the fuzz archive");
    let storage = Arc::new(Storage::open(path, false).expect("opening the fuzz archive"));
    let open = || {
        Session::open(&storage, 0, native::RAR_OM_EXTRACT, None, 0, None)
            .expect("UnRAR opens the fuzz archive")
    };
    let load = |s: &mut Session, b: &[u8]| s.load_state(b.len() as u64, FUZZ_WINDOW, &mut &b[..]);

    let mut again = Vec::new();
    let went_on = {
        let mut s = open();
        assert_eq!(s.read_header(), native::ERAR_SUCCESS, "the first header");
        if load(&mut s, &snapshot).is_err() {
            return false;
        }
        // A decoder that failed is refused, and so is one that stopped in a
        // place no whole file ends at.
        if s.decode_all().1 != native::ERAR_SUCCESS || s.save_state(&mut again).is_err() {
            return false;
        }
        assert_eq!(s.read_header(), native::ERAR_SUCCESS, "the second header");
        s.decode_all()
    };
    let mut s = open();
    s.seek_header(second).expect("going to the second header");
    assert_eq!(s.read_header(), native::ERAR_SUCCESS, "the second header");
    load(&mut s, &again).expect("a snapshot just saved loads");
    let mut third = Vec::new();
    s.save_state(&mut third)
        .expect("a decoder just restored saves");
    assert!(third == again, "a snapshot changed when loaded and saved");
    assert!(
        s.decode_all() == went_on,
        "a restored decoder decoded something else"
    );
    true
}

/// Whether a block of `packed` after the first has no Huffman tables of its
/// own. UnRAR's threads decode such a block with the tables their slot last
/// held, from another file perhaps, and not with the ones of the block
/// before. A snapshot does not hold the slots, so two decoders may differ
/// there. In none of the archives RAR made for the tests does it leave the
/// tables out of a block other than a file's first, and that one gets the
/// decoder's own (`docs/design/solid-rar.md`, section 1).
fn later_block_without_tables(packed: &[u8]) -> bool {
    // UnRAR reads zeros past the end of the data.
    let byte = |at: usize| packed.get(at).copied().unwrap_or(0);
    let mut at = 0;
    while at < packed.len() {
        let flags = byte(at);
        let sizes = usize::from(flags >> 3 & 3) + 1;
        let size = (0..sizes).map(|i| byte(at + 2 + i));
        let check = size.clone().fold(0x5a ^ flags, |c, b| c ^ b);
        if sizes == 4 || check != byte(at + 1) {
            return false; // UnRAR stops here.
        }
        if at > 0 && flags & 0x80 == 0 {
            return true;
        }
        if flags & 0x40 != 0 {
            return false; // The file's last block.
        }
        let size = size.rev().fold(0, |n, b| n << 8 | usize::from(b));
        at += 2 + sizes + size;
    }
    false
}

/// `snapshot` with its window made as long as its header says, up to
/// [`FUZZ_WINDOW`].
fn whole_window(snapshot: &[u8]) -> Vec<u8> {
    let mut whole = snapshot.to_vec();
    let Some((head, window)) = snapshot.split_at_checked(FIXED) else {
        return whole;
    };
    let held = u64::from_le_bytes(head[HELD_AT..HELD_AT + 8].try_into().expect("8 bytes"));
    if held <= FUZZ_WINDOW && held > window.len() as u64 {
        let fill: &[u8] = if window.is_empty() { &[0] } else { window };
        whole.truncate(FIXED);
        whole.extend(fill.iter().cycle().take(held as usize));
    }
    whole
}

/// A solid RAR 5 archive of two files that both have the packed data
/// `packed`, with a 256 KiB dictionary and no checksum, by the algorithm
/// `version`: 0 is RAR 5's, 1 is RAR 7's. This only puts headers around
/// bytes it is given. Also where the second file's header is.
fn solid_pair(packed: &[u8], version: u64) -> (Vec<u8>, u64) {
    let vint = |to: &mut Vec<u8>, mut n: u64| {
        while n > 0x7f {
            to.push(n as u8 | 0x80);
            n >>= 7;
        }
        to.push(n as u8);
    };
    let header = |to: &mut Vec<u8>, fields: &[u64], name: &[u8]| {
        let mut body = Vec::new();
        for &f in fields {
            vint(&mut body, f);
        }
        body.extend_from_slice(name);
        let mut sized = Vec::new();
        vint(&mut sized, body.len() as u64);
        sized.extend(body);
        to.extend(crc32fast::hash(&sized).to_le_bytes());
        to.extend(sized);
    };
    let mut out = super::SIG5.to_vec();
    // The main header, with the solid flag.
    header(&mut out, &[1, 0, 4], b"");
    let mut second = 0;
    for name in [b"a", b"b"] {
        second = out.len() as u64;
        // Solid, method 3, a dictionary of 128 KiB << 1.
        let compression = version | 1 << 6 | 3 << 7 | 1 << 10;
        let len = packed.len() as u64;
        // Type, flags (data follows), its size; then file flags, the size
        // decoded, attributes, the compression, Unix, and the name.
        let fields = [2, 2, len, 0, FUZZ_OUTPUT, 0o644, compression, 1, 1];
        header(&mut out, &fields, name);
        out.extend_from_slice(packed);
    }
    header(&mut out, &[5, 0, 0], b"");
    (out, second)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::ops::Range;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::super::{File, Parsed, files, parse_volume};
    use super::*;

    /// Large enough for the fixtures' 256 KiB dictionary.
    const MAX_WINDOW: u64 = 1 << 20;

    const PASSWORD: Option<&str> = Some("secret");

    /// Where the window's size is in a snapshot.
    const WINDOW_AT: usize = 8;
    /// Where the four last distances are, 8 bytes each.
    const DISTANCES_AT: usize = 32;
    /// Where the last match length is, right behind them.
    const LENGTH_AT: usize = 64;

    /// What a freed range reads as.
    type Fill = fn(&mut [u8]);

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../cli/tests/fixtures/rar")
    }

    /// One fixture set, its headers read by HatchZip, and what a straight
    /// decode gives.
    struct Set {
        volumes: Vec<(String, Vec<u8>)>,
        password: Option<&'static str>,
        files: Vec<File>,
        /// For each volume, where it starts in the joined archive and its
        /// first file header in the volume: the headers before that are kept.
        starts: Vec<(u64, usize)>,
        /// The decoder's state in front of each file.
        snapshots: Vec<Vec<u8>>,
        output: Vec<Vec<u8>>,
    }

    fn first_volume(dir: &Path) -> PathBuf {
        [dir.join("set.rar"), dir.join("set.part1.rar")]
            .into_iter()
            .find(|p| p.exists())
            .expect("a first volume")
    }

    fn storage(dir: &Path) -> Arc<Storage> {
        Arc::new(Storage::open(&first_volume(dir), false).unwrap())
    }

    impl Set {
        fn read(name: &str, password: Option<&'static str>) -> Self {
            let dir = fixtures().join(name);
            let storage = storage(&dir);
            let mut reader = storage.reader(None);
            let mut parsed = Parsed::default();
            for (v, part) in storage.parts().iter().enumerate() {
                parse_volume(&mut reader, v, part, part.len, password, &mut parsed).unwrap();
            }
            let starts = storage.parts().iter().enumerate().map(|(v, part)| {
                let first = parsed.headers.iter().find(|h| h.volume == v).unwrap();
                (part.start, (first.start - part.start) as usize)
            });
            let volumes = storage.parts().iter().map(|p| {
                let name = p.path.file_name().unwrap().to_str().unwrap().to_string();
                (name, fs::read(&p.path).unwrap())
            });
            let mut set = Self {
                volumes: volumes.collect(),
                password,
                files: files(&parsed.headers, false).unwrap(),
                starts: starts.collect(),
                snapshots: Vec::new(),
                output: Vec::new(),
            };
            let mut s =
                Session::open(&storage, 0, native::RAR_OM_EXTRACT, password, 0, None).unwrap();
            for i in 0..set.files.len() {
                set.snapshots.push(saved(&mut s));
                let bytes = set.decode(&mut s, i);
                set.output.push(bytes);
            }
            set
        }

        /// Decodes file `i`, whose checksum UnRAR compares.
        fn decode(&self, s: &mut Session, i: usize) -> Vec<u8> {
            s.seek(i, &self.files).unwrap();
            let (bytes, status) = s.decode_all();
            s.next += 1;
            assert_eq!(status, native::ERAR_SUCCESS, "{}", self.files[i].name);
            bytes
        }

        /// The volume file `i` starts in, and where in it.
        fn place(&self, i: usize) -> (usize, usize) {
            let f = &self.files[i];
            (f.first, (f.start - self.starts[f.first].0) as usize)
        }

        /// The set as a run that freed everything before file `i` leaves it:
        /// each volume with its own first headers, and `fill` over the rest.
        fn freed(&self, i: usize, fill: impl Fn(&mut [u8])) -> TempDir {
            let dir = TempDir::new().unwrap();
            let (volume, at) = self.place(i);
            for (v, (name, bytes)) in self.volumes.iter().enumerate() {
                let mut bytes = bytes.clone();
                let gone: Range<usize> = match v.cmp(&volume) {
                    std::cmp::Ordering::Less => self.starts[v].1..bytes.len(),
                    std::cmp::Ordering::Equal => self.starts[v].1..at,
                    std::cmp::Ordering::Greater => 0..0,
                };
                fill(&mut bytes[gone]);
                fs::write(dir.path().join(name), bytes).unwrap();
            }
            dir
        }

        /// A decoder in front of file `i` of the set in `dir`.
        fn at(&self, dir: &Path, i: usize) -> Session {
            let (volume, offset) = self.place(i);
            let storage = storage(dir);
            let mode = native::RAR_OM_EXTRACT;
            let mut s = Session::open(&storage, volume, mode, self.password, i, None).unwrap();
            s.seek_header(offset as u64).unwrap();
            s
        }
    }

    /// The set in `dir`, open at its first volume.
    fn whole(dir: &Path) -> Session {
        Session::open(&storage(dir), 0, native::RAR_OM_EXTRACT, None, 0, None).unwrap()
    }

    fn saved(s: &mut Session) -> Vec<u8> {
        let mut b = Vec::new();
        s.save_state(&mut b).unwrap();
        b
    }

    fn load(s: &mut Session, b: &[u8]) -> Result<()> {
        s.load_state(b.len() as u64, MAX_WINDOW, &mut &b[..])
    }

    fn number(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    /// At every file of every set: with everything before the file gone, a
    /// fresh decoder with the snapshot gives the rest of the archive byte
    /// for byte, and the same snapshots on the way. A freed range reads as
    /// zeros, or after a power cut as what it held, so what is there must
    /// make no difference, nor must anything else.
    #[test]
    fn a_decoder_restored_at_any_file_decodes_the_rest() {
        for (name, password) in [
            ("rar5-solid", None),
            ("rar5-solid-one", None),
            ("rar5-solid-set", None),
            ("rar5-solid-pw", PASSWORD),
            ("rar5-solid-hp", PASSWORD),
            ("rar5-solid-repeats", None),
        ] {
            let set = Set::read(name, password);
            let fills: [(&str, Fill); 3] = [
                ("zeros", |b| b.fill(0)),
                ("the old bytes", |_| {}),
                ("other bytes", |b| {
                    for (i, x) in b.iter_mut().enumerate() {
                        *x = x.wrapping_mul(31) ^ i as u8;
                    }
                }),
            ];
            for i in 0..set.files.len() {
                for (what, fill) in fills {
                    let dir = set.freed(i, fill);
                    let mut s = set.at(dir.path(), i);
                    s.seek(i, &set.files).unwrap();
                    load(&mut s, &set.snapshots[i]).unwrap();
                    for j in i..set.files.len() {
                        let label = format!("{name} from file {i} after {what}, file {j}");
                        assert!(saved(&mut s) == set.snapshots[j], "{label}: snapshot");
                        let (bytes, status) = {
                            if j > i {
                                s.seek(j, &set.files).unwrap();
                            }
                            s.decode_all()
                        };
                        s.next = j + 1;
                        assert_eq!(status, native::ERAR_SUCCESS, "{label}");
                        assert!(bytes == set.output[j], "{label}: bytes");
                    }
                }
            }
        }
    }

    /// The sets cover what they are there for: files that decode only with
    /// the decoder's state, windows partly filled and wrapped, and files
    /// starting in every volume.
    #[test]
    fn the_sets_need_the_snapshot() {
        let set = Set::read("rar5-solid-set", None);
        let mut lost = 0;
        for i in 1..set.files.len() {
            let dir = set.freed(i, |b| b.fill(0));
            let mut s = set.at(dir.path(), i);
            let same = (i..set.files.len()).all(|j| {
                s.seek(j, &set.files).unwrap();
                s.next = j + 1;
                s.decode_all() == (set.output[j].clone(), native::ERAR_SUCCESS)
            });
            lost += usize::from(!same);
        }
        assert!(lost >= 14, "only {lost} files need what came before them");

        let window = 256 * 1024;
        let held: Vec<u64> = set
            .snapshots
            .iter()
            .skip(1)
            .map(|b| number(b, HELD_AT))
            .collect();
        assert!(
            held.iter().filter(|&&h| h == window).count() >= 8,
            "{held:?}"
        );
        assert!(
            held.iter().filter(|&&h| h < window).count() >= 4,
            "{held:?}"
        );
        for b in &set.snapshots[1..] {
            assert_eq!(number(b, WINDOW_AT), window);
            assert_eq!(b.len() as u64, FIXED as u64 + number(b, HELD_AT));
        }
        let volumes: HashSet<usize> = set.files.iter().map(|f| f.first).collect();
        assert_eq!(volumes.len(), set.volumes.len(), "{volumes:?}");
        assert!(volumes.len() >= 3);
    }

    /// Comparing snapshots cannot show that the distances and the length were
    /// saved right, since `RARSaveState` wrote both, and no file RAR made
    /// for the tests uses those of the file before it, not even in
    /// `rar5-solid-repeats`, which was made for that. But its tables have the
    /// codes for them, so random bits use them: they are decoded once by the
    /// decoder that went on and once by a restored one, and with any one of
    /// the five changed some come out different.
    #[test]
    fn the_saved_distances_and_length_are_those_the_decoder_had() {
        let set = Set::read("rar5-solid-repeats", None);
        // Behind the files that repeat one match, and those that repeat four.
        let starts = ["game/length4.dat", "game/turns4.dat"].map(|name| {
            let i = set.files.iter().position(|f| f.name == name).unwrap();
            &set.snapshots[i + 1]
        });
        let tmp = TempDir::new().unwrap();
        let mut needed = [0; 5];
        for (seed, start) in (1..=100).zip(starts.iter().cycle()) {
            let (archive, second) = solid_pair(&random_block(seed), 0);
            fs::write(tmp.path().join("set.rar"), archive).unwrap();
            let (between, went_on) = {
                let mut s = whole(tmp.path());
                assert_eq!(s.read_header(), native::ERAR_SUCCESS);
                load(&mut s, start).unwrap();
                assert_eq!(s.decode_all().1, native::ERAR_SUCCESS, "seed {seed}");
                let between = saved(&mut s);
                assert_eq!(s.read_header(), native::ERAR_SUCCESS);
                (between, s.decode_all())
            };
            let restored = |b: &[u8]| {
                let mut s = whole(tmp.path());
                s.seek_header(second).unwrap();
                assert_eq!(s.read_header(), native::ERAR_SUCCESS);
                load(&mut s, b).unwrap();
                s.decode_all()
            };
            assert!(restored(&between) == went_on, "seed {seed}");
            for (i, needed) in needed.iter_mut().enumerate() {
                let mut wrong = between.clone();
                wrong[DISTANCES_AT + 8 * i] ^= 2;
                *needed += usize::from(restored(&wrong) != went_on);
            }
        }
        assert!(needed.iter().all(|&n| n >= 3), "{needed:?}");
    }

    /// Everything the loader checks, each broken on its own.
    #[test]
    fn a_damaged_snapshot_is_refused() {
        let set = Set::read("rar5-solid-one", None);
        let dir = fixtures().join("rar5-solid-one");
        let refused = |what: &str, b: &[u8], max: u64| {
            let mut s = whole(&dir);
            let e = s
                .load_state(b.len() as u64, max, &mut &b[..])
                .expect_err(what);
            format!("{e:#}")
        };
        let window = 256 * 1024u64;
        let partial = set
            .snapshots
            .iter()
            .find(|b| b.len() > FIXED && number(b, HELD_AT) < window);
        let partial = partial.unwrap().clone();
        let full = set.snapshots.last().unwrap().clone();
        assert_eq!(number(&full, HELD_AT), window);

        let with = |b: &[u8], at: usize, bytes: &[u8]| {
            let mut b = b.to_vec();
            b[at..at + bytes.len()].copy_from_slice(bytes);
            b
        };
        let n = |v: u64| v.to_le_bytes();
        let position = number(&partial, 16);
        let odd = with(&full, WINDOW_AT, &n(window - 1));
        let longer = [&partial[..], &[0]].concat();
        for (what, b) in [
            ("nothing", Vec::new()),
            ("half a head", full[..12].to_vec()),
            ("no numbers", full[..100].to_vec()),
            ("another format", with(&full, 7, b"2")),
            ("a window under UnRAR's smallest", odd),
            (
                "a position at the window's end",
                with(&full, 16, &n(window)),
            ),
            ("a position far outside", with(&full, 16, &n(u64::MAX))),
            (
                "a position past what is held",
                with(&partial, 16, &n(position + 1)),
            ),
            (
                "more held than the window",
                with(&full, HELD_AT, &n(window + 1)),
            ),
            (
                "less held than follows",
                with(&partial, HELD_AT, &n(position - 1)),
            ),
            (
                "a match too long",
                with(&full, 64, &0x1005u32.to_le_bytes()),
            ),
            (
                "the longest match length",
                with(&full, 64, &u32::MAX.to_le_bytes()),
            ),
            ("a first distance of 0", with(&full, DISTANCES_AT, &n(0))),
            ("a last distance of 0", with(&full, LENGTH_AT - 8, &n(0))),
            ("tables neither there nor not", with(&full, 68, &[2])),
            ("lengths without tables", with(&full, 68, &[0])),
            ("a literal's code of 16 bits", with(&full, 69, &[16])),
            (
                "a repeated distance's code of 255 bits",
                with(&full, FIXED - 1, &[255]),
            ),
            ("a byte less", full[..full.len() - 1].to_vec()),
            ("a byte more", longer),
            (
                "an empty window and more",
                [b"HZRAR5S1".to_vec(), vec![0; 9]].concat(),
            ),
        ] {
            refused(what, &b, MAX_WINDOW);
        }
        // Refused by its size alone, which is all UnRAR has read by then.
        let huge = with(&full, WINDOW_AT, &n(1 << 60))[..16].to_vec();
        assert!(refused("a huge window", &huge, 1 << 30).contains("dictionary"));
        assert!(refused("over the limit", &full, window - 1).contains("dictionary"));

        // Cut short behind the length the caller gave.
        let mut s = whole(&dir);
        let e = s
            .load_state(full.len() as u64, MAX_WINDOW, &mut &full[..full.len() / 2])
            .unwrap_err();
        assert_eq!(
            e.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof),
            "{e:#}"
        );
    }

    /// A failed write stops the save and is what the caller gets.
    #[test]
    fn a_failed_write_is_reported() {
        struct Full(usize);
        impl Write for Full {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                match self.0.checked_sub(b.len()) {
                    Some(left) => self.0 = left,
                    None => return Err(io::ErrorKind::StorageFull.into()),
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let set = Set::read("rar5-solid-one", None);
        let dir = fixtures().join("rar5-solid-one");
        let mut s = whole(&dir);
        load(&mut s, set.snapshots.last().unwrap()).unwrap();
        let e = s.save_state(&mut Full(1000)).unwrap_err();
        assert_eq!(
            e.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::StorageFull),
            "{e:#}"
        );
    }

    /// RAR 4 decodes with other state, and a RAR 7 file's window has no
    /// test behind it once it wraps. Neither is saved nor restored.
    #[test]
    fn rar4_and_rar7_are_refused() {
        let unknown = "a format UnRAR does not know";
        let rar5 = Set::read("rar5-solid", None);
        let dir = fixtures().join("rar4-solid");
        let mut s = whole(&dir);
        let e = s.save_state(&mut io::sink()).unwrap_err();
        assert!(format!("{e:#}").contains(unknown), "{e:#}");
        let e = load(&mut s, rar5.snapshots.last().unwrap()).unwrap_err();
        assert!(format!("{e:#}").contains(unknown), "{e:#}");
        drop(s);

        // Nothing decodes to anything sensible here, and need not: the
        // decoder has run as RAR 7's, which is what is refused.
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("set.rar"),
            solid_pair(&random_block(7), 1).0,
        )
        .unwrap();
        let mut s = whole(tmp.path());
        assert_eq!(s.read_header(), native::ERAR_SUCCESS);
        assert_eq!({ s.header.unp_ver }, 70);
        assert_eq!(s.decode_all().1, native::ERAR_SUCCESS);
        let e = s.save_state(&mut io::sink()).unwrap_err();
        assert!(format!("{e:#}").contains(unknown), "{e:#}");
    }

    /// One last block of random bits with no tables of its own, so it is
    /// decoded with those the decoder has.
    fn random_block(seed: u32) -> Vec<u8> {
        let mut x = seed;
        let bits: Vec<u8> = (0..3000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        // The last block, three bytes of size, whole bytes.
        let flags = 0x40 | 0x10 | 7;
        let size = &(bits.len() as u32).to_le_bytes()[..3];
        let check = size.iter().fold(0x5a ^ flags, |c, b| c ^ b);
        [&[flags, check], size, &bits].concat()
    }

    /// Inputs for the fuzz target: snapshots from `rar5-solid-one` in front
    /// of the data of the file each belongs to, and of random bits. The
    /// windows are cut to 4 KiB, which the target makes whole again.
    fn seeds() -> Vec<(&'static str, Vec<u8>)> {
        let set = Set::read("rar5-solid-one", None);
        let seed = |file: &str, packed: Option<Vec<u8>>| {
            let i = set.files.iter().position(|f| f.name == file).unwrap();
            let snapshot = &set.snapshots[i];
            let snapshot = &snapshot[..snapshot.len().min(FIXED + 4096)];
            let (at, len) = set.files[i].pieces[0];
            let archive = &set.volumes[0].1;
            let packed = packed.unwrap_or(archive[at as usize..(at + len) as usize].to_vec());
            [&(snapshot.len() as u32).to_le_bytes(), snapshot, &packed].concat()
        };
        vec![
            ("sound", seed("game/sound.wav", None)),
            ("partial", seed("game/world/03.dat", None)),
            ("wrapped", seed("game/world/13.dat", None)),
            ("random", seed("game/world/13.dat", Some(random_block(7)))),
        ]
    }

    /// The fuzz target's invariants hold on what real archives hold, so a
    /// panic there is the input's doing, never the target's.
    #[test]
    fn the_fuzz_entry_accepts_real_snapshots() {
        let tmp = TempDir::new().unwrap();
        for (name, input) in seeds() {
            assert!(input.len() <= 16 * 1024, "{name}: {}", input.len());
            let compared = fuzz_restore(&tmp.path().join("a.rar"), &input);
            assert!(compared, "{name} was refused");
        }
    }

    /// The fuzz target passes over a later block without tables, and over
    /// nothing else.
    #[test]
    fn a_later_block_without_tables_is_found() {
        let last = random_block(7);
        // The same block with another one after it. A flag counts in the
        // checksum too.
        let flags = |on: u8| {
            let mut b = last.clone();
            b[0] ^= on;
            b[1] ^= on;
            b
        };
        let (first, tables) = (flags(0x40), flags(0x80));
        assert!(!later_block_without_tables(&last));
        assert!(!later_block_without_tables(&[&last[..], &last].concat()));
        assert!(!later_block_without_tables(&[&first[..], &tables].concat()));
        assert!(!later_block_without_tables(&[&first[..], &[0; 9]].concat()));
        let two = [&first[..], &last].concat();
        assert!(later_block_without_tables(&two));
        let three = [&first[..], &flags(0xc0), &last].concat();
        assert!(later_block_without_tables(&three));

        let snapshot = Set::read("rar5-solid-one", None).snapshots.pop().unwrap();
        let input = [&(snapshot.len() as u32).to_le_bytes(), &snapshot[..], &two].concat();
        let tmp = TempDir::new().unwrap();
        assert!(!fuzz_restore(&tmp.path().join("a.rar"), &input));
    }

    #[test]
    #[ignore = "rewrites the fuzz target's seeds"]
    fn write_fuzz_seeds() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus/rar_restore");
        fs::create_dir_all(&dir).unwrap();
        for (name, input) in seeds() {
            fs::write(dir.join(name), input).unwrap();
        }
    }
}

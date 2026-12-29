//! A compressed file that holds one file instead of a tar: a disk image
//! `.img.xz`, an `.iso.zst`, a database dump. The whole decoded stream is
//! the data of one entry, named after the archive without its codec suffix,
//! and the xz and zstd walkers feed it exactly as they feed a tar: the same
//! blocks and frames, the same resume points, the same punching behind the
//! decoder. Only the parser on top differs.
//!
//! A resume point is always inside that one file, so it is journaled as a
//! [`TarAt::File`] at data offset 0, with the decoded offset as both the
//! tar position and the bytes written. The engine can leave holes in the
//! output, but the journal still counts the full length.

use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Result, anyhow, bail};

use super::accounted::Notes;
use super::targz::{BUF, Event, Feed, TarAt, TarStream};
use super::{Item, Kind};
use crate::folders;
use crate::journal::Resume;

/// The one file a raw stream extracts to.
#[derive(Clone, Debug)]
pub(super) struct Raw {
    /// A single name, extracted into the output folder.
    pub path: PathBuf,
    /// `None` while nothing has counted it yet: a fresh run of a container
    /// that does not record it (bzip2, gzip, zstd frames without a content
    /// size). The scan counts it as it decodes, every check verified, and
    /// [`counted`] sets it before anything is extracted.
    pub size: Option<u64>,
    /// The compressed file's own modification time, which gzip, bzip2, xz
    /// and zstd give the file they unpack. In place it would be lost with the
    /// archive. A resumed run takes it from its journal, since the archive's
    /// time changes with the first byte that is freed.
    pub mtime: Option<SystemTime>,
}

impl Raw {
    fn item(&self) -> Item {
        Item {
            path: self.path.clone(),
            size: self.size.unwrap_or(0),
            kind: Kind::File,
            mode: None,
            mtime: self.mtime,
        }
    }
}

/// What the file inside `primary` is called: its name without a split
/// set's number and without the first of `suffixes` it ends with, as `xz
/// -d` and `zstd -d` name it. A name without one of them, or one that
/// would leave nothing ordinary, gets `.out` added instead: the output must
/// never take the archive's own name, which extracting into the archive's
/// folder would otherwise replace.
pub(super) fn output_name(primary: &Path, suffixes: &[&str]) -> PathBuf {
    let file_name = primary
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut name = file_name.clone();
    if let Some((stem, digits)) = name.rsplit_once('.')
        && digits.len() >= 3
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        name = stem.to_string();
    }
    let lower = name.to_ascii_lowercase();
    let stripped = suffixes
        .iter()
        .find(|s| lower.ends_with(*s) && name.len() > s.len())
        .map(|s| name[..name.len() - s.len()].to_string());
    let usable = |s: &str| {
        !s.chars().all(|c| c == '.' || c == ' ')
            && super::safe_unix_path(s).as_deref() == Some(Path::new(s))
    };
    if let Some(stem) = stripped.filter(|s| usable(s)) {
        return PathBuf::from(stem);
    }
    let fallback = format!("{file_name}.out");
    if usable(&fallback) {
        PathBuf::from(fallback)
    } else {
        PathBuf::from("output")
    }
}

/// The formats' advice for damage names a pipe into `tar -x`, which fails
/// on a stream that is not a tar. For one file, the same tool's output goes
/// to a file of its own. Errors that give no such advice are left as they
/// are; the rest keep their message otherwise, and whether they are damage
/// and a stream that ends early.
pub(super) fn for_one_file(e: anyhow::Error) -> anyhow::Error {
    const TAR: &str = " ARCHIVE | tar -x` recovers the files before the damage";
    const ONE: &str = " ARCHIVE > NAME` recovers the data before the damage";
    let text = format!("{e:#}");
    if !text.contains(TAR) {
        return e;
    }
    let text = text.replace(TAR, ONE);
    let fixed = if super::reads_cut_short(&e) {
        anyhow::Error::new(super::CutShort(text))
    } else {
        anyhow::Error::msg(text)
    };
    if e.is::<super::Damaged>() {
        super::Damaged(fixed).into()
    } else {
        fixed
    }
}

/// Takes the size the scan counted into `raw`: the one item a raw stream
/// lists is its file, and the scan set the item's size to the bytes it
/// decoded. A size the container or the journal gave stays as it is; the
/// walk already refused a stream that disagreed with it.
pub(super) fn counted(raw: &mut Option<Raw>, items: &[Item]) -> Result<()> {
    let Some(raw) = raw.as_mut().filter(|r| r.size.is_none()) else {
        return Ok(());
    };
    let [item] = items else {
        bail!(
            "the scan of a compressed file listed {} entries",
            items.len()
        );
    };
    raw.size = Some(item.size);
    Ok(())
}

/// The file a resumed run continues, from its journal: the point has to be
/// inside a file at the start of the stream, with a name that is one plain
/// component. `size` is checked against it when the container still says
/// how long the output is.
pub(super) fn resumed(r: &Resume, size: Option<u64>) -> Result<Raw> {
    let inconsistent =
        || anyhow!("the journal's resume point is inconsistent; the archive will not be modified");
    let s = r.stream.as_ref().ok_or_else(inconsistent)?;
    let TarAt::File {
        path,
        size: journaled,
        mtime,
        mtime_nanos,
        data_start: 0,
        ..
    } = &s.at
    else {
        return Err(inconsistent());
    };
    // One plain name, which the archive's own name always gives, and one
    // the tar path's check takes as it is.
    let safe = super::safe_unix_path(&path.to_string_lossy()).as_ref() == Some(path);
    let mut parts = path.components();
    if !safe || !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
        return Err(inconsistent());
    }
    if s.tar_pos != r.written || r.written > *journaled || size.is_some_and(|s| s != *journaled) {
        return Err(inconsistent());
    }
    Ok(Raw {
        path: path.clone(),
        size: Some(*journaled),
        mtime: mtime.and_then(|secs| folders::from_epoch((secs, *mtime_nanos))),
    })
}

/// Where the walk is in the one file.
enum Phase {
    /// The entry is still to be announced; `done` of it an earlier run
    /// already wrote.
    Announce {
        done: u64,
    },
    Data,
    /// Every byte of the file was handed out; the stream must end here.
    Ended,
    Done,
}

/// The one-file parser a compressed stream feeds instead of a tar's.
pub(super) struct RawStream<F: Feed> {
    feed: F,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    item: Item,
    /// The file's size when it is known; `None` counts it, the scan's
    /// walk of a fresh run, and the file ends where the stream does.
    size: Option<u64>,
    /// Offset in the output of `buf[pos]`.
    out: u64,
    phase: Phase,
    /// The decoder can restart where `buf` ends.
    restartable: bool,
}

impl<F: Feed> RawStream<F> {
    /// `from` must belong to `feed`'s kind of stream and match `raw`
    /// ([`resumed`]); the caller checks both.
    pub(super) fn new(feed: F, raw: &Raw, from: Option<&Resume>) -> Self {
        let done = from.map_or(0, |r| r.written);
        Self {
            feed,
            buf: vec![0; BUF],
            pos: 0,
            len: 0,
            item: raw.item(),
            size: raw.size,
            out: done,
            phase: Phase::Announce { done },
            restartable: false,
        }
    }

    pub(super) fn next(&mut self, max: usize) -> Result<Event<'_>> {
        match self.phase {
            Phase::Announce { done } => {
                self.phase = Phase::Data;
                return Ok(Event::Entry {
                    item: self.item.clone(),
                    link: None,
                    done,
                });
            }
            Phase::Data => {}
            Phase::Ended => {
                // Frames or blocks with nothing in them may follow the
                // last byte, but no data may: the container said how long
                // the file is, and every byte is its.
                if self.feed.fill(&mut self.buf)? > 0 {
                    bail!(
                        "the compressed stream holds more than the {} bytes its file has; it is \
                         damaged",
                        self.item.size
                    );
                }
                self.phase = Phase::Done;
                return Ok(Event::End);
            }
            Phase::Done => return Ok(Event::End),
        }
        loop {
            if self.pos == self.len {
                if self.size == Some(self.out) {
                    self.phase = Phase::Ended;
                    return Ok(Event::FileEnd);
                }
                if std::mem::take(&mut self.restartable) {
                    return Ok(Event::Point);
                }
                let n = self.feed.fill(&mut self.buf)?;
                if n == 0 && self.size.is_none() {
                    // The feed verified every check up to the stream's
                    // end and refused anything after it, so this is the
                    // file's size.
                    self.item.size = self.out;
                    self.phase = Phase::Done;
                    return Ok(Event::FileEnd);
                }
                if n == 0 {
                    bail!(
                        "the compressed stream ends {} bytes before the end of its file; it \
                         is damaged",
                        self.item.size - self.out
                    );
                }
                self.pos = 0;
                self.len = n;
                self.restartable = self.feed.restartable();
            }
            let avail = (self.len - self.pos) as u64;
            if self.size.is_some_and(|size| avail > size - self.out) {
                bail!(
                    "the compressed stream holds more than the {} bytes its file has; it is \
                     damaged",
                    self.item.size
                );
            }
            let n = avail.min(max as u64) as usize;
            if n == 0 {
                continue;
            }
            self.pos += n;
            self.out += n as u64;
            return Ok(Event::Data(&self.buf[self.pos - n..self.pos]));
        }
    }

    pub(super) fn point(&self) -> Result<Resume> {
        // Only the scan walks a file still being counted, and it records
        // no points; a journal must never carry a size nothing counted.
        let size = self
            .size
            .ok_or_else(|| anyhow!("the compressed file's size is not known yet"))?;
        let mtime = self.item.mtime.map(folders::to_epoch);
        let at = TarAt::File {
            path: self.item.path.clone(),
            size,
            mode: None,
            mtime: mtime.map(|(secs, _)| secs),
            data_start: 0,
            mtime_nanos: mtime.map_or(0, |(_, nanos)| nanos),
        };
        self.feed.point(self.out, at, self.out)
    }

    pub(super) fn point_byte(&self) -> Option<u64> {
        self.feed.point_byte()
    }

    pub(super) fn keep_state(&mut self, keep: super::Keep<'_>) -> Result<bool> {
        self.feed.keep_state(keep)
    }

    pub(super) fn notes(&self) -> Notes {
        Notes {
            unlisted: self.feed.passed_over(),
            attributes: false,
        }
    }
}

/// What a walk parses its decoded stream as: a tar, or one file.
pub(super) enum Body<F: Feed> {
    Tar(TarStream<F>),
    Raw(RawStream<F>),
}

impl<F: Feed> Body<F> {
    pub(super) fn new(feed: F, raw: Option<&Raw>, from: Option<&Resume>) -> Result<Self> {
        Ok(match raw {
            Some(raw) => Body::Raw(RawStream::new(feed, raw, from)),
            None => Body::Tar(TarStream::new(feed, from)?),
        })
    }

    pub(super) fn next(&mut self, max: usize) -> Result<Event<'_>> {
        match self {
            Body::Tar(t) => t.next(max),
            Body::Raw(r) => r.next(max),
        }
    }

    /// See [`super::SolidWalker::limit`]. One file hands every byte it
    /// decodes out as data, which the scan counts itself.
    pub(super) fn limit(&mut self, budget: super::storage::Budget) {
        if let Body::Tar(t) = self {
            t.limit(budget);
        }
    }

    pub(super) fn point(&self) -> Result<Resume> {
        match self {
            Body::Tar(t) => t.point(),
            Body::Raw(r) => r.point(),
        }
    }

    pub(super) fn point_byte(&self) -> Option<u64> {
        match self {
            Body::Tar(t) => t.point_byte(),
            Body::Raw(r) => r.point_byte(),
        }
    }

    /// See [`super::SolidWalker::keep_state`].
    pub(super) fn keep_state(&mut self, keep: super::Keep<'_>) -> Result<bool> {
        match self {
            Body::Tar(t) => t.keep_state(keep),
            Body::Raw(r) => r.keep_state(keep),
        }
    }

    /// See [`super::SolidWalker::notes`].
    pub(super) fn notes(&self) -> Notes {
        match self {
            Body::Tar(t) => t.notes(),
            Body::Raw(r) => r.notes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_named_after_the_archive_without_its_codec() {
        let name = |n: &str| output_name(Path::new(n), &[".xz"]);
        assert_eq!(name("game.img.xz"), Path::new("game.img"));
        assert_eq!(name("Game.IMG.XZ"), Path::new("Game.IMG"));
        assert_eq!(name("game.img.xz.001"), Path::new("game.img"));
        assert_eq!(name("dl/dump.sql.xz"), Path::new("dump.sql"));
        assert_eq!(name("data.bin"), Path::new("data.bin.out"));
        assert_eq!(name(".xz"), Path::new(".xz.out"));
        assert_eq!(name("...xz"), Path::new("...xz.out"));
        #[cfg(unix)]
        {
            assert_eq!(name("c:.xz"), Path::new("c:.xz.out"));
            assert_eq!(name(r"a\..\b.xz"), Path::new("output"));
        }
        let zst = |n: &str| output_name(Path::new(n), &[".zst", ".zstd"]);
        assert_eq!(zst("disk.iso.zst"), Path::new("disk.iso"));
        assert_eq!(zst("disk.iso.zstd"), Path::new("disk.iso"));
    }

    #[test]
    fn the_advice_for_one_file_keeps_what_the_error_is() {
        use anyhow::Context;

        let tar = "the compressed data ends early. From a copy, `gzip -dc ARCHIVE | tar -x` \
                   recovers the files before the damage";
        let cut = anyhow::Error::new(crate::archive::CutShort(tar.into()));
        let e = for_one_file(
            Err::<(), _>(anyhow::Error::new(crate::archive::Damaged(cut)))
                .context("checking a.gz")
                .unwrap_err(),
        );
        let text = format!("{e:#}");
        assert!(text.starts_with("checking a.gz: "), "{text}");
        assert!(
            text.contains("`gzip -dc ARCHIVE > NAME` recovers the data before the damage"),
            "{text}"
        );
        assert!(!text.contains("tar -x"), "{text}");
        assert!(e.is::<crate::archive::Damaged>(), "{text}");
        assert!(crate::archive::reads_cut_short(&e), "{text}");

        let other = for_one_file(anyhow::anyhow!("no such file"));
        assert_eq!(format!("{other:#}"), "no such file");
        assert!(!other.is::<crate::archive::Damaged>());
    }
}

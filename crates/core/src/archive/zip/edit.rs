//! Single-volume ZIP editing. Keep the original open and locked until the
//! replacement has passed both the raw record checks and a full decode.

use super::{
    Part, SplitIndex, descriptor_len, open_archive, parse_split, record_values, safe_path, u16_at,
    u32_at, u64_at,
};
use crate::{
    engine, fsutil,
    journal::Paths,
    pack::{self, writer},
    platform,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

// The verification reader sees exactly the bytes to publish, excluding
// the ownership token and any unused space before it.
struct ZipBytes<'a> {
    file: &'a File,
    len: u64,
    pos: u64,
}

impl Read for ZipBytes<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.len.saturating_sub(self.pos).min(buf.len() as u64) as usize;
        if n != 0 {
            platform::read_exact_at(self.file, &mut buf[..n], self.pos)?;
            self.pos += n as u64;
        }
        Ok(n)
    }
}

impl Seek for ZipBytes<'_> {
    fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
        self.pos = match seek {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(n) => self.pos.checked_add_signed(n),
            SeekFrom::End(n) => self.len.checked_add_signed(n),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

struct Entry {
    name: String,
    local: Vec<u8>,
    central: Vec<u8>,
    data: u64,
    len: u64,
}

struct Index {
    entries: Vec<Entry>,
    comment: Vec<u8>,
    zip64: bool,
}

fn read_at(mut file: &File, pos: u64, len: usize) -> Result<Vec<u8>> {
    file.seek(SeekFrom::Start(pos))?;
    let mut bytes = vec![0; len];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn short(bytes: &[u8], at: usize) -> usize {
    usize::from(u16_at(bytes, at).expect("fixed header already checked"))
}

fn extra(header: &[u8], fixed: usize, names: usize) -> &[u8] {
    let start = fixed + short(header, names);
    &header[start..start + short(header, names + 2)]
}

fn field(mut bytes: &[u8], tag: u16) -> Result<Option<&[u8]>> {
    let mut found = None;
    while !bytes.is_empty() {
        let len = usize::from(u16_at(bytes, 2).context("short ZIP extra field")?);
        let body = bytes.get(4..4 + len).context("truncated ZIP extra field")?;
        if short(bytes, 0) == usize::from(tag) {
            ensure!(found.replace(body).is_none(), "duplicate ZIP extra field");
        }
        bytes = &bytes[4 + len..];
    }
    Ok(found)
}

impl Index {
    fn read(file: &File, path: &Path, len: u64) -> Result<Self> {
        let part = Part {
            path: path.to_owned(),
            start: 0,
            len,
        };
        let SplitIndex {
            cd_start,
            records,
            entries,
            comment,
            zip64,
        } = parse_split(&mut |pos, len| read_at(file, pos, len), 0, &[part]).context(
            "edit requires a complete single-volume ZIP, without split or spanned parts",
        )?;
        let mut spans = Vec::new();
        let mut items = Vec::new();
        for (offset, range) in entries {
            let central = records[range].to_vec();
            let values = record_values(&central).context("invalid ZIP64 record")?;
            let name = std::str::from_utf8(&central[46..46 + short(&central, 28)])
                .context("edit requires UTF-8 entry names")?
                .to_owned();
            let mut local = read_at(file, offset, 30)?;
            ensure!(
                local.starts_with(b"PK\x03\x04") && local[6..10] == central[8..12],
                "invalid local header for {name:?}"
            );
            let n = short(&local, 26);
            let rest = read_at(file, offset + 30, n + short(&local, 28))?;
            ensure!(
                &rest[..n] == name.as_bytes(),
                "local and central names differ for {name:?}"
            );
            local.extend(rest);
            let le = extra(&local, 30, 26);
            let ce = extra(&central, 46, 28);
            ensure!(
                field(le, 0x9901)? == field(ce, 0x9901)?,
                "inconsistent AES headers for {name:?}"
            );
            for fields in [le, ce] {
                if let Some(unicode) = field(fields, 0x7075)? {
                    ensure!(
                        unicode.get(5..) == Some(name.as_bytes()),
                        "conflicting Unicode path for {name:?}"
                    );
                }
            }
            let data = offset + local.len() as u64;
            let mut end = data
                .checked_add(values.compressed)
                .context("ZIP size overflow")?;
            ensure!(
                end <= cd_start,
                "{name:?} extends into the central directory"
            );
            if short(&local, 6) & 8 != 0 {
                let after = read_at(file, end, (cd_start - end).min(24) as usize)?;
                let len = descriptor_len(
                    &after,
                    u32_at(&central, 16).unwrap(),
                    values.compressed,
                    values.uncompressed,
                );
                ensure!(len > 0, "invalid data descriptor for {name:?}");
                end += len;
            } else {
                ensure!(
                    local[14..18] == central[16..20],
                    "inconsistent CRC for {name:?}"
                );
                let wide = field(le, 1)?.unwrap_or_default();
                let mut cursor = 0;
                for (at, expected) in [(22, values.uncompressed), (18, values.compressed)] {
                    let size = match u32_at(&local, at).unwrap() {
                        u32::MAX => {
                            cursor += 8;
                            u64_at(wide, cursor - 8).context("missing local ZIP64 size")?
                        }
                        size => u64::from(size),
                    };
                    ensure!(size == expected, "inconsistent size for {name:?}");
                }
            }
            spans.push((offset, end));
            items.push(Entry {
                name,
                local,
                central,
                data,
                len: end - data,
            });
        }
        spans.sort_unstable();
        let mut next = 0;
        for (start, end) in spans {
            ensure!(
                start == next,
                "cannot verify overlapping entries, gaps, prefixes or split markers"
            );
            next = end;
        }
        ensure!(
            next == cd_start,
            "unaccounted bytes before the central directory"
        );
        check_names(items.iter().map(|e| e.name.as_str()))?;
        Ok(Self {
            entries: items,
            comment,
            zip64,
        })
    }

    fn verify(
        &self,
        file: &File,
        len: u64,
        password: Option<&str>,
        stop: &AtomicBool,
    ) -> Result<()> {
        let mut zip = open_archive(|| BufReader::new(ZipBytes { file, len, pos: 0 }))?;
        ensure!(
            zip.len() == self.entries.len(),
            "ZIP readers disagree on entry count"
        );
        let passwords = password.map(super::zip_password_bytes);
        for (i, e) in self.entries.iter().enumerate() {
            if short(&e.central, 8) & 1 != 0 {
                let candidates = passwords
                    .as_deref()
                    .context("encrypted ZIP requires --password")?;
                let mut last_err = None;
                let mut ok = false;
                for bytes in candidates {
                    match zip.by_index_decrypt(i, bytes) {
                        Ok(mut f) => match verify_entry(&mut f, &e.name, stop) {
                            Ok(()) => {
                                ok = true;
                                break;
                            }
                            Err(err) => last_err = Some(err),
                        },
                        Err(super::ZipError::InvalidPassword) => {}
                        Err(other) => {
                            return Err(other)
                                .with_context(|| format!("cannot decode {:?}", e.name));
                        }
                    }
                }
                if !ok {
                    return Err(last_err.unwrap_or_else(|| {
                        anyhow::Error::from(super::WrongPassword)
                            .context(format!("cannot decode {:?}", e.name))
                    }));
                }
            } else {
                let mut f = zip
                    .by_index(i)
                    .with_context(|| format!("cannot decode {:?}", e.name))?;
                verify_entry(&mut f, &e.name, stop)?;
            }
        }
        Ok(())
    }
}

fn check_stop(stop: &AtomicBool) -> Result<()> {
    if stop.load(Ordering::Relaxed) {
        return Err(pack::Stopped.into());
    }
    Ok(())
}

fn check_names<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    for name in names {
        let path = name.strip_suffix('/').unwrap_or(name);
        ensure!(
            name.len() <= 65535
                && safe_path(path).is_some()
                && path
                    .split('/')
                    .all(|s| !matches!(s, "" | "." | "..") && pack::name_refusal(s).is_none()),
            "unsafe ZIP name {name:?}"
        );
        let key = fsutil::fold_name(path);
        ensure!(seen.insert(key.clone()), "colliding ZIP name {name:?}");
        if !name.ends_with('/') {
            files.push(key);
        }
    }
    for file in files {
        let prefix = format!("{file}/");
        ensure!(
            !seen
                .range(prefix.clone()..)
                .next()
                .is_some_and(|n| n.starts_with(&prefix)),
            "a ZIP file would also be a folder: {file:?}"
        );
    }
    Ok(())
}

// The byte ranges after the names include all extra fields and entry comments.
// A Unicode path field would still name the old entry after a simple splice.
fn rename(
    header: &mut Vec<u8>,
    fixed: usize,
    names: usize,
    flags: usize,
    name: &str,
) -> Result<()> {
    ensure!(
        field(extra(header, fixed, names), 0x7075)?.is_none(),
        "cannot rename an entry with a Unicode path extra field"
    );
    let end = fixed + short(header, names);
    if !name.is_ascii() && header[flags + 1] & 8 == 0 {
        ensure!(
            header[fixed..end].is_ascii()
                && (fixed != 46 || header[header.len() - short(header, 32)..].is_ascii()),
            "cannot set UTF-8 on a legacy ZIP name or comment with non-ASCII bytes. Use an ASCII name"
        );
    }
    header.splice(fixed..end, name.bytes());
    header[names..names + 2].copy_from_slice(&(name.len() as u16).to_le_bytes());
    // Bit 11 also describes the entry comment. An ASCII name needs no
    // change of encoding, even when the comment uses a legacy code page.
    if !name.is_ascii() {
        if fixed == 46 {
            let comment = &header[header.len() - short(header, 32)..];
            ensure!(
                std::str::from_utf8(comment).is_ok(),
                "cannot rename {name:?} with a non-UTF-8 comment. Use an ASCII name"
            );
        }
        header[flags + 1] |= 8;
    }
    Ok(())
}

fn relocate(record: &mut [u8], offset: u64) -> Result<()> {
    if u32_at(record, 42) != Some(u32::MAX) {
        ensure!(
            offset < u32::MAX as u64,
            "moving this entry would require a new ZIP64 offset"
        );
        record[42..46].copy_from_slice(&(offset as u32).to_le_bytes());
    } else {
        let fields = extra(record, 46, 28);
        let wide = field(fields, 1)?.context("missing ZIP64 offset")?;
        let sizes = [24, 20]
            .into_iter()
            .filter(|&at| u32_at(record, at) == Some(u32::MAX))
            .count();
        let at = wide.as_ptr() as usize - record.as_ptr() as usize + 8 * sizes;
        record[at..at + 8].copy_from_slice(&offset.to_le_bytes());
    }
    Ok(())
}

pub fn temporary(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".hatchzip-edit");
    name.into()
}

// Reserve a fixed trailer beyond the largest possible ZIP. A reused
// inode alone must never authorize removal of someone else's file.
const TOKEN_LEN: usize = 16;
#[derive(serde::Serialize, serde::Deserialize)]
struct EditOwner {
    original: platform::Identity,
    token: [u8; TOKEN_LEN],
    size: u64,
    volume: u64,
    file: u64,
    created: Option<std::time::SystemTime>,
}

fn owner_path(temp: &Path) -> PathBuf {
    let mut name = temp.as_os_str().to_owned();
    name.push(".owner");
    name.into()
}

// Before either public name exists, the very first create must be
// recognizable even if the process dies before its first write. Bind that
// private name to this version of the original, including its change time.
fn staging_path(path: &Path, original: platform::Identity) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&original)?);
    hash.update(
        path.file_name()
            .context("missing archive name")?
            .as_encoded_bytes(),
    );
    let digest = hash.finalize();
    let key = u128::from_le_bytes(digest[..16].try_into().unwrap());
    Ok(path.with_file_name(format!(".hatchzip-edit-{key:032x}.init")))
}

const MAGIC: &[u8; 8] = b"HZEDIT01";
const HEADER: usize = MAGIC.len() + TOKEN_LEN + 8;

impl EditOwner {
    fn new(
        original: platform::Identity,
        file: &File,
        token: [u8; TOKEN_LEN],
        size: u64,
    ) -> Result<Self> {
        let id = platform::file_identity(file)?;
        Ok(Self {
            original,
            token,
            size,
            volume: id.volume,
            file: id.file,
            created: file.metadata()?.created().ok(),
        })
    }

    fn pending(&self, stage: &Path) -> PathBuf {
        stage.with_file_name(format!(
            ".hatchzip-edit-{:032x}.pending",
            u128::from_le_bytes(self.token)
        ))
    }

    fn header(&self) -> Vec<u8> {
        [MAGIC.as_slice(), &self.token, &self.size.to_le_bytes()].concat()
    }
}

// Once the trailer is gone, the digest binds the finished bytes to this
// edit. Append this separately so a torn write leaves the first line usable.
#[derive(serde::Serialize, serde::Deserialize, PartialEq)]
struct Completed {
    len: u64,
    sha256: [u8; 32],
}

impl Completed {
    fn read(file: &File, len: u64, stop: &AtomicBool) -> Result<Self> {
        use sha2::{Digest, Sha256};
        let mut reader = ZipBytes { file, len, pos: 0 };
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 1 << 20];
        while reader.pos < len {
            check_stop(stop)?;
            let n = reader
                .read(&mut buffer)
                .context("reading verified ZIP for cleanup")?;
            hash.update(&buffer[..n]);
        }
        Ok(Self {
            len,
            sha256: hash.finalize().into(),
        })
    }
}

fn cleanup_staging(
    stage: &Path,
    temp: &Path,
    record: &Path,
    original: platform::Identity,
) -> Result<bool> {
    let file = match platform::open_read_no_follow(stage) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("opening interrupted edit preparation"),
    };
    let id = platform::file_identity(&file)?;
    // A failed unlink can leave both names pointing to the ZIP even
    // after copying overwrote the stage header. Normal cleanup verifies
    // the published copy against its ownership record.
    if id.file != 0 && platform::path_identity(temp).is_ok_and(|other| other == id) {
        remove_record(stage, id)?;
        return Ok(false);
    }
    let header = read_at(&file, 0, id.size.min(HEADER as u64) as usize)?;
    let why = "unrecognized edit preparation. Move it aside before editing";
    ensure!(header.starts_with(MAGIC) || MAGIC.starts_with(&header), why);
    if header.len() == HEADER {
        let token = header[8..24].try_into().unwrap();
        let size = u64::from_le_bytes(header[24..].try_into().unwrap());
        let owner = EditOwner::new(original, &file, token, size)?;
        ensure!(
            size >= HEADER as u64 + TOKEN_LEN as u64
                && (id.size == HEADER as u64
                    || id.size == size
                        && read_at(&file, size - TOKEN_LEN as u64, TOKEN_LEN)? == token),
            why
        );
        let expected = serde_json::to_vec(&owner)?;
        // A crash can leave a prefix of the record at its private name.
        // The public name is only ever installed with the whole record.
        for name in [owner.pending(stage), record.to_owned()] {
            let marker = match platform::open_read_no_follow(&name) {
                Ok(marker) => marker,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("opening edit ownership record"),
            };
            let mid = platform::file_identity(&marker)?;
            ensure!(
                mid.size <= expected.len() as u64
                    && (name != record || mid.size == expected.len() as u64)
                    && expected.starts_with(&read_at(&marker, 0, mid.size as usize)?),
                why
            );
            remove_record(&name, mid)?;
        }
    }
    remove_record(stage, id)?;
    Ok(true)
}

fn remove_record(path: &Path, id: platform::Identity) -> Result<()> {
    ensure!(
        platform::path_identity(path)? == id,
        "edit ownership record changed. Leave it in place"
    );
    fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
}

pub fn cleanup(path: &Path) -> Result<()> {
    let lock = platform::open_exclusive(path).context("locking original ZIP")?;
    let temp = temporary(path);
    let record = owner_path(&temp);
    let why =
        "cannot confirm HatchZip created this temporary file. Leave it in place or move it aside";
    let original = platform::file_identity(&lock)?;
    if cleanup_staging(&staging_path(path, original)?, &temp, &record, original)? {
        return Ok(());
    }
    let marker = platform::open_read_no_follow(&record).context(why)?;
    let marker_id = platform::file_identity(&marker)?;
    ensure!(marker_id.size <= 4096, why);
    let data = read_at(&marker, 0, marker_id.size as usize)?;
    let mut lines = data.splitn(2, |b| *b == b'\n');
    let owner: EditOwner = serde_json::from_slice(lines.next().context(why)?).context(why)?;
    let matches = |id: platform::Identity, file: &File| {
        owner.file != 0
            && owner.file == id.file
            && owner.volume == id.volume
            && platform::edit_creation_matches(file, owner.created)
    };
    match platform::open_read_no_follow(&temp) {
        Ok(file) => {
            let id = platform::file_identity(&file)?;
            ensure!(original == owner.original && matches(id, &file), why);
            if id.size == owner.size && id.size >= TOKEN_LEN as u64 {
                let token = read_at(&file, id.size - TOKEN_LEN as u64, TOKEN_LEN)?;
                ensure!(token == owner.token, why);
            } else {
                let completed: Completed =
                    serde_json::from_slice(lines.next().context(why)?).context(why)?;
                ensure!(
                    completed.len == id.size
                        && completed == Completed::read(&file, id.size, &AtomicBool::new(false))?,
                    why
                );
            }
            ensure!(platform::path_identity(&temp)? == id, why);
            fs::remove_file(&temp).with_context(|| format!("removing {}", temp.display()))?;
        }
        // The process can also stop between replacement and retiring the record.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure!(original == owner.original || matches(original, &lock), why);
        }
        Err(e) => return Err(e).context(why),
    }
    remove_record(&record, marker_id)
}

pub struct Changes {
    /// One destination per original name. None removes that entry.
    pub names: Vec<Option<String>>,
    pub add: Vec<(PathBuf, String)>,
}

/// The caller sees the locked archive's names before deciding what to keep.
pub fn edit(
    path: &Path,
    password: Option<&str>,
    keep_free: u64,
    stop: &AtomicBool,
    plan: impl FnOnce(&[&str]) -> Result<Changes>,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    // A pack can have removed source files without publishing its ZIP yet.
    let (primary, progress) = crate::session::locate(path)?;
    pack::remove::refuse_if_packing(path)?;
    pack::remove::refuse_if_packing(&primary)?;
    ensure!(
        path.symlink_metadata()?.is_file(),
        "edit requires a regular ZIP file"
    );
    let lower = path
        .file_name()
        .context("missing ZIP file name")?
        .to_string_lossy()
        .to_ascii_lowercase();
    ensure!(
        pack::reserved(&lower).is_none()
            && !lower.ends_with(".hatchzip-edit")
            && !lower.ends_with(".hatchzip-edit.owner"),
        "cannot edit a HatchZip work file. Finish or restore the original run first"
    );
    let file = platform::open_exclusive(path).context("locking original ZIP")?;
    let original = platform::file_identity(&file)?;
    ensure!(
        !Paths::for_archive(path).any_exist() && !progress.any_exist(),
        "finish or restore the extraction before editing"
    );
    pack::remove::refuse_if_packing(path)?;
    pack::remove::refuse_if_packing(&primary)?;
    let mut index = Index::read(&file, path, original.size)?;
    let encrypted = index.entries.iter().any(|e| short(&e.central, 8) & 1 != 0);
    if encrypted && password.is_none() {
        return Err(super::PasswordNeeded.into());
    }
    let changes = plan(
        &index
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect::<Vec<_>>(),
    )?;
    ensure!(
        changes.names.len() == index.entries.len(),
        "incomplete edit plan"
    );
    let names: Vec<_> = changes
        .names
        .iter()
        .flatten()
        .chain(changes.add.iter().map(|(_, n)| n))
        .map(String::as_str)
        .collect();
    check_names(names.iter().copied())?;
    let mut sources = Vec::new();
    for (src, name) in &changes.add {
        ensure!(
            !name.ends_with('/')
                && src
                    .symlink_metadata()
                    .with_context(|| format!("checking {}", src.display()))?
                    .is_file()
                && !platform::same_file(src, path),
            "add a regular file other than the ZIP itself: {}",
            src.display()
        );
        let input = platform::open_read_no_follow(src)
            .with_context(|| format!("opening {}", src.display()))?;
        sources.push(platform::file_identity(&input)?);
    }
    for (e, new) in index.entries.iter().zip(&changes.names) {
        if let Some(new) = new {
            ensure!(
                e.name.ends_with('/') == new.ends_with('/'),
                "cannot change a file into a directory or vice versa"
            );
        }
    }
    index
        .verify(&file, original.size, password, stop)
        .context("checking original ZIP")?;
    // Validate all header changes before confirmation, including on a dry run.
    let mut directory = writer::END_RECORDS + index.comment.len() as u64;
    let mut offset = 0u64;
    for (e, new) in index.entries.iter_mut().zip(&changes.names) {
        let Some(new) = new else { continue };
        if *new != e.name {
            rename(&mut e.local, 30, 26, 6, new)?;
            rename(&mut e.central, 46, 28, 8, new)?;
        }
        relocate(&mut e.central, offset)?;
        directory = directory.saturating_add(e.central.len() as u64);
        offset = offset
            .checked_add(e.local.len() as u64)
            .and_then(|n| n.checked_add(e.len))
            .context("edited ZIP is too large")?;
    }
    let method = writer::Method::Deflate(6);
    let mut bytes = offset.saturating_add(directory);
    for ((_, name), source) in changes.add.iter().zip(&sources) {
        bytes = bytes.saturating_add(writer::entry_bound(
            name.len(),
            source.size,
            method,
            encrypted,
        ));
    }
    let folder = path.parent().unwrap_or(Path::new("."));
    let alloc = fsutil::Alloc::of(folder);
    let size = bytes
        .checked_add(TOKEN_LEN as u64)
        .context("edited ZIP is too large")?;
    let metadata = platform::edit_metadata_size(path, &file).context("measuring ZIP metadata")?;
    let needed = alloc
        .file(size)
        .saturating_add(alloc.file(4096))
        .saturating_add(alloc.file(metadata));
    let available = fsutil::available_space(folder)?;
    if needed > available.saturating_sub(keep_free) {
        return Err(pack::NoSpace(anyhow::anyhow!(
            "not enough space to edit this ZIP. Allow {} for the replacement and {} to keep free, with {} available. Free space or lower --keep-free",
            crate::human(needed),crate::human(keep_free),crate::human(available)
        )).into());
    }
    if !confirm()? {
        return Ok(());
    }
    let mut token = [0; TOKEN_LEN];
    getrandom::fill(&mut token)
        .map_err(|e| anyhow::anyhow!("creating edit ownership token: {e}"))?;
    let temp = temporary(path);
    let record = owner_path(&temp);
    for name in [&temp, &record] {
        ensure!(
            matches!(name.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "{} already exists. Use edit --cleanup after an interrupted edit",
            name.display()
        );
    }
    let stage = staging_path(path, original)?;
    let mut out = platform::create_edit_file(&stage).with_context(|| {
        format!(
            "preparing {}. Use edit --cleanup for an interrupted edit",
            temp.display()
        )
    })?;
    engine::crash_point("edit-created");
    // Keep this handle alive even if the writer consumes its file on error.
    // That prevents reuse of its file number during failure cleanup.
    let held = out.try_clone().context("holding edit copy open")?;
    let owner = EditOwner::new(original, &out, token, size)?;
    let pending = owner.pending(&stage);
    let mut ownership = None;
    let mut copy_path = &stage;
    let mut marker_path = &pending;
    let result = (|| -> Result<()> {
        out.write_all(&owner.header())
            .context("writing edit preparation")?;
        out.sync_all().context("flushing edit preparation")?;
        engine::crash_point("edit-header");
        platform::write_all_at(&out, &token, bytes).context("writing ownership trailer")?;
        out.rewind()?;
        out.sync_all().context("flushing ownership trailer")?;
        engine::crash_point("edit-trailer");
        let marker = ownership.insert(
            platform::create_edit_file(&pending).context("creating edit ownership record")?,
        );
        engine::crash_point("edit-marker");
        marker
            .write_all(&serde_json::to_vec(&owner)?)
            .context("writing edit ownership record")?;
        marker
            .sync_all()
            .context("flushing edit ownership record")?;
        engine::crash_point("edit-record");
        platform::rename_no_replace(&pending, &record)
            .context("publishing edit ownership record")?;
        marker_path = &record;
        fsutil::sync_dir(folder)?;
        engine::crash_point("edit-owned");
        platform::rename_no_replace(&stage, &temp).context("publishing temporary ZIP")?;
        copy_path = &temp;
        // The hard-link fallback can publish the new name but leave the
        // old one behind. Keep the preparation header intact in that case.
        ensure!(
            matches!(stage.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
            "cannot confirm removal of {}. Use edit --cleanup before retrying",
            stage.display()
        );
        fsutil::sync_dir(folder)?;
        engine::crash_point("edit-ready");
        platform::edit_metadata(path, &file, &out).context("preserving original ZIP metadata")?;
        let mut records = Vec::new();
        let mut count = 0;
        let mut input = &*file;
        for (e, new) in index.entries.into_iter().zip(&changes.names) {
            if new.is_none() {
                continue;
            }
            check_stop(stop)?;
            out.write_all(&e.local)?;
            input.seek(SeekFrom::Start(e.data))?;
            let mut left = e.len;
            while left > 0 {
                check_stop(stop)?;
                let n = left.min(1 << 20);
                ensure!(
                    io::copy(&mut input.take(n), &mut out)? == n,
                    "short read copying {:?}",
                    e.name
                );
                left -= n;
            }
            records.extend(e.central);
            count += 1;
            engine::crash_point("edit-copy");
        }
        let pos = out.stream_position()?;
        let mut writer = writer::Writer::after_copies(out, pos, index.zip64)?;
        if encrypted && !changes.add.is_empty() {
            writer.protect(Some(pack::Password::new(password.unwrap())?));
        }
        for ((src, name), listed) in changes.add.iter().zip(sources) {
            let mut input = platform::open_read_no_follow(src)
                .with_context(|| format!("opening {}", src.display()))?;
            ensure!(
                platform::file_identity(&input)? == listed,
                "{} changed since planning",
                src.display()
            );
            let listed = platform::settled_identity(&input, listed);
            let meta = input.metadata()?;
            let entry = writer::Meta {
                name,
                mode: platform::zip_mode(&meta),
                mtime: meta.modified().ok(),
            };
            writer
                .add_file(&entry, &mut input, meta.len(), method, stop, &mut |_| {})
                .map_err(|e| {
                    if e.get_ref().is_some_and(|cause| cause.is::<pack::Stopped>()) {
                        anyhow::Error::from(pack::Stopped)
                    } else {
                        e.into()
                    }
                })
                .with_context(|| format!("adding {}", src.display()))?;
            ensure!(
                platform::file_identity(&input)? == listed,
                "{} changed while being added",
                src.display()
            );
            engine::crash_point("edit-copy");
        }
        let (output, len) = writer.finish_edit(records, count, &index.comment)?;
        output.sync_all().context("flushing edited ZIP")?;
        let identity = platform::file_identity(&output)?;
        ensure!(
            len <= bytes && identity.size == size && read_at(&output, bytes, TOKEN_LEN)? == token,
            "edited ZIP exceeded its reserved space or lost its ownership trailer"
        );
        let written = Index::read(&output, &temp, len)?;
        ensure!(
            written.entries.iter().map(|e| e.name.as_str()).eq(names)
                && written.comment == index.comment,
            "edited ZIP differs from the plan"
        );
        written
            .verify(&output, len, password, stop)
            .context("checking edited ZIP")?;
        let completed = Completed::read(&output, len, stop)?;
        marker
            .write_all(b"\n")
            .context("starting completed edit record")?;
        engine::crash_point("edit-completing");
        marker
            .write_all(&serde_json::to_vec(&completed)?)
            .context("recording verified ZIP")?;
        marker
            .sync_all()
            .context("flushing completed edit record")?;
        engine::crash_point("edit-complete");
        ensure!(
            platform::path_identity(path)? == original
                && platform::path_identity(&temp)? == identity,
            "ZIP changed during edit"
        );
        check_stop(stop)?;
        output
            .set_len(len)
            .context("removing edit ownership trailer")?;
        engine::crash_point("edit-truncated");
        output.sync_all().context("flushing final ZIP length")?;
        engine::crash_point("edit-before-rename");
        ensure!(
            platform::path_identity(&temp)? == platform::file_identity(&output)?
                && platform::path_identity(path)? == original,
            "ZIP changed before replacement"
        );
        check_stop(stop)?;
        fs::rename(&temp, path).context("replacing original ZIP")?;
        Ok(())
    })();
    if result.is_err()
        && platform::file_identity(&held)
            .is_ok_and(|id| platform::path_identity(copy_path).is_ok_and(|now| now == id))
        && fs::remove_file(copy_path).is_ok()
        && let Some(marker) = &ownership
    {
        remove_record(marker_path, platform::file_identity(marker)?)?;
    }
    if let Err(e) = result {
        if e.chain()
            .filter_map(|c| c.downcast_ref::<io::Error>())
            .any(|e| e.kind() == io::ErrorKind::StorageFull)
        {
            return Err(pack::NoSpace(
                e.context("disk full while editing ZIP. Free space and check the original"),
            )
            .into());
        }
        return Err(e).context("editing ZIP");
    }
    // Keep the rename and the Windows flush separate so a failure after
    // publication never tells the user to retry the original changes.
    platform::flush_renamed(path).context("ZIP replaced, but its new name could not be flushed")?;
    let marker = ownership.context("missing edit ownership record")?;
    remove_record(&record, platform::file_identity(&marker)?)
        .context("ZIP replaced, but its ownership record could not be removed")?;
    fsutil::sync_dir(path.parent().unwrap_or(Path::new(".")))
        .context("ZIP replaced, but its directory could not be flushed")
}

fn verify_entry<R: Read>(
    f: &mut zip::read::ZipFile<'_, R>,
    name: &str,
    stop: &AtomicBool,
) -> Result<()> {
    ensure!(
        f.name()? == name && !f.is_symlink(),
        "cannot safely edit a link or ambiguous name {name:?}"
    );
    let mut buf = [0; 65536];
    let mut size = 0;
    loop {
        check_stop(stop)?;
        let n = f
            .read(&mut buf)
            .with_context(|| format!("verifying {name:?}"))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        ensure!(size <= f.size(), "too much data in {name:?}");
    }
    ensure!(size == f.size(), "short data in {name:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_accepts_non_ascii_password_matching_pack_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("secret.zip");
        let keep_path = dir.path().join("keep.txt");
        fs::write(&keep_path, b"kept content").unwrap();
        let add_path = dir.path().join("added.txt");
        fs::write(&add_path, b"new content").unwrap();

        let pw = "caf\u{e9}";
        let stop = AtomicBool::new(false);
        {
            let file = File::create(&zip_path).unwrap();
            let mut w = writer::Writer::new(file, false);
            w.protect(Some(pack::Password::new(pw).unwrap()));
            let entry = writer::Meta {
                name: "keep.txt",
                mode: 0o644,
                mtime: None,
            };
            let mut src = File::open(&keep_path).unwrap();
            w.add_file(
                &entry,
                &mut src,
                12,
                writer::Method::Store,
                &stop,
                &mut |_| {},
            )
            .unwrap();
            w.finish().unwrap();
        }

        edit(
            &zip_path,
            Some(pw),
            0,
            &stop,
            |names| {
                Ok(Changes {
                    names: names.iter().map(|s| Some((*s).to_owned())).collect(),
                    add: vec![(add_path.clone(), "added.txt".into())],
                })
            },
            || Ok(true),
        )
        .unwrap();
    }
}

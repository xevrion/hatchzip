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
    fn read(file: &File, path: &Path) -> Result<Self> {
        let part = Part {
            path: path.to_owned(),
            start: 0,
            len: file.metadata()?.len(),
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

    fn verify(&self, file: &File, password: Option<&str>, stop: &AtomicBool) -> Result<()> {
        let mut zip = open_archive(|| BufReader::new(file))?;
        ensure!(
            zip.len() == self.entries.len(),
            "ZIP readers disagree on entry count"
        );
        for (i, e) in self.entries.iter().enumerate() {
            let mut f = if short(&e.central, 8) & 1 != 0 {
                zip.by_index_decrypt(
                    i,
                    password
                        .context("encrypted ZIP requires --password")?
                        .as_bytes(),
                )
            } else {
                zip.by_index(i)
            }
            .map_err(|err| match err {
                super::ZipError::InvalidPassword => anyhow::Error::from(super::WrongPassword),
                other => other.into(),
            })
            .with_context(|| format!("cannot decode {:?}", e.name))?;
            ensure!(
                f.name()? == e.name && !f.is_symlink(),
                "cannot safely edit a link or ambiguous name {:?}",
                e.name
            );
            let mut buf = [0; 65536];
            let mut size = 0;
            loop {
                check_stop(stop)?;
                let n = f
                    .read(&mut buf)
                    .with_context(|| format!("verifying {:?}", e.name))?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                ensure!(size <= f.size(), "too much data in {:?}", e.name);
            }
            ensure!(size == f.size(), "short data in {:?}", e.name);
        }
        Ok(())
    }
}

fn check_stop(stop: &AtomicBool) -> Result<()> {
    ensure!(!stop.load(Ordering::Relaxed), "edit cancelled");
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
    header.splice(fixed..end, name.bytes());
    header[names..names + 2].copy_from_slice(&(name.len() as u16).to_le_bytes());
    header[flags + 1] |= 8;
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

pub fn cleanup(path: &Path) -> Result<()> {
    let _lock = platform::open_exclusive(path).context("locking original ZIP")?;
    let temp = temporary(path);
    let file = platform::open_read_no_follow(&temp).context("opening interrupted edit")?;
    let id = platform::file_identity(&file)?;
    let prefix = read_at(&file, 0, id.size.min(4) as usize)?;
    ensure!(
        [b"PK\x03\x04", b"PK\x05\x06", b"PK\x06\x06"]
            .iter()
            .any(|sig| sig.starts_with(&prefix))
            && platform::path_identity(&temp)? == id,
        "unrecognized temporary file, move it aside before editing"
    );
    fs::remove_file(&temp).with_context(|| format!("removing {}", temp.display()))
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
    stop: &AtomicBool,
    plan: impl FnOnce(&[&str]) -> Result<Changes>,
    confirm: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    ensure!(
        path.symlink_metadata()?.is_file(),
        "edit requires a regular ZIP file"
    );
    let file = platform::open_exclusive(path).context("locking original ZIP")?;
    let original = platform::file_identity(&file)?;
    ensure!(
        !Paths::for_archive(path).any_exist(),
        "finish or restore the extraction before editing"
    );
    let mut index = Index::read(&file, path)?;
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
        .verify(&file, password, stop)
        .context("checking original ZIP")?;
    // Validate all header changes before confirmation, including on a dry run.
    let mut offset = 0u64;
    for (e, new) in index.entries.iter_mut().zip(&changes.names) {
        let Some(new) = new else { continue };
        if *new != e.name {
            rename(&mut e.local, 30, 26, 6, new)?;
            rename(&mut e.central, 46, 28, 8, new)?;
        }
        relocate(&mut e.central, offset)?;
        offset = offset
            .checked_add(e.local.len() as u64)
            .and_then(|n| n.checked_add(e.len))
            .context("edited ZIP is too large")?;
    }
    if !confirm()? {
        return Ok(());
    }
    let temp = temporary(path);
    let mut out = platform::create_new_no_follow(&temp).with_context(|| {
        format!(
            "creating {}. Use edit --cleanup for an interrupted edit",
            temp.display()
        )
    })?;
    let created = platform::file_identity(&out)?;
    let result = (|| -> Result<()> {
        out.set_permissions(file.metadata()?.permissions())?;
        let mut records = Vec::new();
        let mut count = 0;
        let mut input = &*file;
        for (e, new) in index.entries.into_iter().zip(&changes.names) {
            if new.is_none() {
                continue;
            }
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
        if encrypted {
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
                .add_file(
                    &entry,
                    &mut input,
                    meta.len(),
                    writer::Method::Deflate(6),
                    stop,
                    &mut |_| {},
                )
                .with_context(|| format!("adding {}", src.display()))?;
            ensure!(
                platform::file_identity(&input)? == listed,
                "{} changed while being added",
                src.display()
            );
            engine::crash_point("edit-copy");
        }
        let output = writer.finish_edit(records, count, &index.comment)?;
        output.sync_all().context("flushing edited ZIP")?;
        let identity = platform::file_identity(&output)?;
        let written = Index::read(&output, &temp)?;
        ensure!(
            written.entries.iter().map(|e| e.name.as_str()).eq(names)
                && written.comment == index.comment,
            "edited ZIP differs from the plan"
        );
        written
            .verify(&output, password, stop)
            .context("checking edited ZIP")?;
        check_stop(stop)?;
        ensure!(
            platform::path_identity(path)? == original
                && platform::path_identity(&temp)? == identity,
            "ZIP changed during edit"
        );
        fs::rename(&temp, path).context("replacing original ZIP")?;
        Ok(())
    })();
    if result.is_err()
        && platform::path_identity(&temp)
            .is_ok_and(|now| now.file == created.file && now.volume == created.volume)
    {
        let _ = fs::remove_file(&temp);
    }
    result.context("editing ZIP")?;
    fsutil::sync_dir(path.parent().unwrap_or(Path::new(".")))
        .context("ZIP replaced, but its directory could not be flushed")
}
